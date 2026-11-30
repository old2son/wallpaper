//! 管理界面。
//!
//! 设计要点：
//! 1. **显式给根 Ui 铺背景**：egui 0.37 传给 `App::ui` 的是裸 Ui，没有背景也没有边距，
//!    不处理就会直接看到窗口的 clear color（深灰/黑），文字浮在上面很难读。
//!    这里同时做两件事：`clear_color` 跟随主题面板色 + 根 Frame 填满页面底色。
//! 2. **主题集中定义**：颜色、字号、控件样式统一在一处设定，避免各处硬编码出现
//!    "某处灰得看不清"。
//! 3. **文字层级**：标题 21 / 正文 14 / 说明 12 / 脚注 11，对比度逐级递减但都保证可读。
//! 4. **不放假按钮**：没实现的功能只写说明文字，不放点了没反应的控件。
//! 5. **界面不碰 Win32**：选文件、设置壁纸全部经由 [`WallpaperManager`]，
//!    这样"怎样设置壁纸"将来换成 WorkerW 动态壁纸时，界面代码不用动。

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::storage::Config;
use crate::wallpaper::{WallpaperFit, WallpaperManager, WallpaperStatus};

/// 应用名，同时作为 eframe 持久化目录标识。
const APP_NAME: &str = "test-wallpaper";

// ---- 配色（浅色主题）-------------------------------------------------- //
/// 页面底色：比纯白柔和，让白色卡片能"浮"起来。
const PAGE_BG: egui::Color32 = egui::Color32::from_rgb(0xF4, 0xF5, 0xF7);
/// 卡片底色。
const CARD_BG: egui::Color32 = egui::Color32::WHITE;
/// 卡片描边 / 分隔线。
const BORDER: egui::Color32 = egui::Color32::from_rgb(0xE4, 0xE7, 0xEC);
/// 主文字：接近纯黑但不刺眼。
const TEXT_MAIN: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x1F, 0x24);
/// 次级文字。
const TEXT_SUB: egui::Color32 = egui::Color32::from_rgb(0x4A, 0x52, 0x5B);
/// 弱化文字（脚注）。取值以"在白卡片和页面底色上都不低于 WCAG AA 4.5"为准，
/// 再淡就会掉到 3:1 以下，小字号直接糊成一片。
const TEXT_WEAK: egui::Color32 = egui::Color32::from_rgb(0x66, 0x6E, 0x78);
/// 强调色。选这个深一档的蓝，是为了让悬停态（浅蓝底上的蓝字）也满足 4.5。
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x25, 0x63, 0xD8);
/// 状态点颜色：未设置 = 琥珀，生效 = 绿，待应用 = 蓝（强调色），失败 = 红。
const DOT_IDLE: egui::Color32 = egui::Color32::from_rgb(0xE0, 0x9B, 0x2D);
const DOT_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0x18, 0xA0, 0x5B);
const DOT_FAILED: egui::Color32 = egui::Color32::from_rgb(0xD9, 0x3A, 0x3A);

/// 提示条配色：错误（浅红）与成功（浅绿）。
const NOTICE_ERR_BG: egui::Color32 = egui::Color32::from_rgb(0xFD, 0xEF, 0xEF);
const NOTICE_ERR_BORDER: egui::Color32 = egui::Color32::from_rgb(0xF3, 0xC7, 0xC7);
const NOTICE_ERR_TEXT: egui::Color32 = egui::Color32::from_rgb(0xB4, 0x26, 0x26);
const NOTICE_OK_BG: egui::Color32 = egui::Color32::from_rgb(0xEC, 0xF8, 0xF1);
const NOTICE_OK_BORDER: egui::Color32 = egui::Color32::from_rgb(0xC3, 0xE9, 0xD3);
const NOTICE_OK_TEXT: egui::Color32 = egui::Color32::from_rgb(0x14, 0x6B, 0x3F);

