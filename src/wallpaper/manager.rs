//! 壁纸管理器。
//!
//! 职责：把「配置」「平台能力」「宿主线程」编排成 UI 能直接用的语义化操作：
//! `pick_wallpaper` / `apply_wallpaper` / `set_paused` / `set_volume` …
//!
//! UI 层因此不需要知道壁纸挂在哪层窗口下，也不需要知道播放器跑在哪个线程——
//! 界面只表达"我要暂停"。
//!
//! **只有一种壁纸在生效**：`apply_wallpaper` 把任何文件都交给同一个宿主窗口，
//! 并清掉另一类记录（见 [`WallpaperManager::keep_only`]）。不能两套记录并存，
//! 否则界面各自读到一条，看起来就是"两个同时生效"。
//!
//! # 为什么图片也交给 mpv
//!
//! 以前静态图走 `SPI_SETDESKWALLPAPER`，那条调用**同步等到 Explorer 转码 + 重绘
//! 完成**，一张图要两秒左右，用户为此先看到一个 loading。改成宿主窗口后：
//!
//! - 换图只是一条 IPC（几十毫秒），loading 根本没机会出现；
//! - 图片 / gif / 视频之间互切零成本，不用先"停视频再铺图"；
//! - 契合度、过渡效果对三者一视同仁。
//!
//! 代价是没有系统兜底：程序退出或 Explorer 重启后桌面会回到原来的壁纸，
//! 和视频壁纸的行为一致。这是刻意的取舍，不是漏洞。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::command::{Fade, PlayerCommand};
use super::host::WallpaperHost;
use super::model::{classify, is_supported_video, PlaybackState, WallpaperFit, WallpaperKind};
use super::slideshow::Slideshow;
use crate::platform::windows::dialog;
use crate::platform::windows::mount::MountOptions;
use crate::platform::windows::window::{
    Backdrop, VideoConfig, WindowConfig, WindowContent, WindowMode,
};
use crate::storage::Config;

/// 壁纸管理器。
pub struct WallpaperManager {
    config: Config,
    /// 配置文件路径。`None` 表示拿不到配置目录（例如 APPDATA 缺失），
    /// 这时所有写盘操作都跳过，但不能因此让功能不可用。
    config_path: Option<PathBuf>,
    /// 视频壁纸的宿主。`None` 表示当前没有动态壁纸在跑。
    ///
    /// 这个字段的生命周期就是"视频壁纸正在生效"的生命周期：`drop` 会
    /// 请求关闭窗口并等线程退出（含解挂与桌面重绘）。
    host: Option<WallpaperHost>,
    /// 播放状态，给界面显示用。
    playback: PlaybackState,
}

