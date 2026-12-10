//! 壁纸业务层。
//!
//! - [`model`]：纯数据类型（壁纸状态、契合度、壁纸源）。
//! - [`command`]：界面发往宿主线程的播放命令。
//! - [`host`]：宿主窗口所在的后台线程，负责创建/关闭窗口、启动播放器。
//! - [`library`]：本地壁纸库，把用户的文件夹扫成可浏览的文件清单。
//! - [`manager`]：编排者，UI 只跟它打交道。
//! - [`player`]：mpv 子进程播放器与 JSON IPC 控制通道。
//! - [`service`]：进程级服务，持有管理器，界面/托盘/主线程共享它。
//! - [`slideshow`]：定时轮播，跑在独立线程里（收进托盘也要继续轮）。

pub mod command;
#[cfg(windows)]
pub mod host;
pub mod library;
pub mod manager;
pub mod model;
pub mod player;
#[cfg(windows)]
pub mod screensaver;
pub mod service;
pub mod slideshow;

pub use command::{Fade, PlayerCommand};
#[cfg(windows)]
pub use host::{VideoReport, WallpaperHost};
pub use library::LibraryItem;
pub use manager::WallpaperManager;
pub use model::{PlaybackState, WallpaperFit, WallpaperKind, WallpaperStatus};
pub use service::{Busy, ManagerGuard, Service, StartupReport, TaskResult, ViewState};
pub use slideshow::{interval_label, Slideshow, SlideshowRunner, Transition};
