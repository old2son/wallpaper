//! 静态图片渲染器：在宿主窗口上用自己的 DXGI swapchain + Direct2D 画图。
//!
//! # 为什么不再盖一层遮罩
//!
//! 上一版过渡是一块**顶层分层窗口**盖在 `Progman` 正上方做淡入。它盖住的是
//! "整个桌面"，所以图标跟着一起变淡；而且遮罩撤掉的那一瞬间下层还没准备好，
//! 看起来就是"切换完桌面又刷了一下"。
//!
//! 真正的壁纸层在图标**下面**（`WorkerW`），那一层只合成 DXGI swapchain 的
//! 内容（见 [`super::mount`] 的实测结论）。所以我们干脆自己在那层里画：
//! 同一个窗口、同一个 swapchain，换图时把新旧两张纹理叠在一起按不透明度混合——
//! 图标在上一层，完全不受影响；窗口自始至终不销毁，也就没有"刷新"。
//!
//! 顺带的好处：静态图不再需要 mpv 进程（少一个子进程、少一份解码器），
//! 也不再走"发命令 → 等 mpv 异步加载"那条路，换图是同步完成的。
//!
//! # 为什么用 Direct2D，不是手写 D3D11 着色器
//!
//! 要的只是"把一张图按目标矩形画上去，带一个不透明度参数"：
//! [`ID2D1DeviceContext::DrawBitmap`] 正好就是这个签名，`opacity` 参数直接
//! 做交叉溶解。手写管线还得自己编译 HLSL、建顶点缓冲和采样器状态，
//! 一倍代码换不来更多东西。D2D 是系统组件（`d2d1.dll`），零第三方依赖。
//!
//! # 交换链为什么用 flip 模型
//!
//! flip 模型的呈现由 DWM 直接合成，不需要把后备缓冲 blt 到一份共享表面，
//! 换图时也就没有额外的一次全屏拷贝。代价是后备缓冲在两张之间轮换，
//! `GetBuffer(0)` 每帧都得重新取、重新包成 D2D 目标（见
//! [`ImageView::acquire_target`]）。位图则建在**设备上下文**上
//! （`ID2D1Bitmap1`），不绑具体某张目标，因此可以跨帧复用。
//!
//! # 一个极难定位的坑：必须带 `D2D1_BITMAP_OPTIONS_CANNOT_DRAW`
//!
//! 只写 `D2D1_BITMAP_OPTIONS_TARGET` 时 `CreateBitmapFromDxgiSurface` 一律返回
//! `E_INVALIDARG`——错误信息只有"参数错误"，和传入的像素格式、DPI、选项值
//! 都无关（传 `NULL` 让 D2D 自己推断反而成功）。
//!
//! 真正的原因是交换链后备缓冲的 bind flags 只有 `D3D11_BIND_RENDER_TARGET`
//! （实测 `GetDesc().BindFlags == 0x20`），没有 `D3D11_BIND_SHADER_RESOURCE`。
//! 光写 `TARGET` 时 D2D 还要额外建一张着色器资源视图，建不出来就整个调用失败。
//! 补上 `CANNOT_DRAW` 后 D2D 只建渲染目标视图，立刻通过；这正是 D2D 在
//! properties 传 `NULL` 时自己推断出的组合（`GetOptions()` 返回 `0x3`）。

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GENERIC_READ, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateDevice, ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Image, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory2, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICFormatConverter,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW, SetWindowPos,
    CS_HREDRAW, CS_VREDRAW, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};

use crate::wallpaper::model::WallpaperFit;

/// 一帧的预算。`Present(1)` 本身会等垂直同步（约 16ms），这里只用它兜住
/// "窗口不可见 / 垂直同步被关掉"时 `Present` 立即返回的情况。
const FRAME: Duration = Duration::from_millis(16);

/// 溶解时长的上下限。
///
/// 和界面上的三档预设（0.3 / 0.5 / 0.8 秒）同一个区间：低于 100ms 人眼看到的是
/// "闪一下"，长过 1.5 秒会让人以为程序卡住。界面已经钳过一次，这里再钳一次，
/// 因为这条命令也可能来自配置文件（手改过的数值不该被直接相信）。
const MIN_FADE: Duration = Duration::from_millis(100);
const MAX_FADE: Duration = Duration::from_millis(1500);

/// 换图时的过渡效果。
///
/// 只描述"从旧图画到新图"的走法，时长由调用方另外给。放在平台层是因为它直接
/// 决定 [`ImageView`] 每帧怎么裁剪、怎么平移；配置里持久化的那个
/// [`crate::wallpaper::Transition`] 是它的名字，映射在 `wallpaper::host` 里做。
///
/// 这一版能重新做几何转场，是因为画的地方变了：上一版是"顶层分层窗口 + 整屏
/// 位图"，只能在整块图上改透明度，滑入滑出必须逐帧把可见区域写成不透明，
/// 边缘是二值硬边、看起来像 PPT。现在是在壁纸层里用 D2D 自己画，裁剪和平移
/// 都是绘制参数，边缘天然干净，桌面图标也压在上面不受影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// 交叉溶解：旧图淡出、新图淡入。
    Fade,
    /// 滑动：新图从右侧推入，旧图被同速挤出左边。
    Slide,
    /// 上滑：新图从下方推入，旧图向上退出。
    Up,
    /// 中心展开：新图从画面中心一块矩形向四周扩张，旧图留在外面。
    Reveal,
    /// 窗帘：旧图从中缝向左右两侧分开，新图一直在底下。
    Curtain,
}

