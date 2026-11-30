//! Rust 动态视频壁纸 —— crate 根。
//!
//! 分层约定（重要，后续所有代码都遵守）：
//!
//! - [`ui`]：egui 管理界面，只负责交互，不直接碰 Win32。
//! - [`wallpaper`]：壁纸业务编排（管理器 / 播放器 / 数据模型）。
//! - [`platform`]：平台能力，**所有 `unsafe` 与 Win32 调用都限制在这里**。
//! - [`storage`]：配置持久化，纯数据层，不依赖平台。
//!
//! 依赖方向只能是 `ui -> wallpaper -> platform`，反向依赖一律不允许。
//! 这样将来把播放器从 "mpv 子进程" 换成 "libmpv 内嵌" 时，改动被限制在
//! `wallpaper` 内部，UI 和平台层完全不用动。

pub mod logging;
pub mod platform;
pub mod storage;
pub mod ui;
pub mod wallpaper;
