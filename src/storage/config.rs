//! 配置文件读写。
//!
//! 位置：`%APPDATA%\test-wallpaper\config.json`
//!
//! 三个设计要点：
//! 1. **原子写**：先写 `.tmp` 再 `rename` 覆盖。直接写目标文件的话，写到一半断电
//!    会留下半截 JSON，下次启动直接解析失败、用户的配置全丢。
//! 2. **`schema` 字段**：给未来升级留出口。配置结构变了可以按版本号做迁移，
//!    而不是一改结构就让老用户的配置失效。
//! 3. **`#[serde(default)]`**：老配置文件里缺失的字段自动取默认值，新增字段不会
//!    让旧配置解析失败。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::wallpaper::model::WallpaperFit;
use crate::wallpaper::slideshow::Slideshow;

/// 配置文件结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 配置结构版本，用于将来做迁移。
    pub schema: u32,
    /// 当前图片壁纸的绝对路径；`None` 表示还没设置过。
    pub image_path: Option<PathBuf>,
    /// 画面契合度（填充 / 适应 / 拉伸 / 居中）。
    ///
    /// 名字保留 `image_fit` 是为了不破坏老配置；它现在对**所有**壁纸生效，
    /// 图片和视频都按这里铺（都由 mpv 渲染）。
    pub image_fit: WallpaperFit,
    /// 当前壁纸视频的绝对路径；`None` 表示还没设置过。
    pub video_path: Option<PathBuf>,
    /// 音量，0–100。保存在配置里，下次启动沿用。
    pub volume: u8,
    /// 是否静音。视频壁纸默认静音，避免开机就出声。
    pub muted: bool,
    /// 是否循环播放。
    pub loop_playback: bool,
    /// 全屏应用前台时是否自动暂停壁纸（省 GPU）。
    pub pause_when_fullscreen: bool,
    /// 本地壁纸库要扫描的文件夹。为空表示"还没加过文件夹"，
    /// 首次运行由服务层填上「图片」「视频」这类默认目录。
    pub library_folders: Vec<PathBuf>,
    /// 是否递归扫描子目录。关掉之后「全部」只列各文件夹第一层。
    pub scan_recursive: bool,
    /// 收藏的壁纸路径。只是"标记"，不复制文件——
    /// 用户删掉原文件后收藏项自然失效，界面会把它标灰。
    pub favorites: Vec<PathBuf>,
    /// 轮播设置（开关 / 间隔 / 顺序 / 图片清单）。
    pub slideshow: Slideshow,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema: 1,
            image_path: None,
            image_fit: WallpaperFit::Fill,
            video_path: None,
            volume: 50,
            muted: true,
            loop_playback: true,
            pause_when_fullscreen: true,
            library_folders: Vec::new(),
            scan_recursive: true,
            favorites: Vec::new(),
            slideshow: Slideshow::default(),
        }
    }
}

impl Config {
    /// 加一个要扫描的文件夹。已经在列表里时返回 `false`（调用方据此决定要不要存盘）。
    pub fn add_library_folder(&mut self, path: PathBuf) -> bool {
        let key = path_key(&path);
        if self
            .library_folders
            .iter()
            .any(|item| path_key(item) == key)
        {
            return false;
        }
        self.library_folders.push(path);
        true
    }

    /// 移除一个文件夹，返回是否真的移除了。
    pub fn remove_library_folder(&mut self, path: &Path) -> bool {
        let key = path_key(path);
        let before = self.library_folders.len();
        self.library_folders.retain(|item| path_key(item) != key);
        self.library_folders.len() != before
    }

    /// 这个文件是否已收藏。
    pub fn is_favorite(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.favorites.iter().any(|item| path_key(item) == key)
    }

    /// 切换收藏状态，返回**切换后**是否处于收藏。
    pub fn toggle_favorite(&mut self, path: &Path) -> bool {
        if self.is_favorite(path) {
            self.remove_favorite(path);
            false
        } else {
            self.favorites.push(path.to_path_buf());
            true
        }
    }

    /// 从收藏里移除（收藏项对应的文件被删除时也要能清掉）。
    pub fn remove_favorite(&mut self, path: &Path) -> bool {
        let key = path_key(path);
        let before = self.favorites.len();
        self.favorites.retain(|item| path_key(item) != key);
        self.favorites.len() != before
    }

