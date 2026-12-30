# Razer Lite

一个用于替代臃肿 Razer Synapse（雷云）的超轻量级 **Windows 雷蛇无线鼠标控制 GUI**，使用 **Rust + `eframe`/`egui` + 原生 Win32 HID API** 编写。

单文件免安装（Release 约 **3.6 MB**），零常驻后台服务、零遥测、零云账户依赖。

## 功能特性

- **实时电量与系统托盘数字图标**
  - 在 Windows 右下角系统托盘动态渲染 **32×32 高清电量数字徽章**（含底部电量条与状态色边框）。
  - 配色区分：`>50%` 雷蛇绿 / `20%–50%` 琥珀黄 / `<20%` 红色 / 休眠或未连接为灰色。
  - 悬停查看设备名、电量、当前 DPI 与回报率；支持 Explorer 重启后自动恢复托盘图标。
- **关闭自动隐藏到托盘 & 后台监测**
  - 点击窗口 `×` 默认隐藏到系统托盘（底部可随时切换），后台工作线程独立每 60 秒轮询一次电量，主窗口隐藏时零 UI 渲染开销。
  - 左键单击/双击托盘图标恢复主窗口；右键菜单支持查看状态、立即刷新电量、彻底退出程序。
- **板载 DPI 档位管理（1–5 档）**
  - 读取、新增/删除、编辑并写入鼠标板载内存；支持 X/Y 轴独立调节与常用预设（400–6400）。
  - 双击档位卡片或点击按钮即可切换当前激活档位，写入时自动同步当前生效 DPI。
- **回报率（轮询率）**：`125 Hz` / `500 Hz` / `1000 Hz` 一键切换，立即生效。
- **电源与节能**：自定义自动休眠时间（1–15 分钟，含快捷预设）与低电量提醒阈值（5%–25%）。
- **Windows 系统指针快捷设置**：直连 `SystemParametersInfoW` 调节指针速度（1–20）与“提高指针精确度（鼠标加速）”。
- **命令行只读探测模式**：运行 `razer-lite.exe --probe` 在终端输出设备固件、序列号、电量、回报率、DPI 档位与节能设置（零写入）。

## 设备兼容性

| 设备 | PID (2.4G) | 验证状态 |
| :--- | :---: | :--- |
| **Razer Orochi V2 (2.4G)** | `0x0094` | **实机已完整验证**（读/写/托盘） |
| Razer Orochi V2 2026 (2.4G) | `0x00E0` | 预设支持（`tx_id = 0x1F`） |
| Razer Viper V2 Pro (2.4G) | `0x00A6` | 预设支持（未实机测试） |
| Razer DeathAdder V3 Pro (2.4G) | `0x00B7` | 预设支持（未实机测试） |
| Razer Viper V3 HyperSpeed (2.4G) | `0x00B8` | 预设支持（未实机测试） |
| Razer Basilisk V3 X HyperSpeed (2.4G) | `0x00B9` | 预设支持（未实机测试） |
| 其他 `VID_1532` 91 字节 Feature 设备 | `*` | 通用回退（支持 `0x1F`/`0xFF` 探测） |

## 为什么需要管理员权限？

Windows 会阻止普通用户权限（Medium Integrity）进程打开活动系统鼠标的 `MI_00` HID 控制接口（`CreateFileW` 返回 `ERROR_ACCESS_DENIED / 5`）。

本项目通过内嵌 [razer-lite.exe.manifest](razer-lite.exe.manifest) 在启动时按需请求 UAC 提权（`requireAdministrator`），从而直接通过 `HidD_SetFeature` / `HidD_GetFeature` 与鼠标通信，无需像 Razer Synapse 那样安装常驻 `SYSTEM` 服务或驱动。程序也内置了低权限检测与“以管理员身份重启”按钮作为兜底。

## 编译与使用

环境要求：Windows 10/11 + Rust（`x86_64-pc-windows-msvc`）+ MSVC Build Tools。

```powershell
# 运行单元测试（协议编解码、DPI 档位、托盘像素渲染等）
cargo test

# 命令行只读探测本机雷蛇鼠标（需管理员终端）
cargo run -- --probe

# 编译最小化单文件 Release 可执行文件（约 3.6 MB）
cargo build --release
```

编译产物位于 `target\release\razer-lite.exe`。

> 提示：Windows 默认可能会把新程序的托盘图标折叠到右下角 `^` 溢出菜单中，展开后将电量数字图标拖到任务栏即可常驻显示。

## 项目结构

```text
src/
├── main.rs       # 入口、中文字体加载、窗口图标与 --probe 模式
├── app.rs        # 深色雷蛇绿主题 GUI、DPI 编辑器与关闭隐藏托盘逻辑
├── tray.rs       # 原生 Win32 托盘消息线程、32×32 电量数字徽章与右键菜单
├── worker.rs     # 后台 HID 工作线程（独立 60s 自动电量轮询与托盘同步）
├── hid_win.rs    # Windows SetupDi 枚举、权限诊断与 91 字节 Feature 传输
├── protocol.rs   # Razer 90 字节协议编解码、设备表与单元测试
└── win_mouse.rs  # Windows 系统指针速度与鼠标加速控制
build.rs          # 向主二进制嵌入 UAC manifest
razer-lite.exe.manifest
```

## License

MIT License — see [LICENSE](LICENSE).
