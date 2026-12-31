//! Lightweight GitHub Releases auto-updater using native Windows WinHTTP.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use serde::Deserialize;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, URL_COMPONENTS,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

const INTERNET_SCHEME_HTTPS: i32 = 2;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/pr1smx/mouse-lite/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/pr1smx/mouse-lite/releases";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const MIN_EXE_BYTES: u64 = 100 * 1024;
const DOWNLOAD_CHUNK: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub html_url: String,
    pub notes: String,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    NoReleaseYet,
    Available(ReleaseInfo),
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    ReadyToRestart,
    Error(String),
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Parse semantic version strings like `"v0.2.0"`, `"0.2.1"`, `"v1.0"`.
pub fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u32 = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(remote: &str, current: &str) -> bool {
    match (parse_semver(remote), parse_semver(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

/// Delete leftover `<exe>.old` and `<exe>.new` files from previous updates.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old_path = exe.with_extension("exe.old");
        let new_path = exe.with_extension("exe.new");
        let _ = fs::remove_file(old_path);
        let _ = fs::remove_file(new_path);
    }
}

/// Validate downloaded PE binary, atomically swap it with the running exe, and spawn it.
pub fn apply_downloaded_update(new_path: &Path) -> Result<(), String> {
    let meta = fs::metadata(new_path).map_err(|e| format!("无法读取更新文件: {}", e))?;
    if meta.len() < MIN_EXE_BYTES {
        let _ = fs::remove_file(new_path);
        return Err(format!("更新文件过小（{} 字节），已取消替换", meta.len()));
    }

    let mut magic = [0u8; 2];
    let mut f = File::open(new_path).map_err(|e| format!("无法打开更新文件: {}", e))?;
    f.read_exact(&mut magic)
        .map_err(|e| format!("无法校验更新文件头: {}", e))?;
    drop(f);
    if &magic != b"MZ" {
        let _ = fs::remove_file(new_path);
        return Err("更新文件不是有效的 Windows 可执行文件".to_string());
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("无法定位当前程序路径: {}", e))?;
    let old_exe = current_exe.with_extension("exe.old");
    let _ = fs::remove_file(&old_exe);

    fs::rename(&current_exe, &old_exe).map_err(|e| format!("备份旧版本失败: {}", e))?;
    if let Err(e) = fs::rename(new_path, &current_exe) {
        let _ = fs::rename(&old_exe, &current_exe);
        return Err(format!("替换新版本失败: {}", e));
    }

    if let Err(e) = std::process::Command::new(&current_exe).spawn() {
        return Err(format!("新版本已就绪但自动重启失败，请手动打开程序: {}", e));
    }
    Ok(())
}

pub fn open_url_in_browser(url: &str) {
    let verb = to_wide("open");
    let target = to_wide(url);
    unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            target.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

fn select_exe_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("mouse-lite.exe"))
        .or_else(|| {
            assets
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case("razer-lite.exe"))
        })
        .or_else(|| {
            assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        })
}

fn parse_release_json(bytes: &[u8]) -> Result<ReleaseInfo, String> {
    let gh: GhRelease =
        serde_json::from_slice(bytes).map_err(|e| format!("解析 Release JSON 失败: {}", e))?;
    let asset = select_exe_asset(&gh.assets);
    let version = gh.tag_name.trim_start_matches(['v', 'V']).to_string();
    Ok(ReleaseInfo {
        version,
        html_url: gh.html_url,
        notes: gh.body.unwrap_or_default(),
        asset_url: asset.map(|a| a.browser_download_url.clone()),
        asset_size: asset.map(|a| a.size),
    })
}

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn crack_url(url: &str) -> Result<(String, u16, String, bool), String> {
    let wide = to_wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut extra_buf = vec![0u16; 1024];

    let mut uc: URL_COMPONENTS = unsafe { std::mem::zeroed() };
    uc.dwStructSize = size_of::<URL_COMPONENTS>() as u32;
    uc.lpszHostName = host_buf.as_mut_ptr();
    uc.dwHostNameLength = host_buf.len() as u32;
    uc.lpszUrlPath = path_buf.as_mut_ptr();
    uc.dwUrlPathLength = path_buf.len() as u32;
    uc.lpszExtraInfo = extra_buf.as_mut_ptr();
    uc.dwExtraInfoLength = extra_buf.len() as u32;

    let ok = unsafe { WinHttpCrackUrl(wide.as_ptr(), 0, 0, &mut uc) };
    if ok == 0 {
        return Err(format!("无效 URL: {}", url));
    }

    let host = String::from_utf16_lossy(&host_buf[..uc.dwHostNameLength as usize]);
    let mut path = String::from_utf16_lossy(&path_buf[..uc.dwUrlPathLength as usize]);
    if uc.dwExtraInfoLength > 0 {
        path.push_str(&String::from_utf16_lossy(
            &extra_buf[..uc.dwExtraInfoLength as usize],
        ));
    }
    if path.is_empty() {
        path.push('/');
    }
    let is_https = uc.nScheme == INTERNET_SCHEME_HTTPS;
    Ok((host, uc.nPort, path, is_https))
}