impl WallpaperManager {
    /// 用已加载的配置构造。
    pub fn new(config: Config, config_path: Option<PathBuf>) -> Self {
        Self {
            config,
            config_path,
            host: None,
            playback: PlaybackState::Idle,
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

    /// 当前已生效的视频路径。
    pub fn video(&self) -> Option<&Path> {
        self.config.video_path.as_deref()
    }

    /// 当前的播放状态。
    pub fn playback(&self) -> PlaybackState {
        self.playback
    }

    /// 是否有宿主窗口在跑（图片和视频都靠它显示）。
    pub fn has_host(&self) -> bool {
        self.host.is_some()
    }

    /// 宿主是否还活着。
    ///
    /// 界面用轮询它来发现"壁纸自己消失了"：Explorer 重启会把挂在它子树里的
    /// 窗口一起销毁，宿主线程随之退出，而用户只会看到桌面变回原样。
    pub fn host_alive(&self) -> bool {
        self.host.as_ref().is_some_and(WallpaperHost::is_running)
    }

    /// 当前正在生效的壁纸类型。
    ///
    /// 界面的状态卡、壁纸卡都靠它决定"该显示图片还是视频"，
    /// 不允许两边各判一次——那正是"图片和视频同时显示已生效"的来源。
    pub fn active_kind(&self) -> Option<WallpaperKind> {
        // 没有宿主窗口 = 屏幕上什么都没有，这时配置里记着什么都不该说"已生效"。
        // （Explorer 重启会把宿主窗口带走，靠这条也能如实反映出来。）
        self.host.as_ref()?;
        if self.config.video_path.is_some() {
            Some(WallpaperKind::Video)
        } else if self.config.image_path.is_some() {
            Some(WallpaperKind::Image)
        } else {
            None
        }
    }

    /// 弹出系统对话框选壁纸文件。
    ///
    /// **图片和视频共用一个入口**：类型判断是程序的事，用户不该先想
    /// "我这次是设图片还是设视频"。选中后只校验"是不是支持的文件"，
    /// 具体走哪条路径由 [`Self::apply_wallpaper`] 按扩展名分流。
    pub fn pick_wallpaper(&self) -> Result<Option<PathBuf>> {
        let Some(path) = dialog::pick_wallpaper_file()? else {
            return Ok(None);
        };

        if !path.is_file() {
            bail!("选中的不是文件：{}", path.display());
        }
        if classify(&path).is_none() {
            bail!(
                "不支持的壁纸格式：{}\n图片：png / jpg / jpeg / bmp / tif / tiff / webp\n\
                 视频与动图：mp4 / webm / mkv / mov / m4v / gif",
                path.display()
            );
        }
        Ok(Some(path))
    }

    // ---- 本地壁纸库 ---------------------------------------------------- //
    //
    // 界面左侧的三个 tab 都靠这几条读配置的小方法。它们只动配置，不碰桌面，
    // 所以「加文件夹」「收藏」这类操作立刻生效，不需要等壁纸重新应用。

    /// 要扫描的文件夹（拷贝一份给后台扫描线程，避免持锁）。
    pub fn library_folders(&self) -> Vec<PathBuf> {
        self.config.library_folders.clone()
    }

    /// 是否递归扫描子目录。
    pub fn scan_recursive(&self) -> bool {
        self.config.scan_recursive
    }

    /// 加一个扫描目录，返回是否真的新增了。
    pub fn add_library_folder(&mut self, path: PathBuf) -> Result<bool> {
        if !self.config.add_library_folder(path) {
            return Ok(false);
        }
        self.save_config()?;
        Ok(true)
    }

    /// 移除一个扫描目录，返回是否真的移除了。
    pub fn remove_library_folder(&mut self, path: &Path) -> Result<bool> {
        if !self.config.remove_library_folder(path) {
            return Ok(false);
        }
        self.save_config()?;
        Ok(true)
    }

    /// 切换递归扫描。**只存配置**：重新扫描由界面在下一帧触发，
    /// 这里不去同步扫盘，否则点一下开关界面会顿一下。
    pub fn set_scan_recursive(&mut self, recursive: bool) -> Result<()> {
        if self.config.scan_recursive == recursive {
            return Ok(());
        }
        self.config.scan_recursive = recursive;
        self.save_config()
    }

    /// 当前轮播设置。
    pub fn slideshow(&self) -> Slideshow {
        self.config.slideshow.clone()
    }

    /// 保存轮播设置。**只存配置**：真正去换壁纸的是轮播线程，
    /// 它每个巡检周期读快照，改完立刻生效，不需要在这里同步切一张。
    pub fn set_slideshow(&mut self, settings: Slideshow) -> Result<()> {
        let settings = settings.normalized();
        if self.config.slideshow == settings {
            return Ok(());
        }
        self.config.slideshow = settings;
        self.save_config()
    }

    /// 收藏列表（拷贝）。
    pub fn favorites(&self) -> Vec<PathBuf> {
        self.config.favorites.clone()
    }

    /// 这个文件是否已收藏。
    pub fn is_favorite(&self, path: &Path) -> bool {
        self.config.is_favorite(path)
    }

    /// 切换收藏，返回切换后是否处于收藏。
    pub fn toggle_favorite(&mut self, path: &Path) -> Result<bool> {
        let now = self.config.toggle_favorite(path);
        self.save_config()?;
        Ok(now)
    }

    /// 应用一个壁纸文件，**自动按扩展名分类**。
    ///
    /// 这是界面上唯一的"应用"入口。两条路最终都交给同一个宿主窗口，
    /// 区别只在记录里算图片还是算视频（界面按它显示"图片壁纸 / 视频壁纸"）。
    ///
    /// 返回值是这次按哪一类处理的，界面据此写提示文案。
    /// `fade` 是这次要演的过渡：轮播自动换图会传 `Some`，用户手动设壁纸
    /// 传 `None`——主动操作还等半秒才看到结果，只是迟钝。
    pub fn apply_wallpaper(&mut self, path: &Path, fade: Option<Fade>) -> Result<WallpaperKind> {
        let kind = classify(path).ok_or_else(|| {
            anyhow::anyhow!(
                "不支持的壁纸格式：{}\n图片：png / jpg / jpeg / bmp / tif / tiff / webp\n\
                 视频与动图：mp4 / webm / mkv / mov / m4v / gif",
                path.display()
            )
        })?;

        match kind {
            WallpaperKind::Image => {
                let fit = self.config.image_fit;
                self.show(path, fit, WallpaperKind::Image, fade)?;
            }
            WallpaperKind::Video => {
                self.show(path, self.config.image_fit, WallpaperKind::Video, fade)?
            }
        }
        Ok(kind)
    }

    /// 清理已经退出运行的宿主，返回是否真的清了一个。
    ///
    /// 窗口被外部销毁时（最常见的是 Explorer 重启，父窗口 `WorkerW` 没了，
    /// 子窗口跟着一起没），宿主线程会自己结束。这时必须把 `host` 丢掉，
    /// 否则界面会一直显示"播放中"，而桌面上什么都没有。
    ///
    /// 这里**不发关闭请求**：线程已经结束了，再投递消息是投给一个不存在的
    /// 窗口。`WallpaperHost` 的 `Drop` 会自己发现线程已结束并直接返回。
    pub fn reap_dead_host(&mut self) -> bool {
        let dead = self.host.as_ref().is_some_and(|host| !host.is_running());
        if dead {
            log::warn!("视频壁纸的宿主窗口已消失（可能是 Explorer 重启）");
            self.host = None;
            self.playback = PlaybackState::Idle;
        }
        dead
    }

    /// 应用一张静态图片。
    ///
    /// 和视频走**同一套渲染**：复用/创建宿主窗口，让 mpv 显示这一帧并停在那里
    /// （`--image-display-duration=inf`）。
    ///
    /// 以前这里调 `SPI_SETDESKWALLPAPER`，会同步等到 Explorer 转码 + 重绘完成，
    /// 一张图约两秒——用户为此先看到一个 loading。现在这个动作降到几十毫秒，
    /// loading 根本来不及被画出来。
    ///
    /// 只有真正成功才写配置，否则会留下"配置里记着某张图、桌面却没显示"的错位。
    pub fn apply_image(&mut self, path: &Path, fit: WallpaperFit) -> Result<()> {
        if !path.is_file() {
            bail!("壁纸文件不存在：{}", path.display());
        }
        // 拖拽、配置恢复、对话框都可能把任意文件递进来，
        // 这里再确认一次"它确实是被归类成图片的"，避免把 mp4 记到 image_path 上。
        if classify(path) != Some(WallpaperKind::Image) {
            bail!(
                "这不是图片：{}（视频和动图请按视频壁纸应用）",
                path.display()
            );
        }
        // 手动设图 / 恢复配置：不做过渡，立刻生效。
        self.show(path, fit, WallpaperKind::Image, None)
    }

    /// 修改契合度，**立刻**下发给正在显示的壁纸。
    ///
    /// 只是 mpv 的三个运行时属性，不用重新加载、不用重建窗口，
    /// 所以这里可以直接同步做完，界面不用等后台线程。
    pub fn set_fit(&mut self, fit: WallpaperFit) -> Result<()> {
        if self.config.image_fit == fit {
            return Ok(());
        }
        let previous = self.config.image_fit;
        self.config.image_fit = fit;

        if let Some(host) = self.host.as_mut() {
            if let Err(err) = host.send_command(PlayerCommand::SetFit(fit)) {
                // 命令没送到就不能显示成已生效：回滚内存里的值再报错。
                self.config.image_fit = previous;
                return Err(err).context("应用契合度失败");
            }
        }
        self.save_config()
    }

    /// 用视频 / 动图做壁纸。
    ///
    /// 校验完直接交给 [`Self::show`]——图片走的也是那一条，差别只在记到哪一栏。
    ///
    /// 失败时**不改配置**：否则下次启动会去恢复一个从没成功过的视频。
    pub fn apply_video(&mut self, path: &Path) -> Result<()> {
        if !path.is_file() {
            bail!("视频文件不存在：{}", path.display());
        }
        if !is_supported_video(path) {
            bail!(
                "不支持的视频格式：{}（支持 mp4 / webm / mkv / mov / m4v / gif）",
                path.display()
            );
        }
        self.show(path, self.config.image_fit, WallpaperKind::Video, None)
    }

    /// 让宿主窗口显示 `path`，并把它记成当前壁纸。
    ///
    /// 三种情况：
    /// - 已在显示同一个文件、铺法也没变 → 什么都不做（避免从头重放一遍）；
    /// - 宿主在跑但要换内容 / 换铺法 → 发命令，复用窗口和 mpv 进程；
    /// - 宿主没在跑 → 建宿主窗口、挂到桌面层、起 mpv。
    ///
    /// 图片和视频共用这一条，所以两者互切是"发一条 IPC"，不再有
    /// "先停掉视频、等它优雅退出、再铺图片"那一段。
    fn show(
        &mut self,
        path: &Path,
        fit: WallpaperFit,
        kind: WallpaperKind,
        fade: Option<Fade>,
    ) -> Result<()> {
        let current = match kind {
            WallpaperKind::Image => self.config.image_path.as_deref(),
            WallpaperKind::Video => self.config.video_path.as_deref(),
        };
        let same_content = current.is_some_and(|active| {
            crate::platform::windows::desktop_wallpaper::same_path(active, path)
        });

        if let Some(host) = self.host.as_mut() {
            if same_content && self.config.image_fit == fit {
                log::info!("该壁纸已经在显示，忽略重复应用");
            } else {
                if host.fit() != fit {
                    host.send_command(PlayerCommand::SetFit(fit))
                        .context("切换铺法失败")?;
                }
                if !same_content {
                    // 换片不重建窗口：图片是换纹理（还能顺带溶解），视频是
                    // mpv 的 `loadfile replace`，两者都不用重新挂载。
                    host.send_command(PlayerCommand::Load {
                        path: path.to_path_buf(),
                        fade,
                    })
                    .context("切换壁纸失败")?;
                    log::info!("已请求切换到 {}", path.display());
                }
            }
        } else {
            self.start_host(path, fit, kind)?;
        }

        match kind {
            WallpaperKind::Image => self.config.image_path = Some(path.to_path_buf()),
            WallpaperKind::Video => self.config.video_path = Some(path.to_path_buf()),
        }
        self.config.image_fit = fit;
        // 记录互斥：只留"当前生效的那一种"，否则界面各自读到一条，
        // 看起来就是"两个同时生效"，重启恢复也会翻来覆去。
        self.keep_only(kind);
        self.save_config()?;
        self.playback = PlaybackState::Playing;
        Ok(())
    }

    /// 记录互斥：只保留 `keep` 这一类壁纸的路径，另一类清空。
    ///
    /// 单独抽出来的原因有两个：一是"同时只有一个壁纸"这条不变量必须只有
    /// 一处实现（现在有两处调用），二是它可以脱离桌面副作用单测。
    fn keep_only(&mut self, keep: WallpaperKind) {
        match keep {
            WallpaperKind::Image => self.config.video_path = None,
            WallpaperKind::Video => self.config.image_path = None,
        }
    }

    /// 停掉壁纸（图片和视频都算），桌面回到系统原来的壁纸。
    ///
    /// 图片也挂在宿主窗口上了，所以这个动作对两者是同一件事：
    /// 关窗口 + 解挂 + 让 Explorer 重铺原来的系统壁纸。
    pub fn stop_wallpaper(&mut self) -> Result<()> {
        if let Some(host) = self.host.take() {
            // close 会请求关闭 → 宿主线程停播放器、解挂、销毁窗口、重放壁纸。
            host.close().context("关闭壁纸窗口失败")?;
            log::info!("壁纸已停止");
        }
        self.playback = PlaybackState::Idle;
        Ok(())
    }

    /// 暂停 / 恢复视频壁纸。
    ///
    /// 没有视频在跑时静默返回 `Ok`：界面上的按钮可能还在，用户点了不该报错。
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        let Some(host) = self.host.as_mut() else {
            return Ok(());
        };
        host.send_command(PlayerCommand::SetPaused(paused))?;
        self.playback = if paused {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        };
        Ok(())
    }

    /// 当前是否暂停。
    pub fn is_paused(&self) -> bool {
        self.playback == PlaybackState::Paused
    }

    /// 设置音量（0–100）。没有视频在跑时只改配置，下次应用时生效。
    pub fn set_volume(&mut self, volume: u8) -> Result<()> {
        let volume = volume.min(100);
        if let Some(host) = self.host.as_mut() {
            host.send_command(PlayerCommand::SetVolume(volume))?;
        }
        self.config.volume = volume;
        self.save_config()
    }

    /// 设置静音。没有视频在跑时只改配置。
    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        if let Some(host) = self.host.as_mut() {
            host.send_command(PlayerCommand::SetMuted(muted))?;
        }
        self.config.muted = muted;
        self.save_config()
    }

