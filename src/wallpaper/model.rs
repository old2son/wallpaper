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

/// 取文件名用于展示；取不到就退回完整路径，保证界面上永远有字。
///
/// 界面、启动提示、托盘菜单都在用同一份逻辑，所以放在这里而不是各写一遍。
pub fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 判断扩展名是否是当前计划支持的**动态**格式。
///
/// 注意：这只是**前置过滤**，真正能不能解码由 mpv 决定。
/// 这里放行 mp4/webm/mkv/mov/m4v，其余交给 mpv 报错，避免我们自己维护一份解码器白名单。
///
/// **GIF 也算动态**：Windows 的静态壁纸接口只画第一帧（这就是"设了 GIF 不动"
/// 的原因），要走 mpv 才会真的动起来。
pub fn is_supported_video(path: &Path) -> bool {
    const SUPPORTED: [&str; 6] = ["mp4", "webm", "mkv", "mov", "m4v", "gif"];
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED.iter().any(|item| ext.eq_ignore_ascii_case(item)))
        .unwrap_or(false)
}

/// 壁纸文件的类别。
///
/// 两条路**都**由 mpv 渲染（一张 jpg 对 mpv 就是"1 帧的流"），这个分类现在只
/// 影响两件事：配置里记在哪一栏、界面上叫「图片壁纸」还是「视频壁纸」。
/// 分开记是因为用户需要知道"我设的是会动的还是不会动的"，而不是映射两套代码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallpaperKind {
    /// 静态图片：mpv 里用 `--image-display-duration=inf` 停在那一帧。
    Image,
    /// 视频 / 动图：mpv 循环播放。
    Video,
}

impl WallpaperKind {
    /// 界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "图片壁纸",
            Self::Video => "视频壁纸",
        }
    }
}

/// 判断一个文件该走静态图片还是动态播放。
///
/// 顺序很关键：**先判动态再判静态**。GIF 同时满足两个列表，如果先判静态，
/// 它会被交给系统壁纸接口然后停在第一帧——那就回到了"GIF 不动"的老问题。
pub fn classify(path: &Path) -> Option<WallpaperKind> {
    if is_supported_video(path) {
        Some(WallpaperKind::Video)
    } else if is_supported_image(path) {
        Some(WallpaperKind::Image)
    } else {
        None
    }
}

/// 图片格式的前置过滤。
///
/// 图片和 gif 现在走**同一条渲染路径**（mpv 子窗口 + DXGI），这里只剩分类意义：
/// 它决定配置里记在 `image_path` 还是 `video_path`，界面按它显示「图片壁纸 / 视频壁纸」。
/// 真正能不能解码由 mpv 决定，所以只是挡掉一眼就不是壁纸的扩展名。
///
/// **故意不含 gif**：gif 在用户心智里是"动图"，归到动态那一类，
/// 界面上才会显示成视频壁纸，也不会有人问"为什么我的 gif 只画一帧"。
pub fn is_supported_image(path: &Path) -> bool {
    const SUPPORTED: [&str; 7] = ["png", "jpg", "jpeg", "bmp", "tif", "tiff", "webp"];
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED.iter().any(|item| ext.eq_ignore_ascii_case(item)))
        .unwrap_or(false)
}

/// 壁纸的"契合度"：填充 / 适应 / 拉伸 / 居中。
///
/// 以前这是"给系统接口写注册表"用的，现在它变成一组 mpv 属性（见 [`Self::mpv_props`]），
/// 所以**对所有壁纸生效**——图片和视频都按这里铺。
///
/// **没有「平铺」**：mpv 没有 tile 模式，做不出"重复贴满"。与其留一个点了没反应的
/// 选项，不如删掉；旧配置里写了 `"tile"` 的会在反序列化时退回「填充」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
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
}

impl WallpaperFit {
    /// 界面下拉框的显示顺序。
    pub const ALL: [Self; 4] = [Self::Fill, Self::Fit, Self::Stretch, Self::Center];

    /// 界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Fill => "填充",
            Self::Fit => "适应",
            Self::Stretch => "拉伸",
            Self::Center => "居中",
        }
    }

    /// 从英文标识解析，供命令行工具使用。
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "fill" => Some(Self::Fill),
            "fit" => Some(Self::Fit),
            "stretch" => Some(Self::Stretch),
            "center" => Some(Self::Center),
            _ => None,
        }
    }

    /// 映射到 mpv 属性：`(属性名, 值)`。
    ///
    /// 命令行和 IPC 共用这一份表，避免"启动时一种铺法、之后改了又一种"。
    ///
    /// - `panscan=1.0`：等比放大到铺满再裁掉溢出部分（填充）。
    /// - `keepaspect=no`：不保持比例，直接拉满（拉伸，会变形）。
    /// - `video-unscaled=yes`：不缩放，按原始像素居中（居中）。
    pub fn mpv_props(self) -> [(&'static str, &'static str); 3] {
        match self {
            Self::Fill => [
                ("keepaspect", "yes"),
                ("panscan", "1.0"),
                ("video-unscaled", "no"),
            ],
            Self::Fit => [
                ("keepaspect", "yes"),
                ("panscan", "0"),
                ("video-unscaled", "no"),
            ],
            Self::Stretch => [
                ("keepaspect", "no"),
                ("panscan", "0"),
                ("video-unscaled", "no"),
            ],
            Self::Center => [
                ("keepaspect", "yes"),
                ("panscan", "0"),
                ("video-unscaled", "yes"),
            ],
        }
    }
}