/// 一帧画面怎么合成。`progress` 都是**已经缓动过**的 0..=1。
#[derive(Debug, Clone, Copy)]
enum Frame {
    /// 只画当前这张：切图完成、改契合度、给视频换片重画定格帧。
    Still,
    /// 交叉溶解。
    Fade { progress: f32 },
    /// 滑动 / 上滑，`edge` 是新图从哪一侧进来。
    Slide { progress: f32, edge: Edge },
    /// 中心矩形展开。
    Reveal { progress: f32 },
    /// 窗帘式向两侧分开。
    Curtain { progress: f32 },
}

/// 新图从哪条边推进来。
#[derive(Debug, Clone, Copy)]
enum Edge {
    /// 从右往左（水平滑动）。
    Right,
    /// 从下往上（垂直滑动）。
    Bottom,
}

impl Frame {
    /// 把"效果 + 进度"摊成具体的画法。
    fn of(effect: Effect, progress: f32) -> Self {
        match effect {
            Effect::Fade => Self::Fade { progress },
            Effect::Slide => Self::Slide {
                progress,
                edge: Edge::Right,
            },
            Effect::Up => Self::Slide {
                progress,
                edge: Edge::Bottom,
            },
            Effect::Reveal => Self::Reveal { progress },
            Effect::Curtain => Self::Curtain { progress },
        }
    }
}

/// 静态图片渲染器。
///
/// 一个宿主窗口配一个实例。实例自己带一个子窗口（[`LayerWindow`]）作为呈现面，
/// 生命周期由实例持有：实例在，图片层就在；实例一放，图片层立刻消失、露出下面
/// 的 mpv 画面。换图只换纹理，不重建任何东西。
pub struct ImageView {
    /// 字段顺序**就是释放顺序**（Rust 按声明顺序 drop），别随手调换：
    /// 位图 → 交换链 → D2D 上下文 → WIC 工厂 → D3D 上下文 → D3D 设备 → COM。
    /// 子对象一定要比它依赖的设备先走，否则 Release 的最后一步会踩到已经
    /// 拆掉的父对象（上一版按"设备在前"的直觉写，退出时稳定段错误）。
    size: (u32, u32),
    fit: WallpaperFit,
    /// 当前这张图。
    current: ID2D1Bitmap1,
    /// 正在淡出的上一张图。淡完就丢弃，之后不再参与绘制。
    previous: Option<ID2D1Bitmap1>,
    swapchain: IDXGISwapChain1,
    d2d: ID2D1DeviceContext,
    wic: IWICImagingFactory,
    _context: ID3D11DeviceContext,
    _device: ID3D11Device,
    /// COM 初始化必须在**本线程**成功过；所有 COM 对象都释放完才反初始化。
    _com: ComGuard,
    /// 我们自己的子窗口，放在**最后**：它必须比交换链活得久一点，
    /// 否则先销毁窗口、后释放交换链就会崩（见字段顺序说明）。
    /// 前缀下划线是因为它只承担生命周期，没有对外的方法要读它。
    _layer: LayerWindow,
}

