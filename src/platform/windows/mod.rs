//! Windows 平台实现。
//!
//! 目录职责：
//! - [`dpi`]：进程 DPI 感知声明（必须在创建任何窗口之前执行）。
//! - [`desktop_wallpaper`]：静态壁纸设置与回读（`SPI_SETDESKWALLPAPER`）。
//! - [`dialog`]：系统原生文件选择对话框（`IFileOpenDialog`）。
//! - [`desktop`]：探测 Progman / WorkerW / SHELLDLL_DefView 的真实层级（只读），
//!   以及后续的桌面挂载逻辑。
//! - [`window`]：壁纸宿主窗口的创建、棋盘格绘制与消息循环。
//! - `job`（步骤 4）：Job Object，把 mpv 子进程的生命周期绑到主进程上。
//!
//! 分层约定：**所有 `unsafe` 和 Win32 调用都收在本目录内**。
//! 上层（`wallpaper`、`ui`）只看到安全接口，不直接接触 Win32 类型。

pub mod desktop;
pub mod desktop_wallpaper;
pub mod dialog;
pub mod dpi;
pub mod window;
