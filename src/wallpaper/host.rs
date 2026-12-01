//! 壁纸宿主线程。
//!
//! 把 [`HostWindow`] 包成一个「后台常驻、主线程可控」的对象。
//!
//! # 为什么需要这一层
//!
//! 窗口必须由创建它的线程处理消息，而主线程被 `eframe` 占了。所以只能：
//!
//! ```text
//! 主线程（eframe 界面）
//!    │  start(config)
//!    ├──────────────► 宿主线程
//!    │                  创建窗口 → 回传 HWND → 跑消息循环（阻塞）
//!    │◄─────────────────┘ 就绪握手
//!    │
//!    │  这里主线程可以做别的事（跑界面、切壁纸）
//!    │
//!    │  request_close()
//!    ├──────────────► PostMessage(WM_CLOSE)
//!    │                  → DestroyWindow → WM_DESTROY → PostQuitMessage
//!    │                  消息循环返回，线程退出
//!    │
//!    └─ join() 等线程收尾
//! ```
//!
//! # 启动握手为什么必要
//!
//! 线程 `spawn` 只是把闭包排进调度队列，函数返回时窗口**还没建**。
//! 如果这时主线程就去用 `HWND`，拿到的是 0。所以这里用 channel 做一次性握手：
//! 线程建完窗口再回传句柄，主线程阻塞等到它（带超时，防止线程卡死时永久阻塞）。

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::platform::windows::window::{self, HostInfo, HostWindow, WindowConfig};

/// 等待宿主线程报告窗口就绪的上限。
///
/// 创建窗口是本地操作，正常情况下是毫秒级。给 5 秒是留足首次创建
/// （要加载 user32、注册窗口类）的余量；真超时了说明出了问题，应该报错而不是干等。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 宿主窗口 + 它所在的线程。
pub struct WallpaperHost {
    info: HostInfo,
    thread: Option<JoinHandle<Result<i32>>>,
}

impl WallpaperHost {
    /// 启动宿主线程并等窗口就绪。
    ///
    /// 返回时窗口已经显示在屏幕上，`info()` 里的句柄可以直接用。
    pub fn start(config: WindowConfig) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<HostInfo, String>>();

        let thread = thread::Builder::new()
            .name("wallpaper-host".to_string())
            .spawn(move || -> Result<i32> {
                // 窗口对象的生命周期完全在这个线程内：
                // 创建 → 使用 → 销毁都在同一线程，不跨线程传递（HWND 不是 Send）。
                let host = match HostWindow::create(&config) {
                    Ok(host) => host,
                    Err(err) => {
                        // 创建失败也要通知主线程，否则主线程会一直等到超时，
                        // 报出"超时"这种误导性的错误。
                        let _ = ready_tx.send(Err(format!("{err:#}")));
                        return Err(err);
                    }
                };

                let _ = ready_tx.send(Ok(host.info()));

                // 阻塞在这里，直到窗口被销毁（WM_QUIT）。
                host.run_message_loop()
            })
            .context("创建壁纸宿主线程失败")?;

        let info = match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(info)) => info,
            Ok(Err(message)) => bail!("宿主窗口创建失败：{message}"),
            Err(RecvTimeoutError::Timeout) => bail!(
                "宿主窗口在 {} 秒内没有就绪，宿主线程可能卡在建窗口这一步",
                STARTUP_TIMEOUT.as_secs()
            ),
            // 通道断开 = 线程在报告结果之前就结束了（panic 或提前 return）。
            Err(RecvTimeoutError::Disconnected) => {
                bail!("宿主线程在报告窗口句柄之前就退出了")
            }
        };

        Ok(Self {
            info,
            thread: Some(thread),
        })
    }

    /// 窗口的静态信息（句柄、位置、尺寸、DPI、样式）。
    pub fn info(&self) -> HostInfo {
        self.info
    }

    /// 请求关闭窗口，但不等待线程退出。
    ///
    /// 可以在任意线程调用。真正的销毁发生在宿主线程的消息循环里。
    pub fn request_close(&self) {
        window::request_close(self.info.hwnd);
    }

    /// 等宿主线程**自然**结束（用户点击关闭、按 ESC、或自动关闭定时器触发），
    /// 返回消息循环的退出码。
    ///
    /// 注意这不会主动关窗口——如果窗口设了不限时且没人去关，这里会一直阻塞。
    pub fn join(mut self) -> Result<i32> {
        self.join_thread()
    }

    /// 主动关掉窗口，再等线程退出。
    pub fn close(mut self) -> Result<i32> {
        self.request_close();
        self.join_thread()
    }

    /// 取出线程句柄并 join，内部用。
    fn join_thread(&mut self) -> Result<i32> {
        let Some(handle) = self.thread.take() else {
            return Ok(0);
        };
        match handle.join() {
            Ok(result) => result,
            Err(_) => bail!("宿主线程 panic 了"),
        }
    }
}

impl Drop for WallpaperHost {
    fn drop(&mut self) {
        // 如果调用方没有显式 wait() 就丢弃了这个对象，必须确保线程被收掉：
        // 否则会留下一个没有窗口的孤儿线程，或者更糟——一个还盖在桌面上的窗口。
        if self.thread.is_some() {
            self.request_close();
            let _ = self.join_thread();
        }
    }
}
