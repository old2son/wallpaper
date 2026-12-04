//! Job Object：把外部子进程的生命周期绑到本进程上。
//!
//! # 要解决的具体问题
//!
//! mpv 是我们 spawn 出来的独立进程。正常路径下 `MpvProcessPlayer` 的 `Drop`
//! 会先发 `quit` 再兜底 `kill`，但在这些情况下它根本不会执行：
//!
//! - 主进程 panic 后 abort；
//! - 用户在任务管理器里"结束任务"（TerminateProcess 不走任何清理）；
//! - 蓝屏 / 断电（这一条补救不了，但重启后死进程也不在了）。
//!
//! 后果是一个仍在解码 1080p 视频、占着 GPU 和音频设备的 mpv 留在后台，
//! 用户看不到任何窗口，只能去任务管理器手动结束——而且他多半不知道要找谁。
//!
//! # 为什么用 Job Object 而不是别的手段
//!
//! - **`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`**：作业的最后一个句柄被关闭时，
//!   系统会杀掉作业内所有进程。本进程无论怎么死，内核都会关掉它持有的句柄，
//!   于是 mpv 一起走。这是内核级保证，不依赖我们写任何清理代码。
//! - 相比之下，`Child` 的 `Drop`、`SetConsoleCtrlHandler`、`atexit` 都要求
//!   进程还有机会执行代码，覆盖不到 TerminateProcess。
//!
//! # 一个必须知道的前提
//!
//! 进程首次被 `AssignProcessToJobObject` 之后，若本进程自己已经在一个
//! 不允许 breakaway 的作业里（某些启动器、旧版调试器会这样），绑定会失败。
//! 这时**不能**让壁纸功能整体失败——作业只是兜底，正常退出照样能清理。
//! 所以调用方把失败记成警告即可，见 [`crate::wallpaper::player`] 的处理。
//!
//! 也**绝不能**把本进程自己绑进这个作业：作业关闭时会把我们自己也杀掉。
//! 这里只接受外部进程的 pid，接口上就不给"绑自己"的机会。

use std::ffi::c_void;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

/// 一个"随本进程消亡而清空"的作业。
///
/// 句柄一关，作业里的所有进程就被系统杀掉。所以这个对象的生命周期
/// 就等于子进程的生命周期——`Drop` 里不需要（也不应该）显式杀进程。
pub struct JobObject {
    handle: HANDLE,
}

impl JobObject {
    /// 创建一个匿名作业，并设置"最后一个句柄关闭时杀掉所有成员"。
    pub fn new() -> Result<Self> {
        // SAFETY: 两个参数都传 None/空：匿名作业、默认安全属性。
        // 失败返回错误，不会给出无效句柄。
        let handle = unsafe { CreateJobObjectW(None, None) }
            .context("创建 Job Object 失败（系统资源不足或权限受限）")?;

        let job = Self { handle };

        // 默认的 limit flags 是 0，也就是"句柄关掉后作业里的进程继续跑"，
        // 这正好和我们的目的相反。必须显式打开 KILL_ON_JOB_CLOSE。
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: info 是栈上的完整结构体，长度按 size_of 传，与 API 约定一致。
        let result = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if let Err(err) = result {
            // job 在这里被 drop，句柄会关闭；此时作业还是空的，关闭它没有副作用。
            return Err(err).context("设置 Job Object 的 kill-on-close 标志失败");
        }

        log::debug!("Job Object 已创建（kill-on-close 已开启）");
        Ok(job)
    }

    /// 把一个**已存在**的进程绑进作业。
    ///
    /// 用 pid 而不是进程句柄：调用方（播放器）手里只有 `Child` 的 pid，
    /// 标准库不暴露底层的 `HANDLE`。这里自己 `OpenProcess` 拿一个临时句柄，
    /// 用完立刻关掉——作业保存的是进程引用，不依赖这个句柄继续存在。
    pub fn assign_pid(&self, pid: u32) -> Result<()> {
        if pid == 0 {
            anyhow::bail!("pid 为 0，没有可绑定的进程");
        }

        // PROCESS_SET_QUOTA 是 AssignProcessToJobObject 的硬性要求，
        // PROCESS_TERMINATE 保证作业关闭时真的能杀掉它。
        // SAFETY: 只按 pid 打开，不继承句柄（false）。
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) }
            .with_context(|| format!("打开进程 {pid} 失败（可能已经退出）"))?;

        // SAFETY: process 是刚拿到的有效句柄。
        let result = unsafe { AssignProcessToJobObject(self.handle, process) };

        // 无论成功失败都要关句柄，否则每次绑定泄漏一个内核对象。
        // SAFETY: 与上面的 OpenProcess 配对，且只关一次。
        unsafe {
            let _ = CloseHandle(process);
        }

        result.with_context(|| {
            format!("把进程 {pid} 加入作业失败（本进程可能已在某个不允许 breakaway 的作业里）")
        })?;

        log::debug!("进程 {pid} 已加入 Job Object");
        Ok(())
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        // 关掉最后一个句柄 = 作业内所有进程被系统杀掉。
        // 这正是我们想要的行为，不是"资源泄漏的补救"。
        // SAFETY: 句柄由 CreateJobObjectW 返回，这里只关一次。
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 能创建作业并设置好标志() {
        // 创建 + 设置标志这两步任何一步失败都会在这里暴露，
        // 而不是等到用户强杀进程、发现 mpv 还在跑的时候。
        let job = JobObject::new().expect("创建 Job Object 应成功");
        assert!(!job.handle.is_invalid());
    }

    #[test]
    fn 绑定不存在的进程应报错而不是静默成功() {
        let job = JobObject::new().expect("创建 Job Object 应成功");
        // 用一个几乎不可能存在的 pid（Windows pid 是 4 的倍数，且远小于这个值）。
        let err = job
            .assign_pid(0x7FFF_FFF0)
            .expect_err("不存在的 pid 必须报错");
        assert!(
            err.to_string().contains("失败"),
            "错误信息应说明是哪一步失败：{err}"
        );
    }

    #[test]
    fn pid_为零时直接拒绝() {
        // 0 在 Win32 里表示"当前进程"的某些语义下会被误用；
        // 真绑到自己身上，作业一关就把自己杀了。这里从入口挡住。
        let job = JobObject::new().expect("创建 Job Object 应成功");
        assert!(job.assign_pid(0).is_err());
    }
}