    /// 读取配置。文件不存在时返回默认配置（首次运行的正常情况）。
    ///
    /// 注意：解析失败**不会**返回默认值，而是返回错误。因为解析失败意味着文件被
    /// 损坏或结构不兼容，静默回退默认值会让用户"莫名其妙丢了设置"且无从排查。
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            log::info!("配置文件不存在，使用默认配置：{}", path.display());
            return Ok(Self::default());
        }

        let text = fs::read_to_string(path)
            .with_context(|| format!("读取配置文件失败：{}", path.display()))?;

        let mut config: Self = serde_json::from_str(&text)
            .with_context(|| format!("解析配置文件失败（JSON 结构不匹配）：{}", path.display()))?;

        // 音量做一次范围钳制，防止手改配置写出 200 这种值。
        config.volume = config.volume.min(100);
        // 轮播间隔同理：0 秒会让桌面一直在闪。
        config.slideshow = config.slideshow.normalized();
        log::info!("已加载配置：{}", path.display());
        Ok(config)
    }

    /// 原子写入配置。
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .with_context(|| format!("创建配置目录失败：{}", dir.display()))?;
        }

        let text = serde_json::to_string_pretty(self).context("序列化配置失败")?;

        // 先写临时文件，再整体替换。同目录下 rename 在 Windows 上是原子的
        // （标准库内部走 MoveFileEx + MOVEFILE_REPLACE_EXISTING）。
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, text).with_context(|| format!("写入临时配置失败：{}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("替换配置文件失败：{}", path.display()))?;

        log::debug!("配置已保存：{}", path.display());
        Ok(())
    }
}

/// 路径比较用的键。
///
/// Windows 路径大小写不敏感，`D:\Pics\a.png` 和 `d:\pics\A.PNG` 是同一个文件。
/// 收藏、文件夹列表都要用同一把尺子比较，否则同一个目录能被加进去两次。
fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// 配置目录：`%APPDATA%\test-wallpaper`。
///
/// 不引入 `directories` 之类的 crate，因为 Windows 上只需要读一个环境变量。
pub fn config_dir() -> Result<PathBuf> {
    let appdata =
        std::env::var_os("APPDATA").context("环境变量 APPDATA 不存在，无法确定配置目录")?;
    Ok(PathBuf::from(appdata).join("test-wallpaper"))
}

