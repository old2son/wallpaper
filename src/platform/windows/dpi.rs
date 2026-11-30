//! 进程 DPI 感知声明。
//!
//! 为什么单独一个模块：DPI 感知是**进程级、一次性**的设置，必须在创建任何窗口
//! （包括 egui 的窗口）之前调用。如果先创建了窗口再设，Windows 会直接拒绝，
//! 后果是所有坐标计算都基于"虚拟化后的 96 DPI"，在 125%/150% 缩放下壁纸窗口
//! 会出现尺寸不符、位置偏移。

use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// 把进程声明为 Per-Monitor V2 感知。
///
/// 选择 V2 而不是 V1 的原因：V2 才会收到 `WM_DPICHANGED` 并按显示器独立缩放，
/// V1 只有进程级统一缩放，多屏不同 DPI 时窗口会被系统拉伸模糊。
///
/// # 返回值
///
/// 设置失败通常有两种情况，都不致命，因此只记日志不中断启动：
/// - `ERROR_ACCESS_DENIED`：已被别处（如 eframe/winit 或清单文件）设置过。
/// - 系统版本过低（Win10 1703 以下）：不支持 V2，会回退到系统默认行为。
pub fn enable_per_monitor_dpi_awareness() {
    // SAFETY: 该 API 只在进程启动早期调用一次，没有并发访问，参数是 Win32 预定义常量。
    let result =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    match result {
        Ok(()) => log::info!("DPI 感知已设置为 Per-Monitor V2"),
        Err(err) => log::warn!("DPI 感知设置失败（可能已被其他组件设置）: {err}"),
    }
}