impl ImageView {
    /// 在 `hwnd` 上建好渲染器并立刻画上 `path`。
    ///
    /// 返回值就绪时，图片**已经出现在屏幕上**（`Present` 同步过一次），
    /// 所以调用方可以直接认为"壁纸已生效"，不用再等首帧事件。
    pub fn new(parent: isize, path: &Path, fit: WallpaperFit) -> Result<Self> {
        if parent == 0 {
            bail!("宿主窗口句柄无效，无法建图片渲染器");
        }

        // WIC 和 D2D 都走 COM。宿主线程之前只用过 mpv，没初始化过 COM。
        let com = ComGuard::init();

        // 关键：**不往宿主窗口上画，而是画在自己的子窗口里**。
        //
        // 宿主窗口被 mpv 占着（`--wid` 直接往它呈现），我们没法在同一个窗口上
        // 再挂一条交换链。子窗口天然叠在父窗口内容之上，所以"显示我们画的东西"
        // = 这个子窗口存在，"让 mpv 露出来" = 这个子窗口消失。视频换片时的
        // 定格溶解就靠这个开关（见 [`crate::wallpaper::host`] 的 `dissolve`）。
        let layer = LayerWindow::create(parent)?;
        let size = client_size(layer.hwnd)?;
        let (device, context) = create_device()?;
        let swapchain = create_swapchain(&device, layer.hwnd, size)?;

        // SAFETY: device 是本函数刚创建的 D3D11 设备，带 BGRA 支持。
        let dxgi_device: IDXGIDevice = device.cast().context("拿不到 DXGI 设备")?;
        // SAFETY: DXGI 设备一定挂在某个适配器上，D2D 需要它来建自己的设备。
        let d2d_device =
            unsafe { D2D1CreateDevice(&dxgi_device, None) }.context("创建 Direct2D 设备失败")?;
        // SAFETY: 设备刚创建，选项只有"无"这一个合法值。
        let d2d = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
            .context("创建 Direct2D 设备上下文失败")?;

        // SAFETY: WIC 工厂是系统内置的进程内 COM 组件，不需要额外初始化参数。
        let wic: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER) }
                .context("创建 WIC 工厂失败（Windows 图像组件不可用？）")?;

        // 先解码再构造：`decode` 要借用设备上下文。
        let current = decode(&wic, &d2d, path)?;

        let view = Self {
            size,
            fit,
            current,
            previous: None,
            swapchain,
            d2d,
            wic,
            _context: context,
            _device: device,
            _com: com,
            _layer: layer,
        };

        view.present(Frame::Still)?;
        Ok(view)
    }

    /// 切换到 `path`；`fade` 为 `Some` 时在新旧两张之间演一段过渡。
    ///
    /// 顺序上先解码、再动画面：解码要几十到几百毫秒，这段时间屏幕上还是旧图，
    /// 用户不会看到空窗。解码失败时旧图原样留着，并把错误交出去。
    pub fn show(&mut self, path: &Path, fade: Option<(Effect, Duration)>) -> Result<()> {
        let next = decode(&self.wic, &self.d2d, path)?;

        // 先把上一张降级成"背景层"，再把新图设成前景。
        // 用 `mem::replace` 而不是先 take：中途不存在"没有图"的状态。
        let old = std::mem::replace(&mut self.current, next);
        match fade {
            Some((effect, duration)) => {
                self.previous = Some(old);
                self.animate(effect, duration)
            }
            None => {
                self.previous = None;
                self.present(Frame::Still)
            }
        }
    }

    /// 把**当前这张图**原样重画一帧并推到屏幕。
    ///
    /// 视频换片时用：先把正在显示的那一帧顶到最前面当"定格背景"，
    /// 再让新内容淡化进来。[`Self::show`] 不能代替它——那个需要一张磁盘上的图，
    /// 而视频帧在 mpv 手里。
    pub fn present_current(&mut self) -> Result<()> {
        self.present(Frame::Still)
    }

    /// 改契合度。图片已经在手上，直接重画一帧即可。
    pub fn set_fit(&mut self, fit: WallpaperFit) -> Result<()> {
        self.fit = fit;
        self.present(Frame::Still)
    }

    /// 当前使用的契合度。
    pub fn fit(&self) -> WallpaperFit {
        self.fit
    }

    /// 按 `effect` 把进度从 0 推到 1。
    ///
    /// 进度按"开始时刻 + 经过时间"算，不是每帧累加：累加会随 `Present` 的实际
    /// 耗时越滚越偏。缓动用 smoothstep，两端导数为 0，起手和落点都不生硬。
    ///
    /// 几何效果（滑动 / 展开 / 窗帘）同样是**每帧全量重画**，不做增量：
    /// 每帧先 `Clear` 成黑再把两张图按当前进度摆上去，所以中途某一帧慢一点
    /// 只会掉帧，不会留下一半的残影。
    fn animate(&mut self, effect: Effect, duration: Duration) -> Result<()> {
        let span = duration.clamp(MIN_FADE, MAX_FADE).as_secs_f32();
        let start = Instant::now();

        loop {
            let progress = (start.elapsed().as_secs_f32() / span).clamp(0.0, 1.0);
            self.present(Frame::of(effect, ease(progress)))?;
            if progress >= 1.0 {
                break;
            }
            // `Present(1)` 正常已经等过一次垂直同步；这里只补差额。
            let deadline = Instant::now() + FRAME;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        }

        // 演完就丢掉旧图：留着只会白占一份显存。
        self.previous = None;

        // 丢完必须**再补画一帧**，否则屏幕上停的还是循环里最后那一帧，
        // 而那一帧里旧图还在参与合成（淡化时垫在底下、几何效果时压在上面）。
        //
        // `Fill` 会把新图居中裁切铺满整屏，淡化收尾时旧图被完全盖住，所以看不出
        // 问题；但 `Fit` / `Center` 下新图是按比例缩放的，**没盖到的留白处是透明
        // 的**，透下去的就是旧图，表现为"换到下一张了，上一张还留在黑边里"。
        // 静态图之后不会再重绘，这个混合状态会一直停在那儿。
        //
        // 补这一帧时 `previous` 已经是 `None`，`Clear` 的黑色才会真正落到留白处，
        // 和 mpv 的加黑边效果一致。
        self.present(Frame::Still)
    }

    /// 画一帧并推到屏幕。
    fn present(&self, frame: Frame) -> Result<()> {
        self._layer.raise();
        let target = self.acquire_target()?;
        let color = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };

        // SAFETY: 目标、位图都由本结构持有；矩形是本函数的栈变量。
        unsafe {
            self.d2d.SetTarget(&target);
            self.d2d.BeginDraw();
            // 黑底是"适应 / 居中"留边的颜色，和 mpv 的黑边一致。
            // 几何转场期间它也是"还没被任何一张图盖住"的底色。
            self.d2d.Clear(Some(&color));
            self.draw_frame(frame);
            // 这个版本里 EndDraw 带两个可选的 tag 出参，不用就传 None。
            self.d2d
                .EndDraw(None, None)
                .context("结束绘制失败（GPU 设备是否已丢失？）")?;
            // 松手：flip 模型下 Present 之后这张缓冲会变成前台，
            // 继续把它当目标会把它钉住，下一帧就取不到新的后备缓冲。
            self.d2d.SetTarget(None::<&ID2D1Image>);
        }

        // SAFETY: swapchain 由本结构持有且有效。
        unsafe { self.swapchain.Present(1, DXGI_PRESENT(0)) }
            .ok()
            .context("把图片推到屏幕上失败（GPU 设备是否已丢失？）")
    }

    /// 按当前这一帧的走法把两张图摆上去。
    ///
    /// 必须在 `BeginDraw` 之后调用（由 [`Self::present`] 保证）。
    fn draw_frame(&self, frame: Frame) {
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);

        // 没有上一张（第一次设壁纸、视频换片后已经清掉）时，任何过渡都无从谈起：
        // 直接把当前这张画满就是正确结果。
        let Some(previous) = self.previous.as_ref() else {
            self.draw_one(&self.current, 1.0);
            return;
        };

        match frame {
            Frame::Still => self.draw_one(&self.current, 1.0),
            Frame::Fade { progress } => {
                // 落点重合时，旧图保持 1.0 就是**标准线性交叉溶解**：
                // source-over 算出来正好是 `new*α + old*(1-α)`，两边等权重交替，
                // 整体亮度不变，所以 `Fill` 下一直是"同时"的。
                //
                // 落点不重合（`Fit` / `Center` 下两张尺寸不同、各占各的中间）时，
                // 新图盖不到的地方旧图会**满强度**留着，直到最后清 `previous`
                // 才一下消失——观感就是"上一张要等下一张完全展示才肯走"。
                // 这种情形让旧图跟着 `1-α` 一起淡出，两张才是同时的。
                let previous_opacity = if self.same_rect(previous) {
                    1.0
                } else {
                    1.0 - progress
                };
                self.draw_one(previous, previous_opacity);
                self.draw_one(&self.current, progress);
            }
            Frame::Slide { progress, edge } => {
                // 两张图**一起**平移：旧图往退出的方向走，新图紧跟在它后面补位。
                // 位移量见 [`slide_offsets`]，交界始终落在同一处。
                let (old_dx, old_dy, new_dx, new_dy) =
                    slide_offsets(progress, edge, (width, height));
                self.draw_shifted(previous, old_dx, old_dy, 1.0);
                self.draw_shifted(&self.current, new_dx, new_dy, 1.0);
            }
            Frame::Reveal { progress } => {
                // 旧图先铺满，再在中心一块逐渐变大的矩形里画新图。
                // 裁剪是矩形，所以四边是干净的直线，没有"半个像素的毛边"。
                self.draw_one(previous, 1.0);
                let half_width = width * 0.5 * progress;
                let half_height = height * 0.5 * progress;
                let clip = D2D_RECT_F {
                    left: width * 0.5 - half_width,
                    top: height * 0.5 - half_height,
                    right: width * 0.5 + half_width,
                    bottom: height * 0.5 + half_height,
                };
                self.with_clip(clip, || self.draw_one(&self.current, 1.0));
            }
            Frame::Curtain { progress } => {
                // 新图一直在底下，旧图左半边往左、右半边往右分开，中缝越来越宽。
                //
                // 关键：平移的是**已经被裁成半边的**旧图，所以裁剪区必须跟着
                // 平移收窄。裁剪若是钉死在 `0..half` / `half..width`，画面里那
                // 半区就永远被旧图填满（`Fill` 下图的边界远在屏幕外，平移个十几
                // 像素根本露不出底），结果是中缝不开、新图被旧图整块盖住直到最后
                // 一帧才突然出现。收窄那 `shift` 宽的条带，正是要还给新图的缝。
                self.draw_one(&self.current, 1.0);
                let shift = width * 0.5 * progress;
                let (left_half, right_half) = curtain_clips(progress, (width, height));
                self.with_clip(left_half, || self.draw_shifted(previous, -shift, 0.0, 1.0));
                self.with_clip(right_half, || self.draw_shifted(previous, shift, 0.0, 1.0));
            }
        }
    }

    /// 取当前后备缓冲，并包成这一帧的绘制目标。
    ///
    /// flip 模型的缓冲会轮换，所以这一步**每帧都要做**；D2D 位图建在设备上，
    /// 不绑具体目标，因此不需要跟着重建。
    fn acquire_target(&self) -> Result<ID2D1Bitmap1> {
        // SAFETY: 交换链由本结构持有。
        let surface: IDXGISurface =
            unsafe { self.swapchain.GetBuffer(0) }.context("拿不到交换链的后备缓冲")?;

        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            // 96dpi：DIP 与物理像素 1:1，目标矩形可以直接按像素算。
            dpiX: 96.0,
            dpiY: 96.0,
            // `CANNOT_DRAW` 不是性能提示，是**必需**的：
            //
            // 交换链后备缓冲的 bind flags 只有 `D3D11_BIND_RENDER_TARGET`
            // （实测 `GetDesc().BindFlags == 0x20`），没有 `SHADER_RESOURCE`。
            // 只写 `TARGET` 时 D2D 还要额外建一张着色器资源视图，建不出来就
            // 整个调用返回 `E_INVALIDARG`——错误信息只说"参数错误"，和参数
            // 值毫无关系，极难定位。补上 `CANNOT_DRAW` 等于告诉 D2D
            // "这张位图不会被当成采样源"，它就只建渲染目标视图。
            //
            // 顺带说明：`TARGET | CANNOT_DRAW` 正是 D2D 在 properties 传 NULL
            // 时自己推断出的组合（`ID2D1Bitmap1::GetOptions()` 返回 0x3）。
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };

        // SAFETY: surface 来自本结构的交换链；properties 是合法栈结构。
        unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&properties))
        }
        .context("把后备缓冲包成绘制目标失败")
    }

    /// 按契合度把一张位图画到它该在的位置上。
    fn draw_one(&self, bitmap: &ID2D1Bitmap1, opacity: f32) {
        let dest = self.draw_rect(bitmap);
        self.draw_bitmap(bitmap, dest, opacity);
    }

    /// 同上，但整体平移 `(dx, dy)` 像素（滑动 / 窗帘用）。
    ///
    /// 平移到画面外的部分由 D2D 自己裁掉——目标位图就是整块后备缓冲，
    /// 绘制天然被限制在它的范围内，不需要我们再算一次可见区域。
    fn draw_shifted(&self, bitmap: &ID2D1Bitmap1, dx: f32, dy: f32, opacity: f32) {
        let mut dest = self.draw_rect(bitmap);
        dest.left += dx;
        dest.right += dx;
        dest.top += dy;
        dest.bottom += dy;
        self.draw_bitmap(bitmap, dest, opacity);
    }

    /// 真正落到 D2D 的那一步。
    fn draw_bitmap(&self, bitmap: &ID2D1Bitmap1, dest: D2D_RECT_F, opacity: f32) {
        // SAFETY: 位图由本结构持有且属于同一个设备；目标矩形是栈变量。
        unsafe {
            self.d2d.DrawBitmap(
                bitmap,
                Some(&dest),
                opacity,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                // 透视变换：设备上下文的 DrawBitmap 多这个参数，我们用不到。
                None,
            );
        }
    }

    /// 在 `rect` 范围内执行 `body`。
    ///
    /// `PushAxisAlignedClip` 用的是**设备空间**坐标（我们没设变换、DPi 也按 96
    /// 对齐，所以就是物理像素），裁剪边缘是硬的——这正是几何转场想要的：
    /// 直线边界看起来是"画面被推着走"，而不是"半透明糊了一片"。
    fn with_clip(&self, rect: D2D_RECT_F, body: impl FnOnce()) {
        // SAFETY: 裁剪区是栈变量；Push/Pop 严格配对。
        // 注意 `ID2D1DeviceContext` 这两个方法返回 `()` 而不是 `Result`——
        // 它们是纯状态压栈，不会因为参数错而失败，设备丢了也是在后面的
        // `EndDraw` 里统一报出来。
        unsafe {
            self.d2d
                .PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_ALIASED);
            body();
            self.d2d.PopAxisAlignedClip();
        }
    }

    /// 位图落在屏幕上的矩形（物理像素）。
    fn draw_rect(&self, bitmap: &ID2D1Bitmap1) -> D2D_RECT_F {
        // SAFETY: bitmap 由本结构持有，属于同一个 D2D 设备。
        let pixel = unsafe { bitmap.GetPixelSize() };
        fit_rect(
            self.fit,
            (pixel.width as f32, pixel.height as f32),
            (self.size.0 as f32, self.size.1 as f32),
        )
    }

    /// 上一张和当前这张的落点是否一致。
    ///
    /// 只有落点一致，`DrawBitmap(旧, 1.0) + DrawBitmap(新, α)` 才是数学上的
    /// 线性交叉溶解；落点不一致就退化成"新图盖旧图"，旧图没盖到的地方不会淡。
    /// 浮点误差留 0.5px，`Fill` 下两张不同尺寸的图算出来的整屏矩形会有一点点
    /// 尾差，不能直接逐位比较。
    fn same_rect(&self, previous: &ID2D1Bitmap1) -> bool {
        const EPS: f32 = 0.5;
        let old = self.draw_rect(previous);
        let new = self.draw_rect(&self.current);
        (old.left - new.left).abs() < EPS
            && (old.top - new.top).abs() < EPS
            && (old.right - new.right).abs() < EPS
            && (old.bottom - new.bottom).abs() < EPS
    }
}

