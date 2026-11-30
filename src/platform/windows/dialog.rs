//! 系统文件选择对话框（`IFileOpenDialog`）。
//!
//! 为什么不用 `rfd` 之类的封装 crate：这个对话框用 `windows` crate 直接调
//! 只多几十行代码，但能省掉一整条依赖链，而且**全部 `unsafe` 都被关在
//! `platform` 层内部**，符合本项目的分层约定。
//!
//! COM 相关的三个细节都有坑，逐个说明见函数内注释。

use std::ffi::c_void;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::{
    Common::COMDLG_FILTERSPEC, FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
};

/// 弹出"选择图片"对话框。
///
/// - `Ok(Some(path))`：用户选了一个文件；
/// - `Ok(None)`：用户点了取消（**不是错误**，不能报错弹窗）；
/// - `Err(..)`：对话框本身没能创建或调用失败。
pub fn pick_image_file() -> Result<Option<PathBuf>> {
    // 坑 1：COM 必须先初始化，且 shell 对话框要求 STA。
    // eframe/winit 不保证主线程初始化过 COM，所以这里自己来。
    // 返回 S_FALSE 表示本线程已初始化过（引用计数 +1，仍需配对 CoUninitialize）；
    // 返回 RPC_E_CHANGED_MODE 表示已被初始化成 MTA，这时**不能**配对
    // CoUninitialize（会把别人的引用计数减掉），直接沿用即可。
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if !hr.is_ok() && hr != RPC_E_CHANGED_MODE {
        bail!("初始化 COM 失败（HRESULT 0x{:08X}）", hr.0);
    }
    let need_uninit = hr.is_ok();

    let result = pick_image_file_inner();

    if need_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// 真正干活的部分，与 COM 初始化的清理分离，避免每个 `?` 都漏掉 `CoUninitialize`。
fn pick_image_file_inner() -> Result<Option<PathBuf>> {
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("创建系统文件对话框失败")?;

    // 坑 2：`SetFileTypes` 接收的是**数组指针**，所以这些宽字符串必须活到调用结束，
    // 提前 drop 会变成悬垂指针。下面的局部变量刚好覆盖到 `Show` 之前。
    let filter_name = to_wide("图片文件");
    let filter_spec = to_wide("*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.tif;*.tiff;*.webp");
    let filters = [COMDLG_FILTERSPEC {
        pszName: PCWSTR(filter_name.as_ptr()),
        pszSpec: PCWSTR(filter_spec.as_ptr()),
    }];
    unsafe { dialog.SetFileTypes(&filters) }.context("设置文件类型过滤失败")?;

    // 在原有选项上追加，不要直接覆盖——默认选项里有些是 shell 需要的。
    // FORCEFILESYSTEM 保证拿到的是真实磁盘路径而不是"此电脑"之类的虚拟项。
    let options = unsafe { dialog.GetOptions() }.context("读取对话框选项失败")?;
    unsafe {
        dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST)
    }
    .context("设置对话框选项失败")?;

    let title = to_wide("选择壁纸图片");
    // 标题设置失败不影响使用，忽略即可（不值得为此让整个对话框失败）。
    let _ = unsafe { dialog.SetTitle(PCWSTR(title.as_ptr())) };

    // 坑 3：owner 传错会变成"非模态"，对话框可能被主窗口盖住、看起来像卡死。
    // 这里取当前线程的活动窗口——刚点完按钮，它就是我们的主窗口。
    let owner = unsafe { GetActiveWindow() };
    let owner = if owner.is_invalid() {
        None
    } else {
        Some(owner)
    };

    if let Err(err) = unsafe { dialog.Show(owner) } {
        // 用户按取消/关闭时返回 ERROR_CANCELLED，属于正常流程。
        if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            log::info!("用户取消了壁纸文件选择");
            return Ok(None);
        }
        return Err(anyhow::Error::new(err).context("显示文件对话框失败"));
    }

    let item = unsafe { dialog.GetResult() }.context("获取对话框选中项失败")?;
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.context("获取选中文件路径失败")?;

    // PWSTR 指向的是 COM 分配的内存，必须自己释放，否则每选一次就漏一小段。
    let text = unsafe { raw.to_string() }.context("选中路径不是合法的 UTF-16")?;
    unsafe { CoTaskMemFree(Some(raw.0 as *const c_void)) };

    Ok(Some(PathBuf::from(text)))
}

/// 转成带结尾 NUL 的 UTF-16。
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