    /// 启动时恢复上次的壁纸。
    ///
    /// 顺序：先试视频（上次用的可能就是视频），再试静态图。
    /// 文件已被删除时清掉对应记录并返回错误，避免每次启动都报同一个错。
    ///
    /// 返回 `Some(种类)` 表示真的恢复了一份壁纸（界面据此提示"恢复了什么"），
    /// `None` 表示什么都没恢复（首次运行，或上次的记录已被清掉）。
    pub fn restore_on_startup(&mut self) -> Result<Option<WallpaperKind>> {
        // 老配置可能把 GIF 记在 `image_path` 里（那时还没有"动图走 mpv"的判定）。
        // 这种记录如果继续按静态图恢复，每次启动都只看到第一帧，
        // 用户会觉得"重启后又不动了"。所以先把它搬到视频记录上。
        self.migrate_dynamic_image_record();

        // 更早的配置还可能图片和视频各记一条（那时界面上是两个独立按钮，
        // 各自都能设成功）。视频窗口盖在桌面上，所以按"视频优先"只留一条，
        // 否则界面永远处在"两套记录"的状态里，重启恢复也会翻来覆去。
        self.normalize_dual_record();

        // ── 视频 ──
        if let Some(path) = self.config.video_path.clone() {
            if !path.is_file() {
                self.config.video_path = None;
                if let Err(err) = self.save_config() {
                    log::warn!("清除失效视频记录失败：{err:#}");
                }
                // 不直接 bail：静态壁纸可能还能恢复，让下面的逻辑继续跑。
                log::warn!("上次的视频壁纸已不存在，已清除记录：{}", path.display());
            } else if is_supported_video(&path) {
                self.apply_video(&path)
                    .with_context(|| format!("恢复上次的视频壁纸失败：{}", path.display()))?;
                return Ok(Some(WallpaperKind::Video));
            }
        }

        // ── 静态图 ──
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

        // 不再有"系统壁纸已经是这张就跳过"的捷径：图片现在显示在宿主窗口里，
        // 系统壁纸是什么与它无关，该起的窗口还是得起。
        self.apply_image(&path, self.config.image_fit)?;
        Ok(Some(WallpaperKind::Image))
    }

