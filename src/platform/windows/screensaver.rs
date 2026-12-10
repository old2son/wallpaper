//! 屏保需要的那点系统交互：光标与"用户回来了"的判定。
//!
//! 屏保的定义只有两条：全屏显示内容，**任何输入都立刻退出**。全屏窗口和播放
//! 都在别的模块里，这里只解决后者。
//!
//! # 为什么轮询，而不是装钩子
//!
//! `WH_MOUSE_LL` / `WH_KEYBOARD_LL` 低级钩子更"实时"，但它们会拖慢**全系统**
//! 的输入处理：钩子回调必须在 30ms 内返回，否则系统会悄悄把它摘掉。屏保完全
//! 不需要毫秒级响应——100ms 一次的轮询已经比人眼察觉更快，而且没有全局副作用。
//!
//! 轮询用的两个接口都**不受焦点限制**：`GetCursorPos` 读的是全局光标位置，
//! `GetAsyncKeyState` 读的是全局按键状态。屏保窗口故意不抢焦点（抢焦点会打断
//! 用户正在做的事），所以这一点是必需的。
//!
//! # 为什么要有"热身期"
//!
//! 进入屏保这一瞬间，鼠标可能正在移动（系统刚把屏保拉起来，指针还没停稳），
//! 键盘也可能有按住的修饰键。若立刻开始判定，屏保会"刚出现就退出"。
//! 前面 400ms 一律不判定，之后再进入正常逻辑。

use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, ShowCursor};

/// 认定"用户动了鼠标"的位移阈值（像素）。
///
/// 取 2：高 DPI 下指针的抖动通常不超过 1 像素，而人的手几乎不可能只移动 1 像素。
/// 系统自带的屏保也是这个量级。
pub const DEFAULT_TOLERANCE: i32 = 2;

/// 进入屏保后的热身时长，这段时间内不判定任何输入。
const ARM_DELAY: Duration = Duration::from_millis(400);

/// 输入监视器。
///
/// 记录进入屏保时的光标位置，之后每次 [`Self::poll`] 判断"鼠标有没有挪开、
/// 有没有键被按下"。
pub struct InputWatch {
    origin: POINT,
    tolerance: i32,
    armed_at: Instant,
}

impl InputWatch {
    /// 记下当前光标位置，开始监视。
    pub fn new(tolerance: i32) -> Self {
        Self {
            origin: cursor_position().unwrap_or_default(),
            tolerance: tolerance.max(1),
            armed_at: Instant::now(),
        }
    }

    /// 用户有输入了吗？
    ///
    /// 返回 `true` 表示屏保应该退出。
    pub fn poll(&mut self) -> bool {
        if self.armed_at.elapsed() < ARM_DELAY {
            return false;
        }

        if let Some(point) = cursor_position() {
            if (point.x - self.origin.x).abs() > self.tolerance
                || (point.y - self.origin.y).abs() > self.tolerance
            {
                return true;
            }
            // 光标没动但起点读不到（`new` 里失败了）：这里顺手补记一次，
            // 否则会一直拿 (0,0) 当基准，鼠标只要不在左上角就立刻"退出"。
            if self.origin.x == 0 && self.origin.y == 0 && (point.x != 0 || point.y != 0) {
                self.origin = point;
            }
        }

        any_key_down()
    }
}

/// 隐藏光标。
///
/// `ShowCursor` 维护的是一个**计数器**，每次调用 ±1，只有计数小于 0 时指针
/// 才真正隐藏。系统或别的组件可能把计数抬到正数，所以这里循环到"确实隐藏"
/// 为止，而不是只调一次就假定成功。
pub fn hide_cursor() {
    // SAFETY: ShowCursor 没有前置条件，只改本线程的显示计数。
    unsafe { while ShowCursor(false) >= 0 {} }
}

/// 恢复光标显示，和 [`hide_cursor`] 对称。
pub fn restore_cursor() {
    // SAFETY: 同上。
    unsafe { while ShowCursor(true) < 0 {} }
}

/// 当前光标位置（屏幕物理像素）。
fn cursor_position() -> Option<POINT> {
    let mut point = POINT::default();
    // SAFETY: point 是本函数的栈变量，指针有效。
    unsafe { GetCursorPos(&mut point) }.ok().map(|_| point)
}

/// 是否有任意键（含鼠标左右键）处于按下状态。
///
/// 遍历的是虚拟键码的完整区间：`0x01` 是鼠标左键，`0x08` 是退格，`0x1B` 是
/// 转义，`0x5B/0x5C` 是 Win 键……屏保的语义是"碰一下就走"，不做例外。
///
/// 256 次 `GetAsyncKeyState` 是用户态的轻量调用，实测每轮不到 50 微秒，
/// 按 100ms 轮询一次完全无感。
fn any_key_down() -> bool {
    (0x01..=0xFE).any(|key| {
        // SAFETY: 纯查询，没有前置条件。
        unsafe { GetAsyncKeyState(key) as u16 & 0x8000 != 0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 阈值至少是一像素() {
        // 容差为 0 会让"指针完全不动但系统抖了一下"也判成输入，
        // 屏保会变得一碰就退。构造时钳到 1 以上。
        let watch = InputWatch::new(0);
        assert_eq!(watch.tolerance, 1);
    }

    #[test]
    fn 热身期内不判定退出() {
        // 刚构造的监视器一定在热身期内——不管鼠标此刻在哪。
        let mut watch = InputWatch::new(2);
        assert!(!watch.poll());
    }
}
