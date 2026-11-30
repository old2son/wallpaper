//! 管理界面。
//!
//! 阶段 0 的目标很小但必须真实：把工程跑起来、能读到配置文件、能正常退出。
//!
//! 这里**故意不放假按钮**：还没实现的功能要么不显示，要么明确标注"阶段 N 实现"，
//! 避免自己后面误以为已经接通了。

use eframe::egui;

use crate::storage::Config;
use crate::wallpaper::PlaybackState;

/// 应用名。同时作为 eframe 持久化目录的标识。
const APP_NAME: &str = "test-wallpaper";

/// 界面状态。
pub struct WallpaperApp {
    /// 已加载的配置（阶段 3 起，界面上的改动都先落到这里）。
    state: UiState,
    /// 启动过程中的提示或错误，直接展示给用户，避免静默失败。
    notice: Option<String>,
}

/// 界面持有的可变状态。
struct UiState {
    config: Config,
    /// 配置文件路径，仅用于展示。
    config_path: Option<String>,
    playback: PlaybackState,
}

impl WallpaperApp {
    /// 构造界面。配置读取失败不 panic，转成界面上的提示。
    fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let mut notice = None;

        let (config, config_path) = match crate::storage::config::config_path() {
            Ok(path) => {
                let shown = Some(path.display().to_string());
                match Config::load(&path) {
                    Ok(config) => (config, shown),
                    Err(err) => {
                        // 解析失败时给出默认配置让界面能用，但必须显式告知用户，
                        // 而不是悄悄用默认值把问题盖掉。
                        notice = Some(format!("配置加载失败：{err:#}"));
                        (Config::default(), shown)
                    }
                }
            }
            Err(err) => {
                notice = Some(format!("无法定位配置目录：{err:#}"));
                (Config::default(), None)
            }
        };

        Self {
            state: UiState {
                config,
                config_path,
                playback: PlaybackState::Idle,
            },
            notice,
        }
    }
}

impl eframe::App for WallpaperApp {
    /// egui 每帧调用一次。0.37 起必需方法是 `ui`（旧版是 `update`）。
    ///
    /// 传进来的 `ui` 是根 Ui，没有外边距和背景，需要自己留白。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.heading("动态视频壁纸");
                ui.label(
                    egui::RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .weak(),
                );
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("当前状态：");
                    ui.label(egui::RichText::new(self.state.playback.label()).strong());
                });
                ui.add_space(6.0);

                ui.label("壁纸文件：");
                match &self.state.config.video_path {
                    Some(path) => {
                        ui.label(egui::RichText::new(path.display().to_string()).monospace());
                    }
                    None => {
                        ui.label(egui::RichText::new("尚未选择（阶段 3 接入文件选择）").weak());
                    }
                }
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("音量：");
                    ui.label(format!("{}%", self.state.config.volume));
                    if self.state.config.muted {
                        ui.label(egui::RichText::new("（静音）").weak());
                    }
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                if let Some(path) = &self.state.config_path {
                    ui.label(egui::RichText::new("配置文件").small().weak());
                    ui.label(egui::RichText::new(path).small().monospace());
                }

                if let Some(notice) = &self.notice {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(notice)
                            .color(egui::Color32::from_rgb(0xC0, 0x39, 0x2B))
                            .small(),
                    );
                }

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    // 阶段 1 会在这里挂上"重新挂载桌面"之类的真实操作。
                    ui.label(
                        egui::RichText::new("阶段 0：工程骨架就绪，桌面挂载在阶段 1 实现")
                            .small()
                            .weak(),
                    );
                });
                ui.add_space(10.0);

                if ui.button("退出").clicked() {
                    // 通过 viewport 命令关闭窗口，让 eframe 正常走退出流程。
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

/// 启动界面事件循环（阻塞直到窗口关闭）。
pub fn run() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("动态视频壁纸")
            .with_inner_size([520.0, 420.0])
            .with_min_inner_size([420.0, 320.0]),
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| Ok(Box::new(WallpaperApp::new(cc)))),
    )
}
