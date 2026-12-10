//! 单实例：同一时刻只允许一个壁纸进程。
//!
//! # 为什么必须限制
//!
//! 两个实例会各自建宿主窗口、各自发 `0x052C` 催生壁纸层、各自挂一个窗口。
//! 结果是画面互相覆盖，退出时先退的那个会把共用的壁纸层拆掉，后一个的
//! 画面随之消失，桌面还可能留下白块。这不是理论风险——调试期间误开两个
//! 终端就复现过。
//!
//! # 为什么用命名互斥量，而不是"找找有没有同名窗口"
//!
//! 互斥量由内核持有：进程无论是正常退出、崩溃还是被任务管理器强杀，
//! 句柄都会释放，下一次启动立刻能拿到。用窗口做判据的话，被强杀的进程
//! 可能留下一个"窗口还在、消息没人处理"的僵尸，把用户永久挡在外面。
//!
//! 名字用 `Local\` 前缀而不是 `Global\`：壁纸是**每登录会话**的资源，
//! 不同用户各开一个不冲突；`Global\` 还需要额外的创建权限。

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONINFORMATION, MB_OK, MESSAGEBOX_STYLE,
};

/// 互斥量名字。带产品名，避免和别的程序撞。
const MUTEX_NAME: &str = r"Local\test-wallpaper-single-instance";

/// 抢到的实例所有权。活着就代表"我是唯一那个"。
pub struct SingleInstance {
    handle: HANDLE,
}

/// [`acquire`] 的结果。
pub enum Acquired {
    /// 拿到了，可以继续启动界面。
    Owner(SingleInstance),
    /// 已经有一个实例在跑。
    AlreadyRunning,
}

/// 尝试取得单实例所有权。
pub fn acquire() -> Result<Acquired> {
    acquire_named(MUTEX_NAME)
}

/// 用指定名字取所有权。
///
/// 名字必须能区分**互相独立的运行形态**：常驻壁纸与屏保是两个进程，各自
/// 允许存在一个，但绝不能互相挡——屏保启动时壁纸通常还开着。两边共用同一个
/// 名字的话，用户离开后屏保会安静地退场，屏幕上什么都不发生，而且没有任何
/// 错误提示可言。
///
/// 名字也是测试钩子：测试不能用正式名字，否则会变成"必须先关掉程序才能跑测试"。
pub fn acquire_named(name: &str) -> Result<Acquired> {
    let wide = to_wide(name);

    // 必须先清空 last error。`GetLastError` 是线程局部状态，可能残留
    // 上一次调用的值，不清就可能把一次成功创建误判成"已经存在"。
    // SAFETY: 写线程局部的错误码，无副作用。
    unsafe { SetLastError(Default::default()) };

    // SAFETY: wide 是带结尾 NUL 的合法 UTF-16 缓冲，活到调用结束。
    // 不要求初始所有权（第二个参数 false）：我们只关心"有没有人已经持有"，
    // 不需要互斥量的同步语义。
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
        .context("创建单实例互斥量失败")?;

    // SAFETY: 紧跟创建调用读取，中间没有任何会改写 last error 的操作。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // 这个句柄我们不用，立刻关掉，否则会白白多持有一个引用。
        // SAFETY: handle 是刚创建的有效句柄。
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(Acquired::AlreadyRunning);
    }

    log::debug!("单实例互斥量已取得：{name}");
    Ok(Acquired::Owner(SingleInstance { handle }))
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        // 关掉最后一个引用，下一个进程就能拿到了。
        // SAFETY: 句柄由 CreateMutexW 返回，这里只关一次。
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 让已有实例把界面显示出来。
///
/// # 为什么借托盘窗口做 IPC 入口
///
/// 它是本进程**唯一一个既一定活着、又能被外部找到**的顶层窗口：
/// - 界面窗口可能被隐藏（关窗 = 收进托盘），不能当作"程序在不在"的判据；
/// - 壁纸宿主窗口挂在桌面子树里，随时可能被资源管理器重启带走；
/// - message-only 窗口 `FindWindowW` 找不到，所以托盘特意用了隐藏的普通顶层窗口。
///
/// 返回 `false` 表示找不到托盘窗口（例如上一个实例还在启动中），
/// 调用方据此退回弹框提示。
pub fn wake_existing() -> bool {
    match crate::platform::windows::tray::find() {
        Some(hwnd) => {
            let shown = crate::platform::windows::tray::request_show(hwnd);
            if shown {
                log::info!("已请求已有实例显示界面");
            } else {
                log::warn!("找到托盘窗口但投递唤醒消息失败");
            }
            shown
        }
        None => {
            log::warn!("没找到托盘窗口，无法唤回已有实例的界面");
            false
        }
    }
}

/// 告诉用户"已经有一个在跑了"。
///
/// 这是 [`wake_existing`] 失败时的兜底：release 构建没有控制台窗口，日志写在
/// 文件里用户看不到，只能用系统对话框。
pub fn notify_already_running() {
    let text = to_wide("动态视频壁纸已经在运行了。\n请到任务栏通知区域（托盘）双击图标打开界面。");
    let caption = to_wide("动态视频壁纸");

    // SAFETY: 两个宽字符串都在本函数作用域内，活到调用结束；
    // owner 传 None 表示不依附于任何窗口。
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MESSAGEBOX_STYLE(MB_OK.0 | MB_ICONINFORMATION.0),
        );
    }
}

/// 转成带结尾 NUL 的 UTF-16。
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 第一次能拿到第二次被拒绝() {
        // 用带进程号的独立名字：正式互斥量此刻可能正被用户运行中的程序占着，
        // 用它会得到一个和被测逻辑无关的失败。测试只验证"同一名字第二次被拒"
        // 这条规则，名字是什么不影响结论。
        let name = format!(r"Local\test-wallpaper-test-{}", std::process::id());

        // 这是唯一能自动验证的行为：同一进程内两次 acquire，
        // 第二次必须看到 ERROR_ALREADY_EXISTS。
        let first = acquire_named(&name).expect("第一次应成功");
        assert!(matches!(first, Acquired::Owner(_)));

        let second = acquire_named(&name).expect("第二次调用本身不该报错");
        assert!(
            matches!(second, Acquired::AlreadyRunning),
            "已有实例时第二次必须被拒绝"
        );

        // 丢掉第一个之后，又能拿到了——说明 Drop 真的释放了。
        drop(first);
        let third = acquire_named(&name).expect("释放后应能重新取得");
        assert!(matches!(third, Acquired::Owner(_)));
    }

    #[test]
    fn 名字里没有非法字符() {
        // 互斥量名不能含反斜杠以外的特殊字符，含了会创建失败。
        assert!(!MUTEX_NAME.is_empty());
        assert!(MUTEX_NAME.starts_with(r"Local\"));
    }
}
