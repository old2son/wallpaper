//! 壁纸轮播：按固定间隔把桌面换成清单里的下一张。
//!
//! # 为什么轮播线程不放在界面里
//!
//! 界面可以「收进托盘」——那时窗口不可见，egui 不再按固定节奏跑帧。
//! 如果靠界面的 `update()` 计时，收进托盘之后轮播就悄悄停住了，
//! 这是最难排查的一类问题（用户以为开着，其实早就停了）。
//!
//! 轮播属于业务行为，必须有独立于界面的时间基准，所以这里起一个常驻线程。
//!

//! # 清单只有一种来源
//!
//! 轮播只轮用户亲手加进来的素材（图片或视频），没有"扫某个目录"这条路。
//! 少一个来源就少一类"开着轮播，但轮的不是我以为的那些"的困惑。
//! 清单每轮都从快照里现读现过滤，不缓存：缓存会让"删掉一张后它还在轮"
//! 变成理所当然。
//!
//! # 线程与服务的关系
//!
//! 线程只持有 `Weak<Service>`：轮播线程不能把服务钉住，否则退出时
//! `Service::drop` 永远不会跑，`stop_wallpaper` 也就执行不到，桌面上会留一个
//! 没有主人的壁纸窗口。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::command::Fade;
use super::model::classify;
use super::service::Service;

/// 间隔下限。
///
/// 一次换图在系统那边要走"解码 + 转码 + 重绘"，实测 0.3~2 秒。
/// 间隔再短就会变成"上一张还没铺稳就又换"，桌面看起来在闪。
pub const MIN_INTERVAL_SECS: u32 = 5;

/// 间隔上限：一天。再长就不是轮播而是"偶尔换一张"了。
pub const MAX_INTERVAL_SECS: u32 = 24 * 60 * 60;

/// 轮播线程的巡检间隔。
///
/// 关掉轮播时线程也要每 300ms 醒一次，这样"立即切换"和"退出"都不会等太久；
/// 一次巡检只是升级一个 `Weak` 加读一份快照，CPU 开销可以忽略。
const TICK: Duration = Duration::from_millis(300);

/// 切换时的过渡效果。
///
/// 全部在**壁纸层内部**完成：宿主窗口不换、不销毁，同一个交换链里把新旧两张图
/// 按效果摆好再呈现（实现见 [`crate::platform::windows::image_view::Effect`]）。
///
/// 这一点是踩坑踩出来的：更早的版本是在 `Progman` 顶上盖一块分层窗口做淡入，
/// 盖住的是"整个桌面"，所以图标跟着一起变淡；遮罩撤掉那一刻下层还没准备好，
/// 又像"切换完桌面刷了一下"。壁纸层在图标**下面**，只有在那一层里自己画，
/// 才能做到"画面在动、图标不动、收尾不闪"。
///
/// 几何效果（滑动 / 上滑 / 中心展开 / 窗帘）在遮罩方案里做过一版又删了：那时
/// 只能靠"逐帧把可见区域写成不透明"模拟，边缘是二值硬边、像 PPT 切换。
/// 现在绘制发生在壁纸层内部，裁剪和平移都是绘制参数，边缘天然干净，所以重新
/// 加了回来。
///
/// 只有"轮播自动换图"走过渡；手动设壁纸和「立即切换一张」永远是瞬时的——
/// 那两种是用户主动操作，等半秒才看到结果是纯粹的迟钝感。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transition {
    /// 直接切换。
    #[default]
    None,
    /// 交叉溶解：旧图淡出、新图淡入。
    Fade,
    /// 滑动：新图从右侧推入，旧图被挤出左边。
    Slide,
    /// 上滑：新图从下方推入。
    Up,
    /// 中心展开：新图从画面中心向四周扩张。
    Center,
    /// 窗帘：旧图从中缝向两侧分开。
    Curtain,
}

impl Transition {
    /// 全部可选效果，界面按这个顺序排（也是配置里允许的取值）。
    pub const ALL: [Transition; 6] = [
        Transition::None,
        Transition::Fade,
        Transition::Slide,
        Transition::Up,
        Transition::Center,
        Transition::Curtain,
    ];

