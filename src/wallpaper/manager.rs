//! 壁纸管理器。
//!
//! 职责：把「配置」和「平台能力」编排成 UI 能直接用的语义化操作：
//! `pick_image` / `apply_image` / `set_fit` / `restore_on_startup`。
//!
//! UI 层因此不需要知道 `SystemParametersInfo` 存在，也不需要知道配置存哪，
//! 后续把播放器接进来时，界面代码同样一行不用改。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::model::{is_supported_image, ApplyReport, WallpaperFit};
use crate::platform::windows::{desktop_wallpaper, dialog};
use crate::storage::Config;

/// 壁纸管理器。
pub struct WallpaperManager {
    config: Config,
    /// 配置文件路径。`None` 表示拿不到配置目录（例如 APPDATA 缺失），
    /// 这时所有写盘操作都跳过，但不能因此让功能不可用。
    config_path: Option<PathBuf>,
}

impl WallpaperManager {
    /// 用已加载的配置构造。
    pub fn new(config: Config, config_path: Option<PathBuf>) -> Self {
        Self {
            config,
            config_path,
        }
    }

    /// 当前配置（只读）。
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 当前已生效的壁纸图片路径。
    pub fn image(&self) -> Option<&Path> {
        self.config.image_path.as_deref()
    }

    /// 弹出系统对话框选图片。
    ///
    /// 选中后立刻做格式校验：格式不支持就直接报错，
    /// 而不是等到"应用"之后由系统静默忽略。
    pub fn pick_image(&self) -> Result<Option<PathBuf>> {
        let Some(path) = dialog::pick_image_file()? else {
            return Ok(None);
        };

        if !path.is_file() {
            bail!("选中的不是文件：{}", path.display());
        }
        if !is_supported_image(&path) {
            bail!(
                "不支持的文件格式：{}（支持 png / jpg / bmp / gif / tif / webp）",
                path.display()
            );
        }
        Ok(Some(path))
    }

    /// 应用静态壁纸。
    ///
    /// 只有真正设置成功才写配置——否则会留下"配置里记着某张图，
    /// 但系统从来没显示过它"的错位状态。
    pub fn apply_image(&mut self, path: &Path, fit: WallpaperFit) -> Result<ApplyReport> {
        let report = desktop_wallpaper::set_image_wallpaper(path, fit)?;

        self.config.image_path = Some(report.path.clone());
        self.config.image_fit = fit;
        self.save_config()?;
        Ok(report)
    }

    /// 修改契合度。界面改动后是否立即重新应用，由调用方决定。
    pub fn set_fit(&mut self, fit: WallpaperFit) -> Result<()> {
        if self.config.image_fit == fit {
            return Ok(());
        }
        self.config.image_fit = fit;
        self.save_config()
    }

    /// 启动时恢复上次的壁纸。
    ///
    /// 三种情况：
    /// - 没设置过 → `Ok(None)`，什么都不做；
    /// - 系统当前就是那张图 → `Ok(None)`，跳过重复设置；
    /// - 其它 → 重新设置。
    ///
    /// 文件已被删除时返回 `Err`，同时清掉失效记录，避免每次启动都报同一个错。
    pub fn restore_on_startup(&mut self) -> Result<Option<ApplyReport>> {
        let Some(path) = self.config.image_path.clone() else {
            return Ok(None);
        };

        if !path.is_file() {
            self.config.image_path = None;
            // 这里的保存失败不重要，真正的错误是"壁纸文件没了"，优先报那个。
            if let Err(err) = self.save_config() {
                log::warn!("清除失效壁纸记录失败：{err:#}");
            }
            bail!("上次设置的壁纸已不存在，已清除记录：{}", path.display());
        }

        if let Some(current) = desktop_wallpaper::current_wallpaper() {
            if desktop_wallpaper::same_path(&current, &path) {
                log::info!("系统壁纸已是上次设置的图片，跳过重复设置");
                return Ok(None);
            }
        }

        self.apply_image(&path, self.config.image_fit).map(Some)
    }

    /// 落盘配置。
    fn save_config(&self) -> Result<()> {
        match &self.config_path {
            Some(path) => self
                .config
                .save(path)
                .context("保存配置失败（壁纸已生效，但下次启动可能无法恢复）"),
            None => {
                log::warn!("未定位到配置目录，本次设置不会被记住");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 独占的临时目录，避免多个测试互相踩。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("test-wallpaper-mgr-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn 不存在的图片在调用系统接口前就被拒绝() {
        let dir = temp_dir("missing");
        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));

        let err = manager
            .apply_image(Path::new(r"D:\绝对不存在的目录\a.png"), WallpaperFit::Fill)
            .expect_err("文件不存在必须报错");

        assert!(
            err.to_string().contains("不存在"),
            "错误信息应说明文件不存在"
        );
        // 关键：失败不能污染配置。
        assert_eq!(manager.config().image_path, None);
        assert!(!dir.join("config.json").exists(), "失败时不该写配置文件");
    }

    #[test]
    fn 契合度改动会被持久化() {
        let dir = temp_dir("fit");
        let path = dir.join("config.json");
        let mut manager = WallpaperManager::new(Config::default(), Some(path.clone()));

        manager.set_fit(WallpaperFit::Fit).expect("保存应成功");
        assert_eq!(manager.config().image_fit, WallpaperFit::Fit);

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.image_fit, WallpaperFit::Fit);

        // 设成相同值不应重复写盘（这里只验证幂等，不验证 IO 次数）。
        manager.set_fit(WallpaperFit::Fit).expect("重复设置应成功");
    }

    #[test]
    fn 启动时壁纸文件丢失会清掉失效记录() {
        let dir = temp_dir("stale");
        let config_path = dir.join("config.json");

        let config = Config {
            image_path: Some(dir.join("deleted.png")),
            ..Config::default()
        };
        config.save(&config_path).expect("写入初始配置");

        let mut manager = WallpaperManager::new(
            Config::load(&config_path).expect("读取初始配置"),
            Some(config_path.clone()),
        );
        let err = manager.restore_on_startup().expect_err("文件不存在应报错");
        assert!(err.to_string().contains("已不存在"));

        // 内存与磁盘上的记录都应被清掉。
        assert_eq!(manager.config().image_path, None);
        let reloaded = Config::load(&config_path).expect("读取应成功");
        assert_eq!(reloaded.image_path, None);
    }

    #[test]
    fn 没有配置路径时保存不报错() {
        let mut manager = WallpaperManager::new(Config::default(), None);
        manager
            .set_fit(WallpaperFit::Center)
            .expect("无配置路径时应静默跳过");
        assert_eq!(manager.config().image_fit, WallpaperFit::Center);
    }
}