/// 把线性进度压成"慢-快-慢"。
///
/// 线性不透明度的问题是收尾：一路匀速爬到 1，然后**突然停住**，肉眼能看出一个
/// 顿挫。smoothstep（`3t² - 2t³`）两端导数为 0，起手和落点都是渐进的。
/// 不用 ease-out：它起手太快，第一帧就把画面推到 30% 以上，像"啪一下亮了"。
fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 滑动 / 上滑时两张图各自的位移（像素）。
///
/// 一整屏宽度算一趟：旧图走出 `progress` 趟，新图还差 `1 - progress` 趟。
/// 两个位移加起来正好一整屏，所以两张图的交界恒在 `progress * 屏宽` 处——
/// 既不露黑缝，也不会叠在一起。
///
/// 返回 `(旧图 dx, 旧图 dy, 新图 dx, 新图 dy)`。`Fit` / `Center` 下两张图
/// 各自宽度不同，交界两侧仍可能露出底色（这是"两张图尺寸不一样"的固有结果，
/// 和位移公式无关）。
fn slide_offsets(progress: f32, edge: Edge, size: (f32, f32)) -> (f32, f32, f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    let (travel_x, travel_y) = match edge {
        Edge::Right => (size.0, 0.0),
        Edge::Bottom => (0.0, size.1),
    };
    (
        -travel_x * p,
        -travel_y * p,
        travel_x * (1.0 - p),
        travel_y * (1.0 - p),
    )
}