    /// 给人看的名字。
    pub fn label(self) -> &'static str {
        match self {
            Transition::None => "关闭",
            Transition::Fade => "淡化",
            Transition::Slide => "滑动",
            Transition::Up => "上滑",
            Transition::Center => "中心展开",
            Transition::Curtain => "窗帘",
        }
    }

    /// 配置里的字符串值。
    ///
    /// `fade` 这个 key 从"黑场淡入"一直用到现在，语义换过一次（黑幕 → 新图），
    /// 名字不动——用户上一版的配置读回来还能直接生效。
    fn as_key(self) -> &'static str {
        match self {
            Transition::None => "none",
            Transition::Fade => "fade",
            Transition::Slide => "slide",
            Transition::Up => "up",
            Transition::Center => "center",
            Transition::Curtain => "curtain",
        }
    }

    fn from_key(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Transition::None),
            // `dissolve` / `crossfade` 是历史别名，读回来仍认。
            "fade" | "dissolve" | "crossfade" => Some(Transition::Fade),
            // 这几个 key 在遮罩方案里用过、后来一度删掉，现在换了实现重新支持，
            // 所以老配置里残留的值能直接生效，不用用户重选。
            "slide" => Some(Transition::Slide),
            // `up` 是当年的名字，`slide_up` 只是自己手改配置时的习惯写法。
            "up" | "slide_up" => Some(Transition::Up),
            "center" | "reveal" => Some(Transition::Center),
            "curtain" => Some(Transition::Curtain),
            // 只删过 `blinds`（百叶）：十几个细条在整屏图上看着像干扰纹，
            // 没必要再加回来。未知值一律落 `None`，不偷偷换成别的效果。
            _ => None,
        }
    }
}

// 手写 serde：和当年的 `SlideshowScope` 同一个理由——未知值不能让整份配置解析失败。
//
// 直接 derive 的话，配置里出现一个新版才有、或用户手改错的过渡名，会让
// `Config::load` 整个报错回退默认值：间隔、清单、收藏全丢，用户只知道
// "我的设置不见了"。这里退化成"无过渡"再记一条 warning，代价只是一次不闪。
impl Serialize for Transition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_key())
    }
}

impl<'de> Deserialize<'de> for Transition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Transition::from_key(&raw).unwrap_or_else(|| {
            log::warn!("未知或已删除的过渡效果 `{raw}`，按「关闭」处理");
            Transition::None
        }))
    }
}

/// 过渡时长的下限（毫秒）。
///
/// 低于 100ms 人眼看到的是"闪一下"而不是渐变，比直接切换还难看。
pub const MIN_TRANSITION_MS: u32 = 100;

/// 过渡时长的上限（毫秒）。
///
/// 1.5 秒已经是"慢慢地淡过去"的观感了。再长用户会以为程序卡住了。
pub const MAX_TRANSITION_MS: u32 = 1500;

/// 轮播设置。整块存进配置文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Slideshow {
    /// 是否开启。默认关闭——没人希望程序第一次运行就自己换壁纸。
    pub enabled: bool,
    /// 切换间隔（秒）。
    pub interval_secs: u32,
    /// 是否随机顺序。关掉就是按添加顺序一张张轮。
    pub shuffle: bool,
    /// 过渡效果。
    pub transition: Transition,
    /// 整段过渡的时长（毫秒）。
    ///
    /// 上一版这里存的是"单侧"时长（盖住一半、露出再一半），因为那是黑场
    /// 遮罩的两段对称动画。现在只有一段"新图淡入"，所以它直接就是总时长。
    pub transition_ms: u32,
    /// 轮播清单（图片与视频混排）——也是唯一的素材来源。
    ///
    /// 顺序就是用户添加的顺序：界面按这个顺序显示，轮播按这个顺序走。
    pub items: Vec<PathBuf>,
}

impl Default for Slideshow {
    fn default() -> Self {
        Self {
            enabled: false,
            // 5 分钟：短到能看出在轮播，长到不会打断正在看的东西。
            interval_secs: 300,
            shuffle: false,
            // 默认不闪：过渡是锦上添花，第一次运行就不该有任何多余动作。
            transition: Transition::None,
            // 0.5 秒：短到不打断，长到能看清是"图片在慢慢浮上来"。
            // 取的是预设档里的值，免得新建配置时界面高亮的是隔壁那一档。
            transition_ms: 500,
            items: Vec::new(),
        }
    }
}