/// 界面状态。
pub struct WallpaperApp {
    state: UiState,
    /// 需要让用户看到的提示。成功和错误分开，配色不同，避免"设置成功了还报红"。
    notice: Option<Notice>,
}

/// 界面持有的可变状态。
struct UiState {
    manager: WallpaperManager,
    /// 配置文件路径，仅用于展示。
    config_path: Option<PathBuf>,
    /// 已经选中、但用户还没点"设为桌面壁纸"的图片。
    pending: Option<PathBuf>,
    status: WallpaperStatus,
}

/// 提示条内容。
enum Notice {
    Error(String),
    Success(String),
}

/// 取文件名用于展示；取不到就退回完整路径，保证界面上永远有字。
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl WallpaperApp {
    /// 构造界面。配置读取失败不 panic，转成界面上的提示。
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);

        let mut notice = None;

        let (config, config_path) = match crate::storage::config::config_path() {
            Ok(path) => {
                match Config::load(&path) {
                    Ok(config) => (config, Some(path)),
                    Err(err) => {
                        // 解析失败时给出默认配置让界面能用，但必须显式告知用户，
                        // 而不是悄悄用默认值把问题盖掉。
                        notice = Some(Notice::Error(format!("配置加载失败：{err:#}")));
                        (Config::default(), Some(path))
                    }
                }
            }
            Err(err) => {
                notice = Some(Notice::Error(format!("无法定位配置目录：{err:#}")));
                (Config::default(), None)
            }
        };

        let mut manager = WallpaperManager::new(config, config_path.clone());

        // 启动即恢复上次的壁纸。注意这是真的去改系统设置，
        // 所以只在"配置里有图且系统当前不是它"时才动手（判断在 manager 内部）。
        let mut status = if manager.image().is_some() {
            WallpaperStatus::Active
        } else {
            WallpaperStatus::Empty
        };

        match manager.restore_on_startup() {
            Ok(Some(report)) => {
                status = WallpaperStatus::Active;
                // 自动恢复也回读校验：不校验的话"设置了但没生效"会被当成成功。
                if report.verified {
                    notice = Some(Notice::Success(format!(
                        "已恢复上次的壁纸：{}",
                        file_label(&report.path)
                    )));
                } else {
                    notice = Some(Notice::Error(format!(
                        "已下发上次的壁纸，但系统当前壁纸仍不是它：{:?}",
                        report.actual
                    )));
                }
            }
            Ok(None) => {}
            Err(err) => {
                status = WallpaperStatus::Empty;
                notice = Some(Notice::Error(format!("{err:#}")));
            }
        }

        Self {
            state: UiState {
                manager,
                config_path,
                pending: None,
                status,
            },
            notice,
        }
    }

    // ---- 动作 ---------------------------------------------------------- //

    /// 选一张图片（对话框与拖放都走这里，保证两条路径行为一致）。
    fn select_file(&mut self, path: PathBuf) {
        if !crate::wallpaper::model::is_supported_image(&path) {
            self.notice = Some(Notice::Error(format!(
                "不支持的文件格式：{}（支持 png / jpg / bmp / gif / tif / webp）",
                path.display()
            )));
            return;
        }

        // 和已生效的是同一张图就没必要让用户再点一次"应用"。
        let same_as_applied = self
            .state
            .manager
            .image()
            .map(|applied| applied == path.as_path())
            .unwrap_or(false);
        self.state.status = if same_as_applied {
            WallpaperStatus::Active
        } else {
            WallpaperStatus::Ready
        };
        self.state.pending = Some(path);
        self.notice = None;
    }

    /// 打开系统文件对话框。
    fn choose_image(&mut self) {
        match self.state.manager.pick_image() {
            Ok(Some(path)) => self.select_file(path),
            // 用户取消，什么都不做，也不要清掉已有的选择。
            Ok(None) => {}
            Err(err) => {
                self.notice = Some(Notice::Error(format!("打开文件对话框失败：{err:#}")));
            }
        }
    }

    /// 应用当前选中的图片（没有待应用的，就重新应用当前这张）。
    fn apply_current(&mut self) {
        let target = self
            .state
            .pending
            .clone()
            .or_else(|| self.state.manager.image().map(Path::to_path_buf));
        let Some(path) = target else {
            return;
        };
        let fit = self.state.manager.config().image_fit;
        self.apply_path(path, fit);
    }

    /// 真正下发壁纸并把结果翻译成界面状态。
    fn apply_path(&mut self, path: PathBuf, fit: WallpaperFit) {
        match self.state.manager.apply_image(&path, fit) {
            Ok(report) => {
                self.state.pending = None;
                self.state.status = WallpaperStatus::Active;
                self.notice = Some(if report.verified {
                    Notice::Success(format!("壁纸已更新：{}", file_label(&report.path)))
                } else {
                    // 关键：Win32 返回成功不等于生效，这种情况必须如实告诉用户，
                    // 否则会出现"界面说成功了、桌面却没变"的诡异现象。
                    Notice::Error(format!(
                        "系统已接受请求，但回读到的壁纸仍不是这张（当前：{}），可能没生效",
                        report
                            .actual
                            .as_deref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "纯色或无壁纸".to_string())
                    ))
                });
            }
            Err(err) => {
                self.state.status = WallpaperStatus::Failed;
                self.notice = Some(Notice::Error(format!("设置壁纸失败：{err:#}")));
            }
        }
    }

    /// 切换契合度。已经生效的壁纸会立刻按新方式重铺一次。
    fn change_fit(&mut self, fit: WallpaperFit) {
        if let Err(err) = self.state.manager.set_fit(fit) {
            self.notice = Some(Notice::Error(format!("保存契合度失败：{err:#}")));
            return;
        }

        let applied = self.state.status == WallpaperStatus::Active;
        if applied {
            if let Some(path) = self.state.manager.image().map(Path::to_path_buf) {
                self.apply_path(path, fit);
            }
        }
    }

    /// 处理拖进窗口的文件。
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                // 0.37 的 DroppedFile 是 trait 对象，路径要用 `path()` 取；
                // 浏览器环境下可能没有本地路径，空路径直接跳过。
                .map(|file| file.path().to_path_buf())
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        });

        if let Some(path) = dropped.into_iter().next() {
            self.select_file(path);
        }
    }

    /// 界面上要展示的图片：优先"待应用"的，其次"已生效"的。
    fn displayed_image(&self) -> Option<&Path> {
        self.state
            .pending
            .as_deref()
            .or_else(|| self.state.manager.image())
    }
}

