//! Windows 平台实现。
//!
//! 目录职责：
//! - [`dpi`]：进程 DPI 感知声明（必须在创建任何窗口之前执行）。
//! - [`desktop_wallpaper`]：读当前系统壁纸、让 Explorer 重绘桌面（不再负责设置）。
//! - [`dialog`]：系统原生文件选择对话框（`IFileOpenDialog`）。
//! - [`desktop`]：探测 Progman / WorkerW / SHELLDLL_DefView 的真实层级（**只读**）。
//! - [`mount`]：把宿主窗口挂进桌面层（会改动桌面层级，**唯一的高风险模块**）。
//! - [`image_view`]：静态图片渲染器（自己的 DXGI swapchain + Direct2D，
//!   在壁纸层里做交叉溶解——不碰图标，也不需要盖一层顶层遮罩）。
//! - [`capture`]：屏幕截图（纯 GDI），用于拿"画面上到底有什么"的客观证据。
//! - [`d3d_probe`]：D3D11 呈现探针，验证 GPU 呈现能否出现在桌面层。
//! - [`window`]：壁纸宿主窗口的创建、棋盘格绘制与消息循环。
//! - [`job`]：Job Object，把 mpv 子进程的生命周期绑到主进程上。
//! - [`single_instance`]：命名互斥量，保证同时只有一个壁纸进程。
//! - [`tray`]：托盘图标（界面关掉后程序靠它继续存活并接受操作）。
//! - [`thumbnail`]：用系统 Shell 缩略图接口给界面取预览图（零新依赖）。
//! - [`app_icon`]：程序封面，窗口图标与托盘图标共用同一张图。
//! - [`screensaver`]：屏保要用的系统交互——隐藏光标、判定"用户回来了"。
//! - [`screensaver_settings`]：把「用哪个 `.scr`、等多久、恢复时是否登录」写进
//!   系统（注册表 + SPI + 广播），让 Windows 认得并自动启动。
//!
//! 探测与挂载刻意拆成两个模块：前者只能读，后者会改桌面。混在一起以后
//! 没人敢保证 `probe` 子命令还是只读的。
//!
//! 分层约定：**所有 `unsafe` 和 Win32 调用都收在本目录内**。
//! 上层（`wallpaper`、`ui`）只看到安全接口，不直接接触 Win32 类型。

pub mod app_icon;
pub mod capture;
pub mod d3d_probe;
pub mod desktop;
pub mod desktop_wallpaper;
pub mod dialog;
pub mod dpi;
pub mod image_view;
pub mod job;
pub mod mount;
pub mod screensaver;
pub mod screensaver_settings;
pub mod single_instance;
pub mod thumbnail;
pub mod tray;
pub mod window;