/// 配置文件完整路径。
pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个本次测试专用的临时目录，避免多个测试互相踩。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("test-wallpaper-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn 默认配置符合预期() {
        let config = Config::default();
        assert_eq!(config.schema, 1);
        assert!(config.image_path.is_none());
        assert_eq!(config.image_fit, WallpaperFit::Fill);
        assert!(config.video_path.is_none());
        assert!(config.muted, "视频壁纸默认应静音");
        assert!(config.loop_playback);
        assert!(config.scan_recursive, "默认要递归扫子目录");
        assert!(config.library_folders.is_empty(), "默认文件夹由服务层补");
        assert!(config.favorites.is_empty());
        assert!(!config.slideshow.enabled, "轮播默认关闭");
    }

    #[test]
    fn 旧版配置缺少新增字段也能读() {
        // 上线静态壁纸之前写下的配置文件里没有 image_path / image_fit，
        // 加了新字段之后必须还能读，否则老用户一升级就"配置损坏"。
        let dir = temp_dir("legacy");
        let path = dir.join("config.json");
        fs::write(&path, br#"{ "schema": 1, "volume": 30 }"#).expect("写入旧配置");

        let loaded = Config::load(&path).expect("旧配置必须能读");
        assert_eq!(loaded.volume, 30);
        assert!(loaded.image_path.is_none());
        assert_eq!(loaded.image_fit, WallpaperFit::Fill);
    }

    #[test]
    fn 旧配置里的平铺不会让整份配置读挂() {
        // 「平铺」已从界面删掉（mpv 做不出 tile）。老配置里还留着 `"tile"`：
        // 如果这里直接解析失败，用户会连带丢掉壁纸库、收藏和轮播清单。
        let dir = temp_dir("legacy-tile");
        let path = dir.join("config.json");
        fs::write(
            &path,
            br#"{ "schema": 1, "image_fit": "tile", "volume": 30 }"#,
        )
        .expect("写入旧配置");

        let loaded = Config::load(&path).expect("平铺的旧配置必须还能读");
        assert_eq!(loaded.image_fit, WallpaperFit::Fill, "退回填充");
        assert_eq!(loaded.volume, 30, "其余字段不能受损");
    }

    #[test]
    fn 静态壁纸字段能原样往返() {
        let dir = temp_dir("image");
        let path = dir.join("config.json");

        let config = Config {
            image_path: Some(PathBuf::from(r"D:\pics\sunset.jpg")),
            image_fit: WallpaperFit::Center,
            ..Config::default()
        };
        config.save(&path).expect("保存应成功");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.image_path, config.image_path);
        assert_eq!(loaded.image_fit, WallpaperFit::Center);

        // 序列化出来应是可读的 snake_case，方便手改配置。
        let text = fs::read_to_string(&path).expect("读取文件");
        assert!(text.contains("\"center\""), "契合度应序列化为 center");
    }

    #[test]
    fn 保存后能原样读回() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("config.json");

        let config = Config {
            video_path: Some(PathBuf::from(r"D:\videos\a.mp4")),
            volume: 40,
            muted: false,
            ..Config::default()
        };
        config.save(&path).expect("保存应成功");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded, config);
    }

    #[test]
    fn 文件不存在时返回默认配置() {
        let dir = temp_dir("missing");
        let loaded = Config::load(&dir.join("nope.json")).expect("缺文件不应报错");
        assert_eq!(loaded, Config::default());
    }

    #[test]
    fn 损坏的配置应报错而不是静默回退() {
        let dir = temp_dir("broken");
        let path = dir.join("config.json");
        fs::write(&path, b"{ this is not json").expect("写入坏文件");

        let err = Config::load(&path).expect_err("坏配置必须报错");
        assert!(err.to_string().contains("解析配置文件失败"));
    }

    #[test]
    fn 音量会被钳制到一百以内() {
        let dir = temp_dir("clamp");
        let path = dir.join("config.json");
        fs::write(&path, br#"{ "volume": 200 }"#).expect("写入配置");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.volume, 100);
    }

    #[test]
    fn 文件夹增删不重复且不区分大小写() {
        let mut config = Config::default();
        assert!(config.add_library_folder(PathBuf::from(r"D:\壁纸")));
        assert!(
            !config.add_library_folder(PathBuf::from(r"d:\壁纸")),
            "同一个目录换个大小写不能加两次"
        );
        assert_eq!(config.library_folders.len(), 1);

        assert!(config.remove_library_folder(Path::new(r"D:\壁纸")));
        assert!(config.library_folders.is_empty());
        assert!(
            !config.remove_library_folder(Path::new(r"D:\壁纸")),
            "删没了要返回 false"
        );
    }

    #[test]
    fn 收藏可以来回切换() {
        let mut config = Config::default();
        let file = PathBuf::from(r"D:\壁纸\a.mp4");

        assert!(!config.is_favorite(&file));
        assert!(config.toggle_favorite(&file), "第一次切换后是收藏");
        assert!(config.is_favorite(&file));
        assert_eq!(config.favorites.len(), 1);

        assert!(!config.toggle_favorite(&file), "再切换一次取消收藏");
        assert!(!config.is_favorite(&file));
        assert!(config.favorites.is_empty());
    }

    #[test]
    fn 收藏与文件夹能往返持久化() {
        let dir = temp_dir("library-roundtrip");
        let path = dir.join("config.json");

        let mut config = Config::default();
        config.add_library_folder(PathBuf::from(r"D:\壁纸"));
        config.toggle_favorite(Path::new(r"D:\壁纸\a.jpg"));
        config.save(&path).expect("保存应成功");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.library_folders, config.library_folders);
        assert_eq!(loaded.favorites, config.favorites);
    }

    #[test]
    fn 轮播设置能原样往返() {
        let dir = temp_dir("slideshow-roundtrip");
        let path = dir.join("config.json");

        let config = Config {
            slideshow: crate::wallpaper::slideshow::Slideshow {
                enabled: true,
                interval_secs: 30,
                shuffle: true,
                transition: crate::wallpaper::slideshow::Transition::Fade,
                transition_ms: 400,
                items: Vec::new(),
            },
            ..Config::default()
        };
        config.save(&path).expect("保存应成功");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.slideshow, config.slideshow);

        // 落盘的是可读 JSON，方便用户手改（间隔/开关都是直白的键值）。
        let text = fs::read_to_string(&path).expect("读取文件");
        assert!(text.contains("\"interval_secs\": 30"), "间隔要落盘");
    }

    #[test]
    fn 手改出的零间隔会被钳制() {
        // 0 秒轮播 = 桌面一直在闪，必须在读取时就纠正。
        let dir = temp_dir("slideshow-clamp");
        let path = dir.join("config.json");
        fs::write(
            &path,
            br#"{ "slideshow": { "enabled": true, "interval_secs": 0 } }"#,
        )
        .expect("写入配置");

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(
            loaded.slideshow.interval_secs,
            crate::wallpaper::slideshow::MIN_INTERVAL_SECS
        );
    }

    #[test]
    fn 旧版按目录轮播的配置不会读挂() {
        // 旧配置里可能留着 scope: "folder"/"all"/"favorites"。这些键现在没有了，
        // serde 会直接忽略；关键是**不能**因为它让整份配置解析失败——
        // 那样用户连音量、文件夹、收藏一起丢。
        let dir = temp_dir("slideshow-legacy");
        let path = dir.join("config.json");
        fs::write(
            &path,
            br#"{ "volume": 42, "slideshow": { "enabled": true, "scope": "folder" } }"#,
        )
        .expect("写入旧配置");

        let loaded = Config::load(&path).expect("旧配置必须能读");
        assert_eq!(loaded.volume, 42, "其它字段不能被连累");
        assert!(loaded.slideshow.enabled, "其余轮播字段照常读出来");
    }
}