/// 应用浅色主题。
///
/// 为什么要锁 `Light`：系统是深色模式时 egui 默认跟随系统，但这套配色是按浅色
/// 设计的，不锁定会出现"浅色卡片 + 深色控件"的割裂感。
fn configure_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);

    // 先拿官方 light 主题做底，再覆盖需要调整的字段，比从零构造稳。
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = PAGE_BG;
    visuals.window_fill = CARD_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(0xFA, 0xFB, 0xFC);
    // 全局文字色兜底：某个控件忘了指定颜色时也不会退回灰色。
    visuals.override_text_color = Some(TEXT_MAIN);
    visuals.selection.bg_fill = egui::Color32::from_rgb(0xD8, 0xE6, 0xFF);
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);

    // 非交互控件（标签、分隔线）用浅描边 + 主文字色。
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_MAIN);

    // 普通按钮：白底、浅边框、深色文字。
    visuals.widgets.inactive.bg_fill = CARD_BG;
    visuals.widgets.inactive.weak_bg_fill = CARD_BG;
    visuals.widgets.inactive.bg_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgb(0xD5, 0xDA, 0xE1));
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_MAIN);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

    // 悬停：淡蓝底 + 蓝色文字。
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);

    // 按下：更深的蓝。
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0xDF, 0xEA, 0xFD);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(0xDF, 0xEA, 0xFD);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgb(0x1B, 0x4E, 0xB8));
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);

    ctx.set_visuals(visuals);

    // 字号与间距统一设定，避免各处再写 .size()。
    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        style
            .text_styles
            .insert(TextStyle::Heading, egui::FontId::proportional(21.0));
        style
            .text_styles
            .insert(TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Small, egui::FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, egui::FontId::monospace(12.0));

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(14.0, 6.0);
        style.spacing.interact_size.y = 26.0;
    });
}