/// 反序列化：认不出的值退回「填充」并记一条 warning。
///
/// 必须手写而不是 derive：老配置里有 `"tile"`（平铺已删除），derive 遇到陌生变体
/// 会让**整份配置**解析失败，用户于是丢掉所有壁纸库、收藏和轮播清单。
/// 一个已经被删掉的界面选项，不值得这个代价。
impl<'de> serde::Deserialize<'de> for WallpaperFit {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = <String as serde::Deserialize>::deserialize(deserializer)?;
        match Self::parse(&text) {
            Some(fit) => Ok(fit),
            None => {
                log::warn!("配置里的契合度 `{text}` 不认识（「平铺」已移除），按「填充」铺");
                Ok(Self::Fill)
            }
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
    fn 动图必须归到动态而不是静态() {
        // 这是"设了 GIF 不动"的防线：gif 只能归动态，
        // 静态图片列表里**不允许**出现 gif，否则系统接口只画第一帧。
        assert!(is_supported_video(Path::new("a.gif")));
        assert!(!is_supported_image(Path::new("a.gif")));
        assert_eq!(classify(Path::new("a.gif")), Some(WallpaperKind::Video));
        assert_eq!(classify(Path::new("a.GIF")), Some(WallpaperKind::Video));
    }

    #[test]
    fn 静态图片与视频分类正确() {
        assert_eq!(classify(Path::new("a.jpg")), Some(WallpaperKind::Image));
        assert_eq!(classify(Path::new("a.png")), Some(WallpaperKind::Image));
        assert_eq!(classify(Path::new("a.mp4")), Some(WallpaperKind::Video));
        assert_eq!(classify(Path::new("a.txt")), None);
        assert_eq!(classify(Path::new("a")), None);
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
        // 「平铺」已删除：命令行再传 tile 应该被当成非法值，而不是悄悄接受。
        assert_eq!(WallpaperFit::parse("tile"), None);
        assert_eq!(WallpaperFit::parse("随便写的"), None);
        // 下拉框里每一项都要有文案，漏一个界面上就是空条目。
        assert_eq!(WallpaperFit::ALL.len(), 4, "只剩 4 档");
        for fit in WallpaperFit::ALL {
            assert!(!fit.label().is_empty());
        }
    }

    #[test]
    fn 旧配置里的平铺退回填充而不是让整份配置解析失败() {
        // 这是当年 `SlideshowScope` 踩过的坑：陌生变体让**整份配置**读挂，
        // 用户会连带丢掉壁纸库、收藏和轮播清单。
        let fit: WallpaperFit = serde_json::from_str("\"tile\"").expect("陌生值不能让解析失败");
        assert_eq!(fit, WallpaperFit::Fill);

        let fit: WallpaperFit = serde_json::from_str("\"center\"").expect("正常值照常解析");
        assert_eq!(fit, WallpaperFit::Center);

        let fit: WallpaperFit = serde_json::from_str("\"没见过的值\"").expect("未知值也不能失败");
        assert_eq!(fit, WallpaperFit::Fill);
    }

    #[test]
    fn 契合度映射到_mpv_属性() {
        // 四种铺法必须真的不同：全都映射成同一组属性的话，
        // 界面上点哪个都没变化，而这种 bug 只会被用户发现。
        let fill = WallpaperFit::Fill.mpv_props();
        assert!(fill.contains(&("panscan", "1.0")), "填充要裁掉溢出部分");

        let fit = WallpaperFit::Fit.mpv_props();
        assert!(fit.contains(&("panscan", "0")), "适应不能裁，留黑边");

        let stretch = WallpaperFit::Stretch.mpv_props();
        assert!(stretch.contains(&("keepaspect", "no")), "拉伸要放弃比例");

        let center = WallpaperFit::Center.mpv_props();
        assert!(
            center.contains(&("video-unscaled", "yes")),
            "居中要按原始像素"
        );

        // 任意两档都不能完全相同，否则界面上就是两个按钮一个效果。
        for (index, a) in WallpaperFit::ALL.iter().enumerate() {
            for b in &WallpaperFit::ALL[index + 1..] {
                assert_ne!(
                    a.mpv_props(),
                    b.mpv_props(),
                    "{} 与 {} 不能同效",
                    a.label(),
                    b.label()
                );
            }
        }
    }

    #[test]
    fn 壁纸状态文案() {
        assert_eq!(WallpaperStatus::default(), WallpaperStatus::Empty);
        assert_eq!(WallpaperStatus::Active.label(), "壁纸已生效");
        assert_eq!(WallpaperStatus::Ready.label(), "待应用");
    }
}