    /// 老配置里可能同时有图片和视频记录，按"视频优先"只留一条。
    ///
    /// 这不是洁癖：只要两条都在，界面就会各自读到一条，看起来"两个都生效"，
    /// 重启恢复也会在两者之间翻来覆去。视频窗口盖在桌面上，所以留视频是对的。
    ///
    /// 返回是否真的做了清理（供测试与日志判断）。
    fn normalize_dual_record(&mut self) -> bool {
        if self.config.image_path.is_none() || self.config.video_path.is_none() {
            return false;
        }

        log::info!("配置里同时有静态图与视频记录，按视频优先只保留一个");
        self.keep_only(WallpaperKind::Video);
        if let Err(err) = self.save_config() {
            log::warn!("归一化壁纸记录后保存失败：{err:#}");
        }
        true
    }

    /// 把误记在 `image_path` 里的动图搬到 `video_path`。
    ///
    /// 为什么需要：早期版本只区分"图片 / 视频"两个扩展名列表，gif 两边都合法，
    /// 用户把 gif 当图片设进桌面后，`image_path` 里就留下了一条 gif 记录。
    /// 之后即使代码改对了，**旧记录**每次启动仍会把 gif 交给静态接口，
    /// 表现就是"明明修好了，开机还是不动"。
    ///
    /// 只有原本**没有**视频记录时才搬，避免覆盖用户真正的视频壁纸。
    /// 返回是否发生了迁移（供测试与日志判断）。
    fn migrate_dynamic_image_record(&mut self) -> bool {
        let Some(image) = self.config.image_path.clone() else {
            return false;
        };
        if !is_supported_video(&image) {
            return false;
        }

        self.config.image_path = None;
        if self.config.video_path.is_none() {
            self.config.video_path = Some(image.clone());
        }
        log::info!(
            "配置里的动图记录已从静态壁纸迁移到动态播放：{}",
            image.display()
        );

        // 保存失败不算致命：本次运行已经按视频处理，只是下次启动会再迁一次。
        if let Err(err) = self.save_config() {
            log::warn!("迁移动图记录后保存配置失败：{err:#}");
        }
        true
    }