/// 统一的卡片容器。
///
/// 内部先把宽度撑满，保证多张卡片左右对齐；内容闭包的返回值原样透出。
fn card<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin {
            left: 16,
            right: 16,
            top: 12,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        })
        .inner
}

/// 卡片内的小标题。
fn caption(text: &str) -> egui::RichText {
    egui::RichText::new(text).size(12.0).color(TEXT_SUB)
}

/// 卡片内的正文值。
fn value(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text.into()).size(14.0).color(TEXT_MAIN)
}

/// 画一个状态圆点，并把布局位置让出来。
fn status_dot(ui: &mut egui::Ui, status: WallpaperStatus) {
    let color = match status {
        WallpaperStatus::Active => DOT_ACTIVE,
        WallpaperStatus::Ready => ACCENT,
        WallpaperStatus::Failed => DOT_FAILED,
        WallpaperStatus::Empty => DOT_IDLE,
    };

    // 先占用 10x10 的布局空间，再往这块矩形里画圆。用 allocate 而不是按固定坐标
    // 直接画，圆点才会跟着布局流走，窗口缩放时不会错位。
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

impl eframe::App for WallpaperApp {
    /// egui 每帧调用一次。0.37 起必需方法是 `ui`（旧版是 `update`）。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // 支持把图片直接拖进窗口——比"点按钮找路径"快得多，且零依赖。
        self.handle_dropped_files(ui.ctx());

        // 根 Ui 没有背景和边距，这里用 Frame 铺底色 + 留白，
        // 否则内容会贴着窗口边缘，背景露的是 clear color。
        egui::Frame::new()
            .fill(PAGE_BG)
            .inner_margin(egui::Margin {
                left: 20,
                right: 20,
                top: 16,
                bottom: 14,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // 窗口拖小时内容可能超界，包一层滚动避免被裁掉。
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.header(ui);
                        ui.add_space(14.0);
                        self.status_card(ui);
                        ui.add_space(10.0);
                        self.file_card(ui);
                        ui.add_space(10.0);
                        self.audio_card(ui);

                        if self.notice.is_some() {
                            ui.add_space(10.0);
                            self.notice_card(ui);
                        }

                        ui.add_space(14.0);
                        self.footer(ui);
                    });
            });
    }

    /// 让窗口的 clear color 跟随主题面板色。
    ///
    /// 不覆盖这个方法的话，内容之外的区域会露出发黑的默认清屏色，
    /// 视觉效果就是"内容浮在一块黑板上"，和白底卡片严重割裂。
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let fill = visuals.panel_fill;
        [
            fill.r() as f32 / 255.0,
            fill.g() as f32 / 255.0,
            fill.b() as f32 / 255.0,
            1.0,
        ]
    }
}