/// 窗帘效果的两半可见区（屏幕像素）。
///
/// 旧图的左右两半各自向外平移 `progress * 半个屏宽`，所以可见区也要同步
/// 收窄同样的宽度——中间空出来的 `2 * progress * 半屏` 就是露出新图的中缝。
/// 返回 `(左半区, 右半区)`，两者拼起来正好是中缝之外的部分。
fn curtain_clips(progress: f32, size: (f32, f32)) -> (D2D_RECT_F, D2D_RECT_F) {
    let p = progress.clamp(0.0, 1.0);
    let (width, height) = size;
    let half = width * 0.5;
    let shift = half * p;
    (
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: half - shift,
            bottom: height,
        },
        D2D_RECT_F {
            left: half + shift,
            top: 0.0,
            right: width,
            bottom: height,
        },
    )
}

/// 一张图铺到窗口上的目标矩形（DIP，96dpi 下等于像素）。
///
/// 语义必须和 [`WallpaperFit::mpv_props`] 完全对齐，否则同一个壁纸在
/// "自绘的图片"和"mpv 播的视频"之间切换时，构图会跳一下。
fn fit_rect(fit: WallpaperFit, image: (f32, f32), window: (f32, f32)) -> D2D_RECT_F {
    let (iw, ih) = image;
    let (cw, ch) = window;

    // 尺寸为 0 的位图（解码失败或畸形文件）直接给一个空矩形，画了也不可见。
    if iw <= 0.0 || ih <= 0.0 || cw <= 0.0 || ch <= 0.0 {
        return D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        };
    }

    let (dw, dh) = match fit {
        // 等比放大到**铺满**再裁：取两个方向里更大的缩放比，超出部分由
        // 渲染目标自身的裁剪边界去掉（不需要手工算裁剪矩形）。
        WallpaperFit::Fill => {
            let scale = (cw / iw).max(ch / ih);
            (iw * scale, ih * scale)
        }
        // 等比缩小到**装下**：留黑边。
        WallpaperFit::Fit => {
            let scale = (cw / iw).min(ch / ih);
            (iw * scale, ih * scale)
        }
        // 不保持比例，直接拉满。
        WallpaperFit::Stretch => (cw, ch),
        // 原始像素，居中。
        WallpaperFit::Center => (iw, ih),
    };

    // 居中：四个方向对称。`Fill` 时 dw/dh 可能大于窗口，居中的结果就是
    // 上下或左右各溢出一半，和 panscan 的行为一致。
    let left = (cw - dw) / 2.0;
    let top = (ch - dh) / 2.0;

    D2D_RECT_F {
        left,
        top,
        right: left + dw,
        bottom: top + dh,
    }
}

