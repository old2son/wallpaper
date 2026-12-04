//! D3D11 呈现探针：验证"GPU 呈现的内容能不能出现在桌面层里"。
//!
//! # 为什么需要这个探针
//!
//! 实测结论：把宿主窗口按微软文档挂到 `Progman` 下、Z 序插在 `DefView` 与
//! `WorkerW` 之间，**所有窗口属性都正确**（`WS_CHILD`、`GetParent`、Z 序、
//! 未被 DWM cloaked），窗口自己的 DC 里也能读回正确的像素，但屏幕上就是
//! 什么都看不到——只有壁纸。
//!
//! 这说明 24H2 的桌面层不再为子窗口提供 GDI 重定向表面，只有走 GPU 呈现
//! （DXGI swapchain / DirectComposition）的内容才会被合成。
//!
//! 这一点直接决定项目架构：如果 GPU 呈现可见，那么阶段 2 用 mpv（它就是用
//! swapchain 往 `--wid` 指定的 HWND 上呈现）是可行的；否则整个"挂桌面层"
//! 的路线在 24H2 上都不成立，必须换方案。
//!
//! 所以这个模块刻意做到最小：建 D3D11 设备 → 在宿主 HWND 上建 swapchain →
//! 循环清成纯色并 Present。不做别的，就是为了把"能不能显示"这一个问题
//! 单独隔离出来。

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

/// 在指定窗口上持续呈现一块纯色，持续 `seconds` 秒。
///
/// 返回时 swapchain 里留着最后一帧（窗口内容不会自己消失），方便调用方紧接着
/// 截图核对。
pub fn present_solid(hwnd: HWND, seconds: u64, color: [f32; 4]) -> Result<()> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut level = D3D_FEATURE_LEVEL_11_0;

    // SAFETY: 参数按 API 要求填写；adapter 传 None 表示用默认适配器。
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            // BGRA 支持是 swapchain 用 B8G8R8A8 的前提。
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
    }
    .context("D3D11CreateDevice 失败（显卡驱动或会话限制？）")?;

    let device = device.context("D3D11 设备句柄为空")?;
    let context = context.context("D3D11 立即上下文为空")?;

    // 从设备拿到 DXGI 工厂，才能建 swapchain。
    let dxgi_device: IDXGIDevice = device.cast().context("设备不支持 IDXGIDevice")?;
    // SAFETY: COM 调用。
    let adapter = unsafe { dxgi_device.GetAdapter() }.context("取 DXGI 适配器失败")?;
    let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }.context("取 DXGI 工厂失败")?;

    let (width, height) = client_size(hwnd)?;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: windows::core::BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        // FLIP 模型：24H2 的合成器只认这个模型的内容（DISCARD 走的是老的
        // 重定向路径，而那条路正是我们证实走不通的）。
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };

    // SAFETY: desc 是合法栈结构，hwnd 有效。
    let swap_chain: IDXGISwapChain1 =
        unsafe { factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) }
            .context("CreateSwapChainForHwnd 失败（该 HWND 可能不允许建 swapchain）")?;

    log::info!("D3D11 swapchain 已建立：{width}x{height}，开始呈现纯色");

    let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
    let mut frames = 0u32;
    while Instant::now() < deadline {
        // SAFETY: swapchain / device / context 都有效，且在同一线程使用。
        unsafe {
            let buffer: ID3D11Texture2D = swap_chain.GetBuffer(0).context("取后台缓冲失败")?;
            // 这个绑定里 CreateRenderTargetView 是"输出参数"风格，
            // 不像 C++ 那样直接返回指针。
            let mut view: Option<ID3D11RenderTargetView> = None;
            device
                .CreateRenderTargetView(&buffer, None, Some(&mut view))
                .context("创建渲染目标视图失败")?;
            let view = view.context("渲染目标视图为空")?;
            context.ClearRenderTargetView(&view, &color);
            // Present(1) = 与垂直同步对齐，避免空转。
            swap_chain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .context("Present 失败")?;
        }
        frames += 1;
        std::thread::sleep(Duration::from_millis(16));
    }

    log::info!("D3D11 呈现结束，共 {frames} 帧");
    Ok(())
}

/// 窗口客户区尺寸。
fn client_size(hwnd: HWND) -> Result<(u32, u32)> {
    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    unsafe { GetClientRect(hwnd, &mut rect) }.context("读取客户区失败")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        anyhow::bail!("窗口客户区为空：{width}x{height}");
    }
    Ok((width as u32, height as u32))
}