    /// 建宿主窗口并起播放器。
    fn start_host(&mut self, path: &Path, fit: WallpaperFit, kind: WallpaperKind) -> Result<()> {
        let window_config = WindowConfig {
            mode: WindowMode::Fullscreen,
            // 壁纸要一直显示，不能像验证窗口那样到点自己关掉。
            auto_close: None,
            // 默认挂载参数：非分层 + DXGI（步骤 2 实测唯一能显示的通道）。
            mount: Some(MountOptions::default()),
            content: Some(match kind {
                // 图片交给我们自己的 Direct2D 渲染器，视频/动图交给 mpv。
                WallpaperKind::Image => WindowContent::Image(path.to_path_buf()),
                WallpaperKind::Video => WindowContent::Video(VideoConfig {
                    path: path.to_path_buf(),
                    volume: self.config.volume,
                    muted: self.config.muted,
                }),
            }),
            // 正式壁纸绝不能因为一次鼠标点击就关掉。挂载成功后点击本来就落在
            // 图标层上，这条是给"挂载了但样式判定出意外"留的保险。
            close_on_click: false,
            // 壁纸必须待在桌面图标**下面**：抢 Z 序会挡住图标和正常窗口。
            topmost: false,
            // 挂载时 mpv 还没出帧，中间那段空档铺黑而不是棋盘格——壁纸窗口
            // 就在桌面上，铺格子会被用户看得一清二楚。
            backdrop: Backdrop::Black,
            // 壁纸**不能**延迟显示：挂载流程（`SetParent` 进 WorkerW 之后
            // `SetWindowPos(... SWP_SHOWWINDOW)`）本身就要把窗口显示出来，
            // 在这里设 true 也不起作用，只会让人误会。屏保是独立顶层窗口，
            // 那条路径才用得上。
            show_when_ready: false,
        };

        let host = WallpaperHost::start(window_config, fit)
            .with_context(|| format!("启动壁纸窗口失败：{}", path.display()))?;

        if let Some(report) = host.video_report() {
            log::info!(
                "壁纸已启动：{}（mpv pid {}）",
                report.file.display(),
                report.mpv_pid
            );
        }
        if let Some(report) = host.mount_report() {
            if !report.passed() {
                // 挂载自检没通过：窗口可能不在桌面层，画面看不见。
                // 这里不中止（有些检查项在特定系统上会有假阴性），但必须留痕。
                log::warn!("桌面挂载自检未全部通过，画面可能不可见：{report:?}");
            }
        }

        self.host = Some(host);
        Ok(())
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

impl Drop for WallpaperManager {
    fn drop(&mut self) {
        // 管理器被丢弃 = 界面关闭。必须把壁纸窗口收掉，否则会留下一个
        // 还挂在桌面上、但已经没人能控制的窗口（用户连关都关不掉）。
        //
        // 这里不复用 `stop_wallpaper()`：它会返回 Result，而 Drop 里没法报错，
        // 所以直接走 close 并只记日志。
        if let Some(host) = self.host.take() {
            if let Err(err) = host.close() {
                log::error!("关闭视频壁纸时出错：{err:#}");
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
    fn 不存在的图片在起宿主之前就被拒绝() {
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

    #[test]
    fn 视频不能被记成图片() {
        // 图片和视频现在都走宿主窗口，但**记录不能串栏**：串了以后界面会把它
        // 显示成"图片壁纸"，配置里也会留一条下次启动恢复不出来的记录。
        let dir = temp_dir("video-as-image");
        let file = dir.join("clip.mp4");
        fs::write(&file, b"not really a video").expect("写入临时文件");

        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));
        let err = manager
            .apply_image(&file, WallpaperFit::Fill)
            .expect_err("视频不能按图片应用");

        assert!(err.to_string().contains("不是图片"), "实际错误：{err}");
        assert_eq!(manager.config().image_path, None, "失败不能写配置");
    }

    #[test]
    fn 旧配置里的动图记录会迁到视频记录() {
        // 这是"修好了但开机还是不动"的根因：旧记录还挂在 image_path 上。
        let dir = temp_dir("gif-migrate");
        let path = dir.join("config.json");
        let gif = dir.join("old.gif");
        fs::write(&gif, b"GIF89a").expect("写入临时文件");

        let config = Config {
            image_path: Some(gif.clone()),
            ..Config::default()
        };
        config.save(&path).expect("写入初始配置");

        let mut manager =
            WallpaperManager::new(Config::load(&path).expect("读取"), Some(path.clone()));
        assert!(manager.migrate_dynamic_image_record(), "应当发生迁移");

        assert_eq!(manager.config().image_path, None);
        assert_eq!(manager.config().video_path.as_deref(), Some(gif.as_path()));

        // 迁移结果必须落盘，否则下次启动又要再迁一次。
        let reloaded = Config::load(&path).expect("读取应成功");
        assert_eq!(reloaded.image_path, None);
        assert_eq!(reloaded.video_path.as_deref(), Some(gif.as_path()));
    }

    #[test]
    fn 迁移不会覆盖已有的视频记录() {
        let dir = temp_dir("gif-keep-video");
        let gif = dir.join("old.gif");
        fs::write(&gif, b"GIF89a").expect("写入临时文件");
        let video = dir.join("keep.mp4");

        let config = Config {
            image_path: Some(gif),
            video_path: Some(video.clone()),
            ..Config::default()
        };
        let mut manager = WallpaperManager::new(config, Some(dir.join("config.json")));
        assert!(manager.migrate_dynamic_image_record());

        assert_eq!(
            manager.config().video_path.as_deref(),
            Some(video.as_path()),
            "用户真正的视频壁纸不能被旧记录顶掉"
        );
    }

    #[test]
    fn 静态图片不会被误迁移() {
        let dir = temp_dir("no-migrate");
        let config = Config {
            image_path: Some(dir.join("a.png")),
            ..Config::default()
        };
        let mut manager = WallpaperManager::new(config, Some(dir.join("config.json")));
        assert!(!manager.migrate_dynamic_image_record());
        assert!(manager.config().image_path.is_some());
    }

    #[test]
    fn 双记录配置在启动时归一为视频() {
        // 用户当前那份配置就是这种形态（image + video 各一条），
        // 不归一化的话界面上永远"两个都生效"。
        let dir = temp_dir("dual");
        let path = dir.join("config.json");
        let image = dir.join("a.png");
        let video = dir.join("b.mp4");

        let config = Config {
            image_path: Some(image.clone()),
            video_path: Some(video.clone()),
            ..Config::default()
        };
        config.save(&path).expect("写入初始配置");

        let mut manager =
            WallpaperManager::new(Config::load(&path).expect("读取"), Some(path.clone()));
        assert!(manager.normalize_dual_record(), "双记录应该被归一");

        assert!(
            manager.config().image_path.is_none(),
            "视频优先，图片记录应清掉"
        );
        assert_eq!(
            manager.config().video_path.as_deref(),
            Some(video.as_path())
        );

        // 归一结果要落盘，否则每次启动都要再修一遍。
        let reloaded = Config::load(&path).expect("读取应成功");
        assert!(reloaded.image_path.is_none());
        assert_eq!(reloaded.video_path.as_deref(), Some(video.as_path()));

        // 只有一条记录时不该被误动。
        assert!(!manager.normalize_dual_record(), "单记录不该再归一");
    }

    #[test]
    fn 两种壁纸记录互斥() {
        // "图片和视频同时生效"的根因就在配置里两条记录并存：
        // 界面上两个卡片各自读到一条，自然都显示"已生效"。
        let dir = temp_dir("exclusive");
        let image = dir.join("a.png");
        let video = dir.join("b.mp4");
        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));

        // 留图片 → 视频记录必须被清掉
        manager.config.image_path = Some(image.clone());
        manager.config.video_path = Some(video.clone());
        manager.keep_only(WallpaperKind::Image);
        assert_eq!(
            manager.config().image_path.as_deref(),
            Some(image.as_path())
        );
        assert!(manager.config().video_path.is_none(), "留图片就必须清视频");

        // 留视频 → 图片记录必须被清掉（两边对称，不能只做一半）
        manager.config.image_path = Some(image);
        manager.config.video_path = Some(video.clone());
        manager.keep_only(WallpaperKind::Video);
        assert_eq!(
            manager.config().video_path.as_deref(),
            Some(video.as_path())
        );
        assert!(manager.config().image_path.is_none(), "留视频就必须清图片");
    }

    #[test]
    fn 没有宿主时任何记录都不算生效() {
        // 重构后图片也挂在宿主窗口上，"配置里有记录"不再等于"屏幕上看得见"：
        // Explorer 重启把窗口带走、用户点了停止，界面都该显示"未设置"，
        // 而不是对着空桌面说"图片壁纸生效中"。
        let dir = temp_dir("active-kind");
        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));
        assert_eq!(manager.active_kind(), None, "什么都没设时不该有生效类型");

        manager.config.image_path = Some(dir.join("a.png"));
        assert_eq!(
            manager.active_kind(),
            None,
            "只有记录、没有宿主窗口 → 未生效"
        );

        manager.config.video_path = Some(dir.join("b.mp4"));
        assert_eq!(
            manager.active_kind(),
            None,
            "两条记录都没有宿主，仍算未生效"
        );
    }