impl Slideshow {
    /// 把外部来源的值收进合法范围。
    ///
    /// 手改配置能写出 `interval_secs: 0`，旧版本也可能没有这个字段；
    /// 不归一化的话轮播会变成"每 0 秒换一张"，桌面直接进入闪烁状态。
    pub fn normalized(mut self) -> Self {
        self.interval_secs = self
            .interval_secs
            .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS);
        self.transition_ms = self
            .transition_ms
            .clamp(MIN_TRANSITION_MS, MAX_TRANSITION_MS);
        self
    }

    /// 这次过渡演什么、演多久；关闭过渡时为 `None`。
    ///
    /// 时长在这里夹到合法区间：配置是手改得动的，`transition_ms: 50000` 会让
    /// 轮播线程在"过渡"里一卡一分钟，界面上什么都动不了。
    pub fn fade(&self) -> Option<Fade> {
        let duration = Duration::from_millis(
            self.transition_ms
                .clamp(MIN_TRANSITION_MS, MAX_TRANSITION_MS) as u64,
        );
        match self.transition {
            Transition::None => None,
            effect => Some(Fade { effect, duration }),
        }
    }

    /// 往自定义清单里加文件，返回真正新增了几个。
    ///
    /// 去重（Windows 路径大小写不敏感）并跳过不支持的格式：多选时很容易
    /// 顺手带上一个 txt，让它进清单只会在轮播时失败一次。
    pub fn add_items(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let mut added = 0;
        for path in paths {
            if classify(&path).is_none() {
                log::info!("跳过不是壁纸的文件：{}", path.display());
                continue;
            }
            if self.items.iter().any(|item| key(item) == key(&path)) {
                continue;
            }
            self.items.push(path);
            added += 1;
        }
        added
    }

    /// 从自定义清单里移除一个（界面上点 × 用）。
    pub fn remove_item(&mut self, path: &Path) -> bool {
        let before = self.items.len();
        self.items.retain(|item| key(item) != key(path));
        self.items.len() != before
    }

    /// "5 分钟"这种给人看的间隔文案。
    pub fn interval_label(&self) -> String {
        interval_label(self.interval_secs)
    }
}

/// 秒数 → 文案。整分/整时用更大的单位，其余就写秒。
pub fn interval_label(secs: u32) -> String {
    let secs = secs.max(1);
    if secs % 3600 == 0 {
        format!("{} 小时", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{secs} 秒")
    }
}

/// 收集这一轮要轮播的文件。
///
/// **保持添加顺序**：用户是照着顺序加的，界面也照这个顺序显示，
/// 轮播顺序跟着界面走才不会让人困惑。
///
/// 顺手做两件必须做的事：去重（Windows 路径大小写不敏感）和跳过已经不存在的
/// 文件。后者尤其重要——留在清单里的话，每一轮都会在同一个坏路径上失败一次。
pub fn build_playlist(settings: &Slideshow) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    settings
        .items
        .iter()
        .filter(|path| path.is_file())
        .filter(|path| seen.insert(key(path)))
        .cloned()
        .collect()
}

/// 算出下一张的下标。
///
/// `current` 是"桌面上正在显示的那一张"在清单里的位置。为 `None` 有两种情况：
/// 还没设过壁纸，或者当前壁纸不在这个范围的清单里（比如用户手动换了别的图）。
///
/// 返回 `None` 只有一种含义：**没得换**（空清单，或清单里就一张且正在显示）。
pub fn next_index(
    len: usize,
    current: Option<usize>,
    shuffle: bool,
    seed: &mut u64,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if len == 1 {
        // 把同一张图再设一遍，除了让桌面闪一下没有任何意义。
        return if current == Some(0) { None } else { Some(0) };
    }
    if shuffle {
        let mut pick = (xorshift(seed) % len as u64) as usize;
        if Some(pick) == current {
            // 随机不能随机到"还是这张"：用户看到的就是"没换"。
            pick = (pick + 1) % len;
        }
        Some(pick)
    } else {
        Some(match current {
            Some(index) => (index + 1) % len,
            None => 0,
        })
    }
}

/// 路径比较用的键：Windows 大小写不敏感。
fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// 一个够用的伪随机数发生器（xorshift64）。
///
/// 不引入 `rand`：轮播只需要"看起来别太有规律"，没有任何密码学要求。
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// 种子。`| 1` 是为了避开全 0 状态——xorshift 的 0 是吸收态，会一直产出 0。
fn seed_from_clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        | 1
}