fn open_request_and_send(
    url: &str,
    accept_header: &str,
) -> Result<(WinHttpHandle, WinHttpHandle, WinHttpHandle, u32, Option<u64>), String> {
    let (host, port, path, is_https) = crack_url(url)?;
    let ua = to_wide(&format!("mouse-lite/{}", CURRENT_VERSION));
    let session = WinHttpHandle(unsafe {
        WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("无法初始化 WinHTTP".to_string());
    }

    unsafe {
        WinHttpSetTimeouts(session.0, 8_000, 8_000, 15_000, 30_000);
        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        WinHttpSetOption(
            session.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&policy as *const u32) as *const _,
            size_of::<u32>() as u32,
        );
    }

    let host_w = to_wide(&host);
    let conn = WinHttpHandle(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) });
    if conn.0.is_null() {
        return Err(format!("无法连接服务器: {}", host));
    }

    let method_w = to_wide("GET");
    let path_w = to_wide(&path);
    let flags = if is_https { WINHTTP_FLAG_SECURE } else { 0 };
    let req = WinHttpHandle(unsafe {
        WinHttpOpenRequest(
            conn.0,
            method_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err("无法创建 HTTP 请求".to_string());
    }

    let headers_w = to_wide(accept_header);
    let sent = unsafe {
        WinHttpSendRequest(
            req.0,
            headers_w.as_ptr(),
            u32::MAX,
            null(),
            0,
            0,
            0,
        )
    };
    if sent == 0 {
        return Err("网络请求发送失败，请检查网络连接".to_string());
    }

    let recv = unsafe { WinHttpReceiveResponse(req.0, null_mut()) };
    if recv == 0 {
        return Err("未收到服务器响应".to_string());
    }

    let mut status_code: u32 = 0;
    let mut size_u32 = size_of::<u32>() as u32;
    let got_status = unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status_code as *mut u32) as *mut _,
            &mut size_u32,
            null_mut(),
        )
    };
    if got_status == 0 {
        return Err("无法读取 HTTP 状态码".to_string());
    }

    let mut content_len: u32 = 0;
    let mut len_size = size_of::<u32>() as u32;
    let got_len = unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut content_len as *mut u32) as *mut _,
            &mut len_size,
            null_mut(),
        )
    };
    let total = if got_len != 0 && content_len > 0 {
        Some(content_len as u64)
    } else {
        None
    };

    Ok((session, conn, req, status_code, total))
}

fn http_get_bytes(url: &str) -> Result<(u32, Vec<u8>), String> {
    let (_session, _conn, req, status_code, _total) = open_request_and_send(
        url,
        "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n",
    )?;
    if status_code == 404 {
        return Ok((404, Vec::new()));
    }
    if !(200..300).contains(&status_code) {
        return Err(format!("GitHub API 返回 HTTP {}", status_code));
    }

    let mut out = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) } == 0 {
            return Err("读取响应大小失败".to_string());
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(chunk.len()) as u32;
        let mut read: u32 = 0;
        if unsafe { WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut _, to_read, &mut read) } == 0
        {
            return Err("读取响应数据失败".to_string());
        }
        if read == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..read as usize]);
    }
    Ok((status_code, out))
}

fn http_download_to_file(
    url: &str,
    dest: &Path,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    let (_session, _conn, req, status_code, total) =
        open_request_and_send(url, "Accept: application/octet-stream\r\n")?;
    if !(200..300).contains(&status_code) {
        return Err(format!("下载失败：HTTP {}", status_code));
    }

    let mut file = File::create(dest).map_err(|e| format!("无法创建临时更新文件: {}", e))?;
    let mut buf = vec![0u8; DOWNLOAD_CHUNK];
    let mut downloaded: u64 = 0;

    loop {
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) } == 0 {
            let _ = fs::remove_file(dest);
            return Err("下载中断：读取数据大小失败".to_string());
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(buf.len()) as u32;
        let mut read: u32 = 0;
        if unsafe { WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, to_read, &mut read) } == 0 {
            let _ = fs::remove_file(dest);
            return Err("下载中断：读取数据失败".to_string());
        }
        if read == 0 {
            break;
        }
        if let Err(e) = file.write_all(&buf[..read as usize]) {
            let _ = fs::remove_file(dest);
            return Err(format!("写入更新文件失败: {}", e));
        }
        downloaded += read as u64;
        on_progress(downloaded, total);
    }

    file.flush()
        .map_err(|e| format!("刷新更新文件失败: {}", e))?;
    Ok(downloaded)
}