impl WallpaperApp {
    /// 顶部标题区。
    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("动态视频壁纸")
                        .size(21.0)
                        .color(TEXT_MAIN)
                        .strong(),
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("把本地图片设成桌面壁纸，视频壁纸在后续阶段接入")
                        .size(12.0)
                        .color(TEXT_SUB),
                );
            });

            // 版本号右对齐，做成淡淡的胶囊。
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(0xEC, 0xEF, 0xF3))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 3,
                        bottom: 3,
                    })
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(11.0)
                                .color(TEXT_SUB),
                        );
                    });
            });
        });
    }

    /// 当前状态卡片。
    fn status_card(&self, ui: &mut egui::Ui) {
        // 右侧显示"模式"，让人一眼看出桌面现在是什么状态。
        let mode = match self.displayed_image() {
            Some(_) => format!(
                "静态图片 · {}",
                self.state.manager.config().image_fit.label()
            ),
            None => "未选择壁纸".to_string(),
        };

        card(ui, |ui| {
            ui.label(caption("当前状态"));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                status_dot(ui, self.state.status);
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(self.state.status.label())
                        .size(15.0)
                        .color(TEXT_MAIN)
                        .strong(),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(mode).size(12.0).color(TEXT_WEAK));
                });
            });
        });
    }

    /// 壁纸图片卡片：当前图片 + 选择/应用 + 契合度。
    fn file_card(&mut self, ui: &mut egui::Ui) {
        // 先把要用的信息拷出来，闭包里就不用同时持有 &mut self 和不可变借用。
        let shown = self.displayed_image().map(Path::to_path_buf);
        let applied = self.state.manager.image().map(Path::to_path_buf);
        let fit = self.state.manager.config().image_fit;

        card(ui, |ui| {
            ui.label(caption("壁纸图片"));
            ui.add_space(6.0);

            match &shown {
                Some(path) => {
                    // 优先展示文件名，完整路径退到第二行弱化显示——
                    // 用户关心的是"哪张图"，不是它在磁盘上的完整路径。
                    ui.label(value(file_label(path)).strong());
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(path.display().to_string())
                            .size(11.0)
                            .color(TEXT_WEAK),
                    );
                }
                None => {
                    ui.label(value("尚未选择图片"));
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(
                            "支持 png / jpg / bmp / gif / tif / webp，也可以把图片直接拖进窗口",
                        )
                        .size(11.0)
                        .color(TEXT_WEAK),
                    );
                }
            }

            // 选了新图但还没应用，必须显式提示，否则用户会以为"选了就换了"。
            if let (Some(pending), Some(current)) = (&shown, &applied) {
                if pending != current {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("这张还没应用到桌面")
                            .size(11.0)
                            .color(ACCENT),
                    );
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("选择图片…").clicked() {
                    self.choose_image();
                }
                if ui
                    .add_enabled(shown.is_some(), egui::Button::new("设为桌面壁纸"))
                    .clicked()
                {
                    self.apply_current();
                }
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(caption("契合度"));
                ui.add_space(4.0);
                let mut selected = fit;
                egui::ComboBox::from_id_salt("wallpaper_fit")
                    .selected_text(selected.label())
                    .width(88.0)
                    .show_ui(ui, |ui| {
                        for option in WallpaperFit::ALL {
                            ui.selectable_value(&mut selected, option, option.label());
                        }
                    });
                if selected != fit {
                    self.change_fit(selected);
                }
            });

            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("填充会裁掉多余部分，适应会留黑边；改动会立刻重新铺到桌面")
                    .size(11.0)
                    .color(TEXT_WEAK),
            );
        });
    }

    /// 播放参数卡片（视频壁纸用，阶段 2 接入）。
    fn audio_card(&self, ui: &mut egui::Ui) {
        let config = self.state.manager.config();

        card(ui, |ui| {
            ui.label(caption("视频播放参数"));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(value("音量"));
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("{}%", config.volume))
                        .size(14.0)
                        .color(ACCENT)
                        .strong(),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, color) = if config.muted {
                        ("静音", TEXT_SUB)
                    } else {
                        ("有声", DOT_ACTIVE)
                    };
                    ui.label(egui::RichText::new(text).size(12.0).color(color));
                });
            });

            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("当前仅支持静态图片；视频壁纸会在阶段 2 接入播放器")
                    .size(11.0)
                    .color(TEXT_WEAK),
            );
        });
    }

    /// 提示条。错误用浅红、成功用浅绿，颜色本身就是信息。
    fn notice_card(&self, ui: &mut egui::Ui) {
        let Some(notice) = &self.notice else {
            return;
        };

        let (fill, border, color, text) = match notice {
            Notice::Error(text) => (NOTICE_ERR_BG, NOTICE_ERR_BORDER, NOTICE_ERR_TEXT, text),
            Notice::Success(text) => (NOTICE_OK_BG, NOTICE_OK_BORDER, NOTICE_OK_TEXT, text),
        };

        egui::Frame::new()
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin {
                left: 16,
                right: 16,
                top: 10,
                bottom: 10,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(text).size(12.0).color(color));
            });
    }

    /// 底部：配置路径 + 退出按钮。
    fn footer(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("配置文件").size(11.0).color(TEXT_WEAK));
                match &self.state.config_path {
                    Some(path) => {
                        ui.label(
                            egui::RichText::new(path.display().to_string())
                                .size(11.0)
                                .monospace()
                                .color(TEXT_SUB),
                        );
                    }
                    None => {
                        ui.label(
                            egui::RichText::new("未定位到配置目录")
                                .size(11.0)
                                .color(DOT_FAILED),
                        );
                    }
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
            .with_inner_size([540.0, 520.0])
            .with_min_inner_size([420.0, 360.0]),
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| Ok(Box::new(WallpaperApp::new(cc)))),
    )
}

