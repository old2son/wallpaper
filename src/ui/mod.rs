//! egui 管理界面。
//!
//! - [`app`]：三栏主界面（左：壁纸库导航 / 中：内容列表 / 右：预览与参数）。
//! - [`thumbs`]：列表缩略图的后台加载与缓存。

pub mod app;
pub mod thumbs;

pub use app::run;
