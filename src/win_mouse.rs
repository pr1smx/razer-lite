//! Windows system pointer settings via `SystemParametersInfoW`.

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETMOUSE, SPI_GETMOUSESPEED,
    SPI_SETMOUSE, SPI_SETMOUSESPEED,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinMouseSettings {
    pub speed: i32,
    pub enhance_precision: bool,
}

pub fn read_win_mouse_settings() -> Result<WinMouseSettings, String> {
    let mut speed: i32 = 10;
    let ok_speed = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSESPEED,
            0,
            (&mut speed as *mut i32) as *mut _,
            0,
        )
    };
    if ok_speed == 0 {
        return Err(format!("读取系统指针速度失败 (错误码 {})", unsafe {
            GetLastError()
        }));
    }

    let mut params = [0i32; 3];
    let ok_accel = unsafe {
        SystemParametersInfoW(SPI_GETMOUSE, 0, params.as_mut_ptr() as *mut _, 0)
    };
    if ok_accel == 0 {
        return Err(format!("读取指针精确度失败 (错误码 {})", unsafe {
            GetLastError()
        }));
    }

    Ok(WinMouseSettings {
        speed: speed.clamp(1, 20),
        enhance_precision: params[2] != 0,
    })
}

pub fn set_win_mouse_speed(speed: i32) -> Result<(), String> {
    let clamped = speed.clamp(1, 20);
    // SPI_SETMOUSESPEED takes the integer value directly cast to pvParam.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSESPEED,
            0,
            clamped as usize as *mut _,
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    if ok == 0 {
        return Err(format!("设置系统指针速度失败 (错误码 {})", unsafe {
            GetLastError()
        }));
    }
    Ok(())
}

pub fn set_win_enhance_precision(enabled: bool) -> Result<(), String> {
    let mut params: [i32; 3] = if enabled { [6, 10, 1] } else { [0, 0, 0] };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSE,
            0,
            params.as_mut_ptr() as *mut _,
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    if ok == 0 {
        return Err(format!("设置指针精确度失败 (错误码 {})", unsafe {
            GetLastError()
        }));
    }
    Ok(())
}
