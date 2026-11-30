//! 壁纸数据类型。
//!
//! 这里只放**不依赖平台**的纯数据，方便写单元测试，也方便 UI 层直接引用。

use std::path::{Path, PathBuf};

/// 播放状态。
///
/// 只用这四个状态描述播放器，UI 的按钮文案全由它派生，
/// 避免"界面显示播放中、实际已暂停"这类状态不一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackState {
    /// 没有加载任何视频（首次启动或视频被删除）。
    #[default]
    Idle,
    /// 正在播放。
    Playing,
    /// 已暂停。
    Paused,
    /// 播放器启动失败或视频无法解码，详情见日志。
    Failed,
}

impl PlaybackState {
    /// 给 UI 用的中文描述。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "未设置壁纸",
            Self::Playing => "播放中",
            Self::Paused => "已暂停",
            Self::Failed => "播放失败",
        }
    }

    /// 当前是否有一个播放器实例在跑（无论是否暂停）。
    pub fn has_player(&self) -> bool {
        matches!(self, Self::Playing | Self::Paused)
    }
}

/// 一个视频壁纸源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSource {
    /// 绝对路径。
    pub path: PathBuf,
    /// 文件名，用于界面展示（不给用户看完整路径的时候用）。
    pub display_name: String,
}

impl VideoSource {
    /// 从路径构造。
    ///
    /// 文件名取不到时回退到完整路径，保证界面上永远有东西可显示，
    /// 不会出现空白按钮。
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let display_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self { path, display_name }
    }

    /// 视频文件当前是否还存在（启动恢复时必须校验，否则会拿一个已删除的路径去播放）。
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }
}

/// 判断扩展名是否是当前计划支持的视频格式。
///
/// 注意：这只是**前置过滤**，真正能不能解码由 mpv 决定。
/// 这里放行 mp4/webm/mkv/mov，其余交给 mpv 报错，避免我们自己维护一份解码器白名单。
pub fn is_supported_video(path: &Path) -> bool {
    const SUPPORTED: [&str; 5] = ["mp4", "webm", "mkv", "mov", "m4v"];
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED.iter().any(|item| ext.eq_ignore_ascii_case(item)))
        .unwrap_or(false)
}

/// 静态壁纸支持的图片格式。
///
/// 同样只是前置过滤：最终能不能显示由 **Windows 自带的图像编解码器** 决定
/// （jpg/png/bmp/gif/tiff 是系统内置的，webp 需要系统装了对应扩展）。
pub fn is_supported_image(path: &Path) -> bool {
    const SUPPORTED: [&str; 8] = ["png", "jpg", "jpeg", "bmp", "gif", "tif", "tiff", "webp"];
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED.iter().any(|item| ext.eq_ignore_ascii_case(item)))
        .unwrap_or(false)
}

/// 静态壁纸的"契合度"，对应 Windows 个性化设置里的
/// 「选择契合度」：填充 / 适应 / 拉伸 / 居中 / 平铺。
///
/// 之所以要自己管这个：`SystemParametersInfo(SPI_SETDESKWALLPAPER)` 只负责换图，
/// 不负责怎么铺；用户的系统设置如果是"居中"，一张 4K 图会缩在屏幕中间。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperFit {
    /// 填满屏幕，超出部分裁掉（默认，最像"壁纸"）。
    #[default]
    Fill,
    /// 完整显示，不足部分留黑边。
    Fit,
    /// 拉伸铺满，会变形。
    Stretch,
    /// 原始尺寸居中。
    Center,
    /// 原始尺寸平铺。
    Tile,
}

impl WallpaperFit {
    /// 界面下拉框的显示顺序。
    pub const ALL: [Self; 5] = [
        Self::Fill,
        Self::Fit,
        Self::Stretch,
        Self::Center,
        Self::Tile,
    ];

