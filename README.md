# Mouse Lite

一个用于替代臃肿 Razer Synapse（雷云）和 Corsair iCUE 的超轻量级 **Windows 无线鼠标控制台**，使用 **Rust + `eframe`/`egui` + 原生 Win32 HID / WinHTTP API** 编写。

单文件免安装，零常驻后台服务、零遥测、零云账户依赖。现已支持 **Razer（雷蛇）** 与 **Corsair（海盗船 M75 AIR Wireless / Bragi SLIPSTREAM）** 双品牌，并内置 **GitHub Releases 自动更新**。

## 功能特性

- **双品牌自动识别 & 主题色切换**
  - 自动扫描并切换多台已连接鼠标，界面强调色随品牌切换（雷蛇绿 / 海盗船黄）。
  - **Corsair M75 AIR 免管理员权限**：通过 Vendor-Defined HID（`UP=0xFF42, U=0x0001`）直接通信，启动零 UAC 弹窗。
  - **Razer 按需提权**：默认以普通权限（`asInvoker`）启动；仅当检测到雷蛇鼠标且受 Windows 权限限制时，点击顶部“以管理员身份重启”即可。
- **实时电量与系统托盘数字图标**
  - 在 Windows 右下角系统托盘动态渲染 **32×32 高清电量数字徽章**（含底部电量条与状态色边框）。
  - 后台工作线程每 60 秒自动轮询电量与充电状态，主窗口隐藏时零 UI 渲染开销。
  - 左键单击/双击托盘图标恢复主窗口；右键菜单支持查看状态、立即刷新电量、彻底退出程序。
- **DPI 管理**
  - Razer：读取、新增/删除、编辑并写入 1–5 档板载 DPI 档位，支持 X/Y 轴独立调节。
  - Corsair M75 AIR：单档 100–26,000 DPI 实时调节与 X/Y 轴独立设置；自动切换软件模式、发送 10s 心跳保活，并在本地保存偏好 DPI 以便唤醒/重启后自动恢复。
- **回报率（轮询率）**：按设备能力动态显示（Razer `125/500/1000 Hz`；M75 AIR `125/250/500/1000/2000 Hz`），切换后自动等待接收器 USB 重枚举并恢复连接。
- **电源与传感器**：自定义自动休眠时间、低电量提醒阈值（Razer）以及直线修正 / Angle Snapping 开关（Corsair）。
- **Windows 系统指针快捷设置**：直连 `SystemParametersInfoW` 调节指针速度（1–20）与“提高指针精确度（鼠标加速）”。
- **GitHub Releases 自动更新**
  - 启动后静默检查 [`pr1smx/mouse-lite`](https://github.com/pr1smx/mouse-lite/releases) 最新 Release（也可点击底部版本号手动检查）。
  - 使用原生 WinHTTP 下载新版 `.exe`（优先匹配 `mouse-lite.exe`，兼容旧版 `razer-lite.exe`），校验 PE 头后原子替换并自动重启。
- **命令行只读探测模式**：运行 `mouse-lite.exe --probe` 在终端输出所有兼容鼠标的固件、电量、充电状态、回报率、DPI、直线修正与休眠设置（零写入）。

## 设备兼容性

### Corsair（海盗船 · Bragi 协议 · 免管理员）

| 设备 | PID | 验证状态 |
| :--- | :---: | :--- |
| **Corsair M75 AIR Wireless** | `0x1BF2`（经 `0x1BA6` 接收器） | **实机已完整验证**（读/写/电量/DPI/回报率/休眠/直线修正） |
| Corsair M75 AIR (Wired) | `0x1BF1` | 预设支持 |
| 其他 `VID_1B1C` Bragi `FF42:0001` 设备 | `*` | 通用回退支持 |

### Razer（雷蛇 · 90 字节 Feature Report · 按需管理员）

| 设备 | PID (2.4G) | 验证状态 |
| :--- | :---: | :--- |
| **Razer Orochi V2 (2.4G)** | `0x0094` | **实机已完整验证**（读/写/托盘） |
| Razer Orochi V2 2026 (2.4G) | `0x00E0` | 预设支持（`tx_id = 0x1F`） |
| Razer Viper V2 Pro (2.4G) | `0x00A6` | 预设支持（未实机测试） |
| Razer DeathAdder V3 Pro (2.4G) | `0x00B7` | 预设支持（未实机测试） |
| Razer Viper V3 HyperSpeed (2.4G) | `0x00B8` | 预设支持（未实机测试） |
| Razer Basilisk V3 X HyperSpeed (2.4G) | `0x00B9` | 预设支持（未实机测试） |
| 其他 `VID_1532` 91 字节 Feature 设备 | `*` | 通用回退（支持 `0x1F`/`0xFF` 探测） |

## 编译与发布

环境要求：Windows 10/11 + Rust（`x86_64-pc-windows-msvc` 或 `x86_64-pc-windows-gnullvm`）。

```powershell
# 运行单元测试（Razer 协议、Corsair Bragi 协议、托盘渲染、自动更新语义版本等）
cargo test

# 命令行只读探测本机鼠标（海盗船免提权，雷蛇需管理员终端）
cargo run -- --probe

# 编译最小化单文件 Release 可执行文件
cargo build --release
```

### 发布新版本（触发自动更新）

仓库内置 `.github/workflows/release.yml`。修改 `Cargo.toml` 版本号并推送 `v*` 标签即可自动在 GitHub Actions 中构建 Windows Release 并上传 `mouse-lite.exe` 与 SHA-256 校验文件：

```powershell
git tag v0.2.0
git push origin main --tags
```

## 项目结构

```text
src/
├── main.rs                 # 入口、旧更新文件清理、中文字体加载、--probe 模式
├── model.rs                # 跨品牌数据模型、能力描述与 MouseDriver trait
├── drivers/
│   ├── mod.rs              # 多品牌设备枚举与打开分发
│   ├── razer/              # Razer 90 字节协议与 Feature Report 传输
│   └── corsair/            # Corsair Bragi 协议、模式切换与 Overlapped Interrupt 传输
├── updater.rs              # 原生 WinHTTP GitHub Releases 检查、下载与原子替换
├── app.rs                  # 多品牌深色 GUI、更新横幅与托盘最小化
├── tray.rs                 # 原生 Win32 托盘消息线程、32×32 电量数字徽章
├── worker.rs               # 后台 HID 工作线程（DPI 持久化、10s 心跳、60s 电量、重枚举重试）
└── win_mouse.rs            # Windows 系统指针速度与鼠标加速控制
.github/workflows/release.yml
build.rs                    # 向主二进制嵌入 UAC manifest (asInvoker)
mouse-lite.exe.manifest
```

## License

MIT License — see [LICENSE](LICENSE).