    #[test]
    fn 统一入口对不支持的文件直接报错且不写配置() {
        let dir = temp_dir("apply-any");
        let file = dir.join("note.txt");
        fs::write(&file, b"not a wallpaper").expect("写入临时文件");

        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));
        let err = manager
            .apply_wallpaper(&file, None)
            .expect_err("txt 不是壁纸");

        assert!(err.to_string().contains("不支持"), "实际错误：{err}");
        assert_eq!(manager.config().image_path, None);
        assert_eq!(manager.config().video_path, None);
    }

    #[test]
    fn 不支持的扩展名在启动播放器之前就被拒绝() {
        // 这个错误的代价差很多：先校验只是弹个提示，等到 mpv 起不来再报，
        // 桌面已经白过一次了（0x052C 已发、窗口已挂）。
        let dir = temp_dir("bad-ext");
        let file = dir.join("note.txt");
        fs::write(&file, b"not a video").expect("写入临时文件");

        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));
        let err = manager.apply_video(&file).expect_err("txt 不是视频");

        assert!(err.to_string().contains("不支持"), "实际错误：{err}");
        assert_eq!(manager.config().video_path, None, "失败不能写配置");
        assert!(!manager.has_host(), "失败不能留下宿主窗口");
    }

    #[test]
    fn 视频文件不存在时不会启动宿主() {
        let dir = temp_dir("missing-video");
        let mut manager = WallpaperManager::new(Config::default(), Some(dir.join("config.json")));

        let err = manager
            .apply_video(&dir.join("nope.mp4"))
            .expect_err("文件不存在应报错");

        assert!(err.to_string().contains("不存在"));
        assert!(!manager.has_host());
        assert_eq!(manager.playback(), PlaybackState::Idle);
    }

    #[test]
    fn 没有视频时调音量只改配置不报错() {
        // 界面上的滑条一直存在，用户可能在没启用视频壁纸时就拖动它。
        let dir = temp_dir("volume");
        let config_path = dir.join("config.json");
        let mut manager = WallpaperManager::new(Config::default(), Some(config_path.clone()));

        manager.set_volume(30).expect("无声时改音量也该成功");
        assert_eq!(manager.config().volume, 30);

        let loaded = Config::load(&config_path).expect("读取应成功");
        assert_eq!(loaded.volume, 30);
    }

    #[test]
    fn 没有视频时暂停是静默成功() {
        let mut manager = WallpaperManager::new(Config::default(), None);
        manager.set_paused(true).expect("没有播放器时不该报错");
        // 但也不能把状态改成"已暂停"——那会让界面显示一个不存在的暂停。
        assert_eq!(manager.playback(), PlaybackState::Idle);
    }

    #[test]
    fn 音量超过一百会被夹住() {
        let dir = temp_dir("clamp");
        let path = dir.join("config.json");
        let mut manager = WallpaperManager::new(Config::default(), Some(path.clone()));

        manager.set_volume(250).expect("应成功");
        assert_eq!(manager.config().volume, 100);

        let loaded = Config::load(&path).expect("读取应成功");
        assert_eq!(loaded.volume, 100);
    }
}