/// 轮播线程的把手。
///
/// 只放控制信号和"下次切换时刻"，不放清单：清单每次现算。
pub struct SlideshowRunner {
    /// 请求"立刻切一张"。取走即复位。
    step: AtomicBool,
    /// 请求"重新计时"（改了开关、间隔或范围）。取走即复位。
    reset: AtomicBool,
    /// 下一次切换的时刻，给界面做倒计时用。
    next_at: Mutex<Option<Instant>>,
}

impl SlideshowRunner {
    /// 建把手，不启动线程。
    ///
    /// 线程要等服务对象构造完才能起（它只拿 `Weak`），所以拆成两步。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            step: AtomicBool::new(false),
            reset: AtomicBool::new(false),
            next_at: Mutex::new(None),
        })
    }

    /// 启动轮播线程。重复调用会起多个线程，所以只允许 `bootstrap` 调一次。
    pub fn spawn(self: &Arc<Self>, service: Weak<Service>) {
        let runner = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("wallpaper-slideshow".to_string())
            .spawn(move || run(service, runner));
        if let Err(err) = spawned {
            // 线程起不来不该让整个程序不可用：手动设置壁纸仍然可用。
            log::error!("启动轮播线程失败：{err}");
        }
    }

    /// 请轮播线程立刻切一张。
    pub fn request_step(&self) {
        self.step.store(true, Ordering::Release);
    }

    /// 请轮播线程重新计时（设置变了）。
    pub fn request_reset(&self) {
        self.reset.store(true, Ordering::Release);
    }

    /// 下一次切换的时刻。没开启时为 `None`。
    pub fn next_at(&self) -> Option<Instant> {
        *self.next_at.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// 线程主循环。
///
/// 结构刻意做成"轮询 + 时刻比较"，而不是用 `Condvar` 做精确等待：
/// 轮播线程不是实时系统，300ms 的误差（相对最短 5 秒的间隔）没有意义，
/// 但少一套条件变量就少一类"唤醒丢了导致永远不切"的疑难问题。
fn run(service: Weak<Service>, runner: Arc<SlideshowRunner>) {
    let mut next_at: Option<Instant> = None;
    let mut cursor: Option<usize> = None;
    let mut seed = seed_from_clock();

    loop {
        // 服务没了（进程正在退出）就收工。`Weak` 不上调，不会拖住析构。
        let Some(service) = service.upgrade() else {
            return;
        };
        if service.quit_requested() {
            return;
        }

        let step = runner.step.swap(false, Ordering::AcqRel);
        if runner.reset.swap(false, Ordering::AcqRel) {
            // 设置变了：从"现在"重新算一个完整间隔。
            // 不这么做的话，把间隔从 5 分钟改成 10 秒会立刻触发一次切换，
            // 用户会以为程序在乱动。
            next_at = None;
            cursor = None;
        }

        // 读快照而不是管理器：慢动作正在跑时这里也不会被卡住。
        let settings = service.view().slideshow;
        let interval = Duration::from_secs(settings.interval_secs.max(1) as u64);
        let now = Instant::now();

        if settings.enabled {
            // 刚开启时先记一个完整间隔，别马上换。
            if next_at.is_none() {
                next_at = Some(now + interval);
            }
        } else {
            next_at = None;
        }

        // 「立即切换」在关闭状态下也生效，当成手动单步。
        let due = step || next_at.is_some_and(|at| now >= at);
        if due {
            advance(&service, &settings, &mut cursor, &mut seed);
            if settings.enabled {
                // 用"动作结束的时刻"重新计时：一次换图要 0.3~2 秒，
                // 从开始时刻算会让实际间隔比设置的短一截。
                next_at = Some(Instant::now() + interval);
            }
        }

        *runner.next_at.lock().unwrap_or_else(|err| err.into_inner()) = next_at;
        thread::sleep(TICK);
    }
}

/// 真正换一张。
///
/// 失败只记日志：轮播是后台行为，弹提示条会打断用户正在做的事，
/// 而且下一轮还会再试。
fn advance(service: &Service, settings: &Slideshow, cursor: &mut Option<usize>, seed: &mut u64) {
    // 用户正在手动设置壁纸（后台慢动作）时不抢。
    // 两件事同时改管理器，谁赢完全看调度，结果是不可预测的。
    if service.busy().is_some() {
        log::debug!("有手动操作正在进行，跳过这一轮轮播");
        return;
    }

    let view = service.view();
    let list = build_playlist(settings);
    if list.is_empty() {
        log::warn!("轮播清单是空的（没有图片/视频，或者文件都不在了），本轮跳过");
        return;
    }

    // 以"桌面上现在这一张"为基准；它不在清单里时，退回上一次轮播的位置，
    // 这样即使中间被手动换过壁纸，顺序轮播也不会从第一张重头再来。
    let current = view
        .image
        .clone()
        .or_else(|| view.video.clone())
        .and_then(|active| list.iter().position(|path| key(path) == key(&active)))
        .or_else(|| cursor.filter(|index| *index < list.len()));

    let Some(index) = next_index(list.len(), current, settings.shuffle, seed) else {
        // 清单只有一张且正在显示：没必要重设。
        return;
    };
    // 先记位置再执行：即使这次应用失败，下一轮也会从下一张开始，
    // 不会在同一张坏文件上反复失败。
    *cursor = Some(index);

    let next = list[index].clone();

    // 过渡交给渲染器自己演：图片在壁纸层内换纹理并溶解；视频先截帧定格再溶解
    // （视频的像素在 mpv 进程里，拿不到就没法直接混，只能定格）。
    //
    // 这里只传"淡多久"，不参与任何绘制——上一版是先在顶层盖一层遮罩、
    // 再换图、再撤遮罩，用户看到的是整个屏幕（连同图标）一起变淡，
    // 而且撤遮罩那一刻下层还没准备好，看起来像桌面刷新了一下。
    let fade = settings.fade();

    // 唯一会阻塞的一段：`apply_wallpaper` 内部要等宿主窗口、mpv 或解码器就绪。
    // 这段在后台线程里，界面读的是快照，不会卡。
    let applied = {
        let mut manager = service.manager();
        manager.apply_wallpaper(&next, fade)
    };

    match applied {
        Ok(_) => {
            log::info!("轮播已切换：{}", next.display());
            service.refresh_view();
            service.wake();
        }
        Err(err) => log::warn!("轮播切换失败（{}）：{err:#}", next.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "test-wallpaper-slideshow-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn 默认是关闭的() {
        // 第一次运行就自己换壁纸会让人以为中了病毒。
        let settings = Slideshow::default();
        assert!(!settings.enabled);
        assert!(settings.items.is_empty());
    }

    #[test]
    fn 间隔会被钳制到合法范围() {
        let too_small = Slideshow {
            interval_secs: 0,
            ..Slideshow::default()
        }
        .normalized();
        assert_eq!(too_small.interval_secs, MIN_INTERVAL_SECS);

        let too_large = Slideshow {
            interval_secs: u32::MAX,
            ..Slideshow::default()
        }
        .normalized();
        assert_eq!(too_large.interval_secs, MAX_INTERVAL_SECS);
    }

    #[test]
    fn 间隔文案会挑合适的单位() {
        assert_eq!(interval_label(30), "30 秒");
        assert_eq!(interval_label(60), "1 分钟");
        assert_eq!(interval_label(300), "5 分钟");
        assert_eq!(interval_label(3600), "1 小时");
        assert_eq!(interval_label(5400), "90 分钟");
    }

    #[test]
    fn 顺序轮播会走完一圈再回到开头() {
        // 这是"轮播"这个词的全部含义：不重不漏地转圈。
        let mut seed = 1;
        let mut index = next_index(4, None, false, &mut seed);
        assert_eq!(index, Some(0), "没有当前项时从第一张开始");

        let mut visited = vec![index.unwrap()];
        for _ in 0..3 {
            index = next_index(4, index, false, &mut seed);
            visited.push(index.unwrap());
        }
        assert_eq!(visited, vec![0, 1, 2, 3]);

        index = next_index(4, index, false, &mut seed);
        assert_eq!(index, Some(0), "走完一圈要回到开头");
    }

    #[test]
    fn 只有一张时不会反复重设() {
        // 重设同一张图除了让桌面闪一下没有意义。
        let mut seed = 1;
        assert_eq!(next_index(1, Some(0), false, &mut seed), None);
        assert_eq!(next_index(1, None, false, &mut seed), Some(0));
        assert_eq!(next_index(0, None, false, &mut seed), None, "空清单没得换");
    }

    #[test]
    fn 随机模式不会连续抽到同一张() {
        let mut seed = seed_from_clock();
        let mut index = Some(0);
        for _ in 0..200 {
            let next = next_index(5, index, true, &mut seed).expect("有 5 张必然能抽到");
            assert_ne!(Some(next), index, "随机到同一张等于没换");
            assert!(next < 5);
            index = Some(next);
        }
    }

    #[test]
    fn 清单会去重并跳过不存在的文件() {
        // 同一个文件重复加（大小写不同）会让"下一张"莫名停在同一张；
        // 已经被删掉的文件留在清单里，则会让每一轮都在它身上失败一次。
        let dir = temp_dir("dedup");
        let a = dir.join("a.jpg");
        let b = dir.join("b.jpg");
        for file in [&a, &b] {
            fs::write(file, b"x").expect("写文件");
        }

        let settings = Slideshow {
            items: vec![
                b.clone(),
                a.clone(),
                PathBuf::from(a.to_string_lossy().to_uppercase()),
                dir.join("deleted.jpg"),
            ],
            ..Slideshow::default()
        };
        assert_eq!(build_playlist(&settings), vec![b, a], "去重且保持添加顺序");
    }

    #[test]
    fn 空清单时没有可轮播的文件() {
        // 一张都没加：这一轮跳过，不能让程序自己去扫某个默认目录。
        assert!(build_playlist(&Slideshow::default()).is_empty());
    }

    #[test]
    fn 添加图片会去重并跳过非壁纸() {
        let dir = temp_dir("add-items");
        let a = dir.join("a.jpg");
        let b = dir.join("b.mp4");
        let txt = dir.join("note.txt");
        for file in [&a, &b, &txt] {
            fs::write(file, b"x").expect("写文件");
        }

        let mut settings = Slideshow::default();
        assert_eq!(settings.add_items(vec![a.clone(), b.clone()]), 2);
        // 再选一遍同一张（大小写不同）、外加一个 txt：都不该进清单。
        let again = PathBuf::from(a.to_string_lossy().to_uppercase());
        assert_eq!(settings.add_items(vec![again, txt]), 0);
        assert_eq!(settings.items.len(), 2, "重复和非壁纸都不能进清单");

        assert!(settings.remove_item(&a));
        assert_eq!(settings.items, vec![b]);
        assert!(!settings.remove_item(&a), "删没了要返回 false");
    }

    #[test]
    fn 自定义清单保持添加顺序() {
        // 用户是照着顺序加的，轮播也照这个顺序走，才和面板里看到的一致。
        let dir = temp_dir("custom-order");
        let b = dir.join("b.jpg");
        let a = dir.join("a.jpg");
        for file in [&b, &a] {
            fs::write(file, b"x").expect("写文件");
        }

        let mut settings = Slideshow::default();
        settings.add_items(vec![b.clone(), a.clone()]);

        let list = build_playlist(&settings);
        assert_eq!(list, vec![b, a], "按添加顺序，不按文件名排序");
    }

    #[test]
    fn 默认不做过渡() {
        // 第一次运行就不该有额外动作：默认直接切换。
        let settings = Slideshow::default();
        assert_eq!(settings.transition, Transition::None);
        assert!(settings.fade().is_none());
    }

    #[test]
    fn 过渡时长会被钳制到合法范围() {
        let too_short = Slideshow {
            transition: Transition::Fade,
            transition_ms: 0,
            ..Slideshow::default()
        }
        .normalized();
        assert_eq!(too_short.transition_ms, MIN_TRANSITION_MS);

        let too_long = Slideshow {
            transition: Transition::Fade,
            transition_ms: u32::MAX,
            ..Slideshow::default()
        }
        .normalized();
        assert_eq!(too_long.transition_ms, MAX_TRANSITION_MS);
    }

    #[test]
    fn 开启过渡时给出整段时长() {
        let settings = Slideshow {
            transition: Transition::Fade,
            transition_ms: 350,
            ..Slideshow::default()
        };
        let fade = settings.fade().expect("开启过渡就要给出完整参数");
        assert_eq!(fade.effect, Transition::Fade);
        assert_eq!(fade.duration, Duration::from_millis(350));
    }

    #[test]
    fn 未知过渡值不会让整份配置解析失败() {
        // 这是手写 serde 的唯一理由：直接 derive 的话，一个陌生的过渡名
        // 会让 `Config::load` 整体报错回退默认值，间隔和清单一起丢。
        let json = r#"{"enabled":true,"transition":"crossfade_xyz","transition_ms":300}"#;
        let settings: Slideshow = serde_json::from_str(json).expect("未知过渡值不能拖垮整份配置");
        assert_eq!(settings.transition, Transition::None, "退回「关闭」");
        assert!(settings.enabled, "其它字段要照常读出来");
        assert_eq!(settings.transition_ms, 300);
    }

    #[test]
    fn 每种过渡效果都能往返序列化() {
        // 加效果最容易漏的就是这里：新枚举值忘了写进 `from_key`，
        // 配置能存进去但读不回来，重启后静默变成「关闭」。
        for effect in Transition::ALL {
            let settings = Slideshow {
                transition: effect,
                transition_ms: 350,
                ..Slideshow::default()
            };
            let text = serde_json::to_string(&settings).expect("序列化");
            let back: Slideshow = serde_json::from_str(&text).expect("反序列化");
            assert_eq!(back.transition, effect, "配置文本：{text}");
            assert!(!effect.label().is_empty(), "每个效果都要有名字");
        }
    }

    #[test]
    fn 只有关闭给不出过渡参数() {
        // 「关闭」必须给不出 `Fade`：轮播就是靠 `Option` 决定"要不要演"。
        // 其余每一个效果都必须给得出，否则界面上选了却不生效。
        for effect in Transition::ALL {
            let settings = Slideshow {
                transition: effect,
                transition_ms: 250,
                ..Slideshow::default()
            };
            match settings.fade() {
                None => assert_eq!(effect, Transition::None, "只有「关闭」可以没有过渡"),
                Some(fade) => {
                    assert_eq!(fade.effect, effect, "效果要原样带出去");
                    assert_eq!(fade.duration, Duration::from_millis(250));
                }
            }
        }
    }

    #[test]
    fn 旧配置里的过渡名仍然认得() {
        // `slide` / `up` / `center` / `curtain` 都在遮罩方案里用过、一度删掉，
        // 现在换了实现重新支持。老配置里残留的值要直接生效，不能让用户
        // 打开程序发现自己的设置变成了「关闭」。
        for (key, expected) in [
            ("slide", Transition::Slide),
            ("up", Transition::Up),
            ("slide_up", Transition::Up),
            ("center", Transition::Center),
            ("reveal", Transition::Center),
            ("curtain", Transition::Curtain),
        ] {
            let json = format!(r#"{{"enabled":true,"transition":"{key}"}}"#);
            let settings: Slideshow = serde_json::from_str(&json).expect("旧配置要能读");
            assert_eq!(
                settings.transition,
                expected,
                "{key} 应读成 {}",
                expected.label()
            );
        }
    }

    #[test]
    fn 未知的过渡名退回关闭() {
        // 手改错一个词不能让整份配置解析失败（那会连间隔和清单一起丢），
        // 也不能偷偷换成一个"差不多的"效果（用户会以为设置被改了）。
        // `blinds` 是唯一真删掉的：十几条细纹在整屏图上像干扰纹。
        for gone in ["blinds", "crossfade_xyz", ""] {
            let json = format!(r#"{{"enabled":true,"transition":"{gone}"}}"#);
            let settings: Slideshow = serde_json::from_str(&json).expect("旧配置要能读");
            assert_eq!(settings.transition, Transition::None, "{gone} 应退回关闭");
            assert!(settings.enabled, "{gone} 不该影响其它字段");
        }
    }

    #[test]
    fn 旧配置缺过渡字段时按关闭处理() {
        // 上一版配置文件里没有这两个键，读进来必须能跑。
        let json = r#"{"enabled":false,"interval_secs":60}"#;
        let settings: Slideshow = serde_json::from_str(json).expect("旧配置要能读");
        assert_eq!(settings.transition, Transition::None);
        assert_eq!(settings.transition_ms, 500, "缺字段时用新的默认总时长");
    }
}
