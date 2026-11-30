//! 壁纸业务层。
//!
//! - [`model`]：纯数据类型（播放状态、壁纸源）。
//! - `manager`：编排者，UI 只跟它打交道（阶段 2）。
//! - `player`：播放器抽象 trait 与 mpv 子进程实现（阶段 2）。

pub mod manager;
pub mod model;
pub mod player;

pub use model::PlaybackState;