/// 相对亮度（WCAG 2.1 定义）。
#[cfg(test)]
fn relative_luminance(color: egui::Color32) -> f32 {
    fn channel(value: u8) -> f32 {
        let v = value as f32 / 255.0;
        if v <= 0.039_28 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// 对比度（1.0 ~ 21.0）。
#[cfg(test)]
fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 对比度回归测试。
///
/// 背景：界面第一版就是踩了"深底灰字"的坑，小字号根本读不出来。
/// 用测试把配色的可读性钉住，以后调色只要不满足 WCAG AA（正文 4.5:1）就直接挂掉，
/// 不用再靠肉眼判断。
#[cfg(test)]
mod tests {
    use super::*;

    /// 正文级文字（14px 及以下）的门槛是 4.5:1。
    const AA_NORMAL: f32 = 4.5;

    fn assert_readable(fg: egui::Color32, bg: egui::Color32, what: &str) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= AA_NORMAL,
            "{what} 对比度只有 {ratio:.2}，低于 AA 要求的 {AA_NORMAL:.1}"
        );
    }

    #[test]
    fn 主文字在两种底色上都清晰() {
        assert_readable(TEXT_MAIN, CARD_BG, "主文字/卡片");
        assert_readable(TEXT_MAIN, PAGE_BG, "主文字/页面");
    }

    #[test]
    fn 次级与弱化文字都达到可读门槛() {
        assert_readable(TEXT_SUB, CARD_BG, "次级文字/卡片");
        assert_readable(TEXT_SUB, PAGE_BG, "次级文字/页面");
        assert_readable(TEXT_WEAK, CARD_BG, "弱化文字/卡片");
        assert_readable(TEXT_WEAK, PAGE_BG, "弱化文字/页面");
    }

    #[test]
    fn 强调色在悬停底色上也够清楚() {
        let hover_bg = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
        assert_readable(ACCENT, CARD_BG, "强调色/卡片");
        assert_readable(ACCENT, hover_bg, "强调色/悬停底");
    }

    #[test]
    fn 文字层级有明显梯度() {
        // 层级不能靠"都很淡"来区分，必须是逐级变浅且每一级都可读。
        let main = contrast_ratio(TEXT_MAIN, CARD_BG);
        let sub = contrast_ratio(TEXT_SUB, CARD_BG);
        let weak = contrast_ratio(TEXT_WEAK, CARD_BG);
        assert!(main > sub && sub > weak, "层级应为 主 > 次级 > 弱化");
        assert!(sub - weak > 1.0, "次级与弱化差距太小，视觉上会糊成一级");
    }

    #[test]
    fn 提示条文字在自身底色上可读() {
        assert_readable(NOTICE_ERR_TEXT, NOTICE_ERR_BG, "错误提示");
        assert_readable(NOTICE_OK_TEXT, NOTICE_OK_BG, "成功提示");
    }
}
