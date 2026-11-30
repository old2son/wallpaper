//! 壁纸业务层。
//!
//! - [`model`]：纯数据类型（壁纸状态、契合度、壁纸源）。
//! - [`manager`]：编排者，UI 只跟它打交道。
//! - `player`：播放器抽象 trait 与 mpv 子进程实现（阶段 2）。

pub mod manager;
pub mod model;
pub mod player;

pub use manager::WallpaperManager;
pub use model::{ApplyReport, PlaybackState, WallpaperFit, WallpaperStatus};
