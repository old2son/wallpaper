//! 壁纸业务层。
//!
//! - [`model`]：纯数据类型（壁纸状态、契合度、壁纸源）。
//! - [`host`]：宿主窗口所在的后台线程，负责创建/关闭窗口。
//! - [`manager`]：编排者，UI 只跟它打交道。
//! - `player`：播放器抽象 trait 与 mpv 子进程实现（步骤 3）。

#[cfg(windows)]
pub mod host;
pub mod manager;
pub mod model;
pub mod player;

#[cfg(windows)]
pub use host::WallpaperHost;
pub use manager::WallpaperManager;
pub use model::{ApplyReport, PlaybackState, WallpaperFit, WallpaperStatus};