pub fn check_latest_release() -> UpdateStatus {
    match http_get_bytes(RELEASES_API_URL) {
        Ok((404, _)) => UpdateStatus::NoReleaseYet,
        Ok((_, body)) => match parse_release_json(&body) {
            Ok(info) => {
                if is_newer_version(&info.version, CURRENT_VERSION) {
                    UpdateStatus::Available(info)
                } else {
                    UpdateStatus::UpToDate
                }
            }
            Err(e) => UpdateStatus::Error(e),
        },
        Err(e) => UpdateStatus::Error(e),
    }
}

pub fn spawn_check_thread(ctx: egui::Context) -> Receiver<UpdateStatus> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("update-check".to_string())
        .spawn(move || {
            let status = check_latest_release();
            let _ = tx.send(status);
            ctx.request_repaint();
        })
        .expect("failed to spawn update check thread");
    rx
}

pub fn spawn_download_and_apply_thread(
    ctx: egui::Context,
    info: ReleaseInfo,
) -> Receiver<UpdateStatus> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("update-download".to_string())
        .spawn(move || {
            let Some(url) = info.asset_url.clone() else {
                let _ = tx.send(UpdateStatus::Error(
                    "该 Release 未包含 .exe 安装包，请手动前往 GitHub 下载".to_string(),
                ));
                ctx.request_repaint();
                return;
            };

            let dest: PathBuf = match std::env::current_exe() {
                Ok(p) => p.with_extension("exe.new"),
                Err(e) => {
                    let _ = tx.send(UpdateStatus::Error(format!("无法获取程序路径: {}", e)));
                    ctx.request_repaint();
                    return;
                }
            };

            let mut last_report = 0u64;
            let version = info.version.clone();
            let res = http_download_to_file(&url, &dest, |downloaded, total| {
                let known_total = total.or(info.asset_size);
                if downloaded - last_report >= 64 * 1024
                    || known_total.is_some_and(|t| downloaded >= t)
                {
                    last_report = downloaded;
                    let _ = tx.send(UpdateStatus::Downloading {
                        version: version.clone(),
                        downloaded,
                        total: known_total,
                    });
                    ctx.request_repaint();
                }
            });

            match res {
                Ok(_) => match apply_downloaded_update(&dest) {
                    Ok(()) => {
                        let _ = tx.send(UpdateStatus::ReadyToRestart);
                    }
                    Err(e) => {
                        let _ = tx.send(UpdateStatus::Error(e));
                    }
                },
                Err(e) => {
                    let _ = tx.send(UpdateStatus::Error(e));
                }
            }
            ctx.request_repaint();
        })
        .expect("failed to spawn update download thread");
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_semver("0.10.3-beta.1"), Some((0, 10, 3)));
        assert_eq!(parse_semver("V1.2"), Some((1, 2, 0)));
        assert_eq!(parse_semver("invalid"), None);

        assert!(is_newer_version("v0.2.1", "0.2.0"));
        assert!(is_newer_version("v1.0.0", "0.9.9"));
        assert!(!is_newer_version("v0.2.0", "0.2.0"));
        assert!(!is_newer_version("v0.1.9", "0.2.0"));
    }

    #[test]
    fn parse_release_selects_exe_asset() {
        let json = br#"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/pr1smx/mouse-lite/releases/tag/v0.3.0",
            "body": "Bug fixes and Corsair updates",
            "assets": [
                {
                    "name": "mouse-lite.exe.sha256",
                    "browser_download_url": "https://example.com/sha256",
                    "size": 90
                },
                {
                    "name": "mouse-lite.exe",
                    "browser_download_url": "https://example.com/mouse-lite.exe",
                    "size": 4000000
                }
            ]
        }"#;
        let info = parse_release_json(json).expect("valid release JSON");
        assert_eq!(info.version, "0.3.0");
        assert_eq!(info.asset_url.as_deref(), Some("https://example.com/mouse-lite.exe"));
        assert_eq!(info.asset_size, Some(4_000_000));
    }
}
