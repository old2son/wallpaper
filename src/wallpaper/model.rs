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
}