/// 解码 `path` 成一张 D2D 位图。
///
/// 统一先转 `32bppPBGRA`（预乘 alpha）：D2D 默认就吃这个格式，省一次隐式转换。
/// 不做缩放/裁剪——契合度是在绘制时用目标矩形表达的，这样改契合度
/// 不需要重新解码。
fn decode(
    wic: &IWICImagingFactory,
    target: &ID2D1DeviceContext,
    path: &Path,
) -> Result<ID2D1Bitmap1> {
    if !path.is_file() {
        bail!("图片文件不存在：{}", path.display());
    }

    let wide = HSTRING::from(path.to_string_lossy().as_ref());
    // SAFETY: 文件名由 HSTRING 保证 NUL 结尾；只读打开；元数据随解码一起缓存。
    let decoder = unsafe {
        wic.CreateDecoderFromFilename(&wide, None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)
    }
    .with_context(|| format!("打不开这张图片：{}", path.display()))?;

    // SAFETY: 第 0 帧就是图片本身（动图被归到视频类，不会走到这里）。
    let frame = unsafe { decoder.GetFrame(0) }.context("图片里没有可读的帧")?;

    let converter: IWICFormatConverter =
        unsafe { wic.CreateFormatConverter() }.context("创建格式转换器失败")?;
    // SAFETY: 目标格式是静态 GUID；不指定调色板，用默认调色板类型。
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .context("图片像素格式转换失败（可能是 CMYK 或带异常色彩空间的图）")?;

    // 显式转成基接口：让"交给 D2D 的到底是哪个对象"在代码里看得见。
    let source: IWICBitmapSource = converter.cast()?;

    // SAFETY: 转换器已初始化完成，D2D 会在内部把它拷成设备位图。
    unsafe { target.CreateBitmapFromWicBitmap(&source, None) }
        .with_context(|| format!("把图片交给 Direct2D 失败：{}", path.display()))
}

/// 窗口客户区尺寸（物理像素）。
fn client_size(hwnd: isize) -> Result<(u32, u32)> {
    let mut rect = RECT::default();
    // SAFETY: hwnd 由宿主线程刚创建，rect 是本函数栈变量。
    unsafe { GetClientRect(HWND(hwnd as *mut core::ffi::c_void), &mut rect) }
        .context("读不到宿主窗口的客户区尺寸")?;
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width == 0 || height == 0 {
        bail!("宿主窗口客户区尺寸为 0（{width}x{height}）");
    }
    Ok((width, height))
}

/// 建 D3D11 设备，优先硬件，失败退 WARP（软件光栅）。
fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut last = None;
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut context = None;
        // SAFETY: 所有 out 参数都指向本函数栈上的 Option。
        let result = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };

        if let (Some(device), Some(context)) = (device, context) {
            if result.is_ok() {
                return Ok((device, context));
            }
        }

        // WARP 都起不来才是真的没有可用图形栈，把最后一次错误带出去。
        last = Some(match result {
            Err(err) => format!("{err}"),
            Ok(()) => "设备或上下文为空".to_string(),
        });
    }

    bail!(
        "创建 D3D11 设备失败（硬件和软件光栅都不可用）：{}",
        last.unwrap_or_else(|| "未知原因".to_string())
    )
}

/// 为窗口建交换链。
///
/// 必须是 flip 模型：blt 模型的 `Present` 在壁纸层里会被静默丢弃
/// （见模块文档的实测结论）。
fn create_swapchain(
    device: &ID3D11Device,
    hwnd: isize,
    size: (u32, u32),
) -> Result<IDXGISwapChain1> {
    let dxgi_device: IDXGIDevice = device.cast().context("拿不到 DXGI 设备")?;
    // SAFETY: DXGI 设备一定挂在某个适配器上。
    let adapter = unsafe { dxgi_device.GetAdapter() }.context("拿不到显卡适配器")?;
    // SAFETY: 适配器的父对象就是 DXGI 工厂。
    let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }.context("拿不到 DXGI 工厂")?;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: size.0,
        Height: size.1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        // 不支持立体 3D：壁纸用不到，开着反而会限制驱动选择。
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        // 桌面层不需要 DWM 做 alpha 混合：我们是不透明画面。
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };

    // SAFETY: hwnd 是本进程的宿主窗口；desc 是合法栈结构。
    unsafe {
        factory.CreateSwapChainForHwnd(
            device,
            HWND(hwnd as *mut core::ffi::c_void),
            &desc,
            None,
            None,
        )
    }
    .context("给宿主窗口建交换链失败（窗口是否已被 mpv 占用？）")
}

/// 我们自己的呈现子窗口。
///
/// 存在的唯一理由是**"两个渲染器不能共用同一个 HWND"**：mpv 用 `--wid` 直接
/// 往宿主窗口呈现，我们的交换链就没地方挂了。给它一个子窗口之后两边各画各的，
/// 靠 z 序决定谁露出来——这也正是视频换片时能做定格溶解的前提。
///
/// 窗口类在这里现注册一次（进程内一次，重复注册当成功），wndproc 直接用
/// `DefWindowProcW`：这一层不接受任何输入，也不需要处理任何消息，只是一个
/// 用来呈现的表面。
struct LayerWindow {
    hwnd: isize,
}