    /// 界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Fill => "填充",
            Self::Fit => "适应",
            Self::Stretch => "拉伸",
            Self::Center => "居中",
            Self::Tile => "平铺",
        }
    }

    /// 从英文标识解析，供命令行工具使用。
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "fill" => Some(Self::Fill),
            "fit" => Some(Self::Fit),
            "stretch" => Some(Self::Stretch),
            "center" => Some(Self::Center),
            "tile" => Some(Self::Tile),
            _ => None,
        }
    }
}

/// 壁纸的整体状态，界面状态点由它驱动。
///
/// 和 [`PlaybackState`] 的区别：`PlaybackState` 描述**视频播放器**，
/// 这里描述**壁纸是否已经铺到桌面上**。静态壁纸没有播放概念，两者不能混用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WallpaperStatus {
    /// 没设置过壁纸。
    #[default]
    Empty,
    /// 选好了图片但还没点"应用"。
    Ready,
    /// 已经铺到桌面上。
    Active,
    /// 设置过程出错。
    Failed,
}

impl WallpaperStatus {
    /// 界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "未设置壁纸",
            Self::Ready => "待应用",
            Self::Active => "壁纸已生效",
            Self::Failed => "设置失败",
        }
    }
}

/// 一次设置壁纸的结果。
///
/// `verified` 来自**回读校验**，因为 Win32 的返回值只能说明"调用没报错"，
/// 说明不了"壁纸真的换了"，上层需要据此给出不同级别的提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    /// 实际下发的路径（已做过规范化的绝对路径）。
    pub path: PathBuf,
    /// 回读到的系统壁纸与我们下发的路径是否一致。
    pub verified: bool,
    /// 回读到的系统当前壁纸。`None` 表示系统用纯色壁纸或回读失败。
    pub actual: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 从路径取文件名() {
        let source = VideoSource::from_path(r"D:\videos\rain.mp4");
        assert_eq!(source.display_name, "rain.mp4");
    }

    #[test]
    fn 路径没有文件名时回退到完整路径() {
        let source = VideoSource::from_path(r"D:\videos\");
        assert!(!source.display_name.is_empty());
    }

    #[test]
    fn 扩展名判断不区分大小写() {
        assert!(is_supported_video(Path::new("a.MP4")));
        assert!(is_supported_video(Path::new("a.webm")));
        assert!(!is_supported_video(Path::new("a.txt")));
        assert!(!is_supported_video(Path::new("a")));
    }

    #[test]
    fn 状态文案与播放器判定() {
        assert!(PlaybackState::Playing.has_player());
        assert!(PlaybackState::Paused.has_player());
        assert!(!PlaybackState::Idle.has_player());
        assert_eq!(PlaybackState::Failed.label(), "播放失败");
    }

    #[test]
    fn 图片扩展名过滤() {
        assert!(is_supported_image(Path::new(r"D:\pics\a.JPG")));
        assert!(is_supported_image(Path::new("a.webp")));
        assert!(is_supported_image(Path::new("a.tiff")));
        assert!(!is_supported_image(Path::new("a.mp4")));
        assert!(!is_supported_image(Path::new("没有扩展名")));
    }

    #[test]
    fn 契合度默认填充且可解析() {
        assert_eq!(WallpaperFit::default(), WallpaperFit::Fill);
        assert_eq!(WallpaperFit::parse("FIT"), Some(WallpaperFit::Fit));
        assert_eq!(WallpaperFit::parse("tile"), Some(WallpaperFit::Tile));
        assert_eq!(WallpaperFit::parse("随便写的"), None);
        // 下拉框里每一项都要有文案，漏一个界面上就是空条目。
        for fit in WallpaperFit::ALL {
            assert!(!fit.label().is_empty());
        }
    }

    #[test]
    fn 壁纸状态文案() {
        assert_eq!(WallpaperStatus::default(), WallpaperStatus::Empty);
        assert_eq!(WallpaperStatus::Active.label(), "壁纸已生效");
        assert_eq!(WallpaperStatus::Ready.label(), "待应用");
    }
}
