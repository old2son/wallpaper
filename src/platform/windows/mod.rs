//! Windows 平台实现。
//!
//! 目录职责：
//! - [`dpi`]：进程 DPI 感知声明（必须在创建任何窗口之前执行）。
//! - [`desktop_wallpaper`]：静态壁纸设置与回读（`SPI_SETDESKWALLPAPER`）。
//! - [`dialog`]：系统原生文件选择对话框（`IFileOpenDialog`）。
//! - [`desktop`]：探测 Progman / WorkerW / SHELLDLL_DefView 的真实层级（只读），
//!   以及后续的桌面挂载逻辑。
//! - `window`（阶段 1）：壁纸宿主窗口的创建、样式、尺寸与消息循环。
//! - `job`（阶段 2）：Job Object，把 mpv 子进程的生命周期绑到主进程上。

pub mod desktop;
pub mod desktop_wallpaper;
pub mod dialog;
pub mod dpi;