impl LayerWindow {
    fn create(parent: isize) -> Result<Self> {
        static CLASS: std::sync::Once = std::sync::Once::new();
        // SAFETY: 注册窗口类是进程级操作，重复注册只会返回 0，这里只做一次。
        CLASS.call_once(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(layer_proc),
                hInstance: instance.into(),
                // 没有背景刷：这一层的像素全部由交换链提供，让系统再刷一遍
                // 只会平白多一次全屏填充。
                hbrBackground: HBRUSH::default(),
                lpszClassName: PCWSTR::from_raw(LAYER_CLASS.as_ptr()),
                ..Default::default()
            };
            // 失败一般是"已经注册过"，不影响后面创建窗口。
            let _ = RegisterClassW(&class);
        });

        let parent = HWND(parent as *mut core::ffi::c_void);
        // SAFETY: parent 是本进程的宿主窗口；类名是上面注册过的静态宽字符串。
        let child = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR::from_raw(LAYER_CLASS.as_ptr()),
                PCWSTR::from_raw(LAYER_TITLE.as_ptr()),
                // WS_CHILD | WS_VISIBLE：一创建就盖在父窗口内容之上。
                WINDOW_STYLE(0x5000_0000),
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                None,
                None,
            )
        }
        .context("创建图片层子窗口失败")?;

        let layer = Self {
            hwnd: child.0 as isize,
        };
        layer.fit_to_parent(parent)?;
        Ok(layer)
    }

    /// 重新抬到兄弟窗口最上层。
    ///
    /// 我们只在换片时才建这一层，而 mpv 换文件的过程中有可能重建自己的窗口
    /// （不同版本行为不同）。每次呈现前抬一次，就等于"谁后建谁在上面"这条
    /// 规则不再影响我们——代价只是一次 `SetWindowPos`。
    fn raise(&self) {
        // SAFETY: hwnd 是本次创建且仍然有效的子窗口。
        unsafe {
            let _ = SetWindowPos(
                HWND(self.hwnd as *mut core::ffi::c_void),
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// 拉满父窗口的客户区，并确保自己在兄弟窗口里排最上面。
    ///
    /// 位置/尺寸一起给，不用 `ShowWindow`：`SWP_SHOWWINDOW` 顺带保证可见，
    /// 免得"创建时可见、SetWindowPos 之后又被搞没了"这种来回。
    fn fit_to_parent(&self, parent: HWND) -> Result<()> {
        let (width, height) = client_size(parent.0 as isize)?;
        // SAFETY: hwnd/parent 都有效；尺寸取自父窗口客户区。
        unsafe {
            SetWindowPos(
                HWND(self.hwnd as *mut core::ffi::c_void),
                Some(HWND_TOP),
                0,
                0,
                width as i32,
                height as i32,
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE,
            )
        }
        .context("调整图片层尺寸失败")
    }
}

impl Drop for LayerWindow {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            // SAFETY: hwnd 是本进程创建的窗口，且只销毁一次。
            unsafe {
                let _ = DestroyWindow(HWND(self.hwnd as *mut core::ffi::c_void));
            }
            self.hwnd = 0;
        }
    }
}

/// 图片层的窗口过程：全部转交给 `DefWindowProcW`。
///
/// 单独写一层是因为 `WNDCLASSW.lpfnWndProc` 要的是 `extern "system"` 函数指针，
/// 而 windows-rs 导出的 `DefWindowProcW` 是普通 Rust 函数，签名对不上。
unsafe extern "system" fn layer_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 参数由系统传入，原样转交。
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// 窗口类名。带前缀是为了在 `probe` 的窗口枚举里一眼能认出是自己。
const LAYER_CLASS: [u16; 30] = utf16("TestWallpaperImageLayer\0");
const LAYER_TITLE: [u16; 17] = utf16("TestWallpaperImg\0");

/// 把字符串字面量转成定长 UTF-16 数组（编译期完成，不需要额外分配）。
const fn utf16<const N: usize>(text: &str) -> [u16; N] {
    let bytes = text.as_bytes();
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() && i < N {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

/// 线程级 COM 初始化，`Drop` 时配对反初始化。
///
/// 只有 `CoInitializeEx` **成功**（含 `S_FALSE`，表示本线程已经初始化过）
/// 才允许反初始化：返回 `RPC_E_CHANGED_MODE` 说明线程已经在别的套间里，
/// 那时多调一次 `CoUninitialize` 会把别人的引用计数减坏。
struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn init() -> Self {
        // SAFETY: 只影响本线程的 COM 套间状态。
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: 与上面的 `CoInitializeEx` 严格配对，且只在成功时调用。
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 浮点比较：目标矩形的四个边。
    fn rect(fit: WallpaperFit, image: (f32, f32), window: (f32, f32)) -> (f32, f32, f32, f32) {
        let dest = fit_rect(fit, image, window);
        (dest.left, dest.top, dest.right, dest.bottom)
    }

    #[test]
    fn 填充按较大比例放大并居中() {
        // 1920x1080 的图放进 1000x1000 的窗口：高度对齐，宽度溢出。
        let (left, top, right, bottom) =
            rect(WallpaperFit::Fill, (1920.0, 1080.0), (1000.0, 1000.0));
        let scale = 1000.0 / 1080.0;
        assert!(
            (right - left - 1920.0 * scale).abs() < 0.01,
            "宽度应等比溢出"
        );
        assert!((bottom - top - 1000.0).abs() < 0.01, "高度应正好等于窗口");
        assert!(left < 0.0, "溢出部分左右各一半：left 应为负");
        // 居中意味着四条边到窗口边界的距离相等：left + right 正好是窗口宽度。
        assert!((left + right - 1000.0).abs() < 0.01, "水平居中");
        assert!((top + bottom - 1000.0).abs() < 0.01, "垂直居中");
    }

    #[test]
    fn 适应按较小比例缩小并留黑边() {
        let (left, top, right, bottom) =
            rect(WallpaperFit::Fit, (1920.0, 1080.0), (1000.0, 1000.0));
        let scale = 1000.0 / 1920.0;
        assert!((right - left - 1000.0).abs() < 0.01, "宽度应正好等于窗口");
        assert!(
            (bottom - top - 1080.0 * scale).abs() < 0.01,
            "高度应等比缩小"
        );
        assert!(top > 0.0, "上下应留黑边");
        assert!((top + bottom - 1000.0).abs() < 0.01, "垂直居中");
    }

    #[test]
    fn 拉伸正好铺满窗口() {
        assert_eq!(
            rect(WallpaperFit::Stretch, (1920.0, 1080.0), (1000.0, 700.0)),
            (0.0, 0.0, 1000.0, 700.0)
        );
    }

    #[test]
    fn 居中保持原始像素() {
        let (left, top, right, bottom) =
            rect(WallpaperFit::Center, (400.0, 300.0), (1000.0, 700.0));
        assert_eq!((right - left, bottom - top), (400.0, 300.0), "不该缩放");
        assert_eq!((left, top), (300.0, 200.0), "应居中");
    }

    #[test]
    fn 退化尺寸不会算出非法矩形() {
        // 0 尺寸位图（畸形文件）如果按比例算会得到 NaN / inf，D2D 会拒绝绘制。
        for fit in WallpaperFit::ALL {
            let dest = fit_rect(fit, (0.0, 0.0), (100.0, 100.0));
            assert_eq!(
                (dest.left, dest.top, dest.right, dest.bottom),
                (0.0, 0.0, 0.0, 0.0)
            );
        }
    }

    #[test]
    fn 缓动两端停稳且单调() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        assert_eq!(ease(-1.0), 0.0, "越界输入不该产生越界不透明度");
        assert_eq!(ease(2.0), 1.0);

        let mut previous = 0.0;
        for step in 0..=100 {
            let value = ease(step as f32 / 100.0);
            assert!(value >= previous, "在 {step}% 处回头了");
            previous = value;
        }
        assert!(ease(0.25) < 0.25, "起手要慢");
    }

    #[test]
    fn 滑动时新旧两张同步位移且交界不露缝() {
        let size = (1000.0, 700.0);
        for step in 0..=100 {
            let progress = step as f32 / 100.0;
            let (old_dx, old_dy, new_dx, new_dy) = slide_offsets(progress, Edge::Right, size);

            // 旧图整体向左（不移出画面外就是没动），新图在右侧待命。
            assert!(old_dx <= 0.0 && new_dx >= 0.0, "在 {progress} 处方向反了");
            assert_eq!(old_dy, 0.0, "水平滑动不该有纵向位移");
            assert_eq!(new_dy, 0.0);

            // 旧图右边界 = 屏宽 + 位移；新图左边界 = 新图位移。两者必须重合。
            assert!(
                (size.0 + old_dx - new_dx).abs() < 0.01,
                "在 {progress} 处露缝或重叠：旧图右边界 {}，新图左边界 {}",
                size.0 + old_dx,
                new_dx
            );
        }

        // 起点：旧图原位、新图整张在右侧屏外。终点反过来。
        let start = slide_offsets(0.0, Edge::Right, size);
        assert_eq!((start.0, start.2), (0.0, 1000.0));
        let end = slide_offsets(1.0, Edge::Right, size);
        assert_eq!((end.0, end.2), (-1000.0, 0.0));
    }

    #[test]
    fn 上滑时两张沿纵向同步位移() {
        let size = (1000.0, 700.0);
        for step in 0..=100 {
            let progress = step as f32 / 100.0;
            let (old_dx, old_dy, new_dx, new_dy) = slide_offsets(progress, Edge::Bottom, size);

            assert_eq!((old_dx, new_dx), (0.0, 0.0), "垂直滑动不该有横向位移");
            assert!(old_dy <= 0.0 && new_dy >= 0.0, "在 {progress} 处方向反了");
            assert!(
                (size.1 + old_dy - new_dy).abs() < 0.01,
                "在 {progress} 处露缝或重叠"
            );
        }
    }

    #[test]
    fn 滑动位移越界进度会被夹住() {
        let size = (1000.0, 700.0);
        assert_eq!(
            slide_offsets(-0.5, Edge::Right, size),
            slide_offsets(0.0, Edge::Right, size)
        );
        assert_eq!(
            slide_offsets(1.5, Edge::Right, size),
            slide_offsets(1.0, Edge::Right, size)
        );
    }

    #[test]
    fn 窗帘中缝随进度张开且两半拼满剩余区域() {
        let size = (1000.0, 700.0);
        for step in 0..=100 {
            let progress = step as f32 / 100.0;
            let (left, right) = curtain_clips(progress, size);
            let seam = right.left - left.right;
            assert!(
                (seam - size.0 * progress).abs() < 0.01,
                "在 {progress} 处中缝宽度应为 {}，实际 {seam}",
                size.0 * progress
            );
            // 中缝以外必须被旧图铺满，不能留第二道缝。
            assert_eq!(left.left, 0.0);
            assert_eq!(right.right, size.0);
            assert_eq!((left.top, left.bottom), (0.0, 700.0));
            assert_eq!((right.top, right.bottom), (0.0, 700.0));
        }
    }

    #[test]
    fn 窗帘起手铺满收尾全空() {
        let size = (1000.0, 700.0);
        let (left, right) = curtain_clips(0.0, size);
        assert_eq!((left.right, right.left), (500.0, 500.0), "起手没有中缝");
        let (left, right) = curtain_clips(1.0, size);
        assert_eq!((left.right, right.left), (0.0, 1000.0), "收尾旧图全退场");
    }
}
