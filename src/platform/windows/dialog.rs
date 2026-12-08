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
    Common::COMDLG_FILTERSPEC, FileOpenDialog, IFileOpenDialog, IShellItemArray,
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

/// 弹出"选择壁纸"对话框。
///
/// 图片和视频**共用这一个对话框**：用户点的是"选一个壁纸文件"，
/// 至于它是静态图还是视频，由扩展名判断（`model::classify`），
/// 不该让用户先决定"我要走哪条渲染路径"。
///
/// 过滤条件把两类扩展名放在同一行：分成两行会让用户以为要自己挑类别。
pub fn pick_wallpaper_file() -> Result<Option<PathBuf>> {
    pick_file(
        "选择壁纸",
        "图片与视频",
        "*.png;*.jpg;*.jpeg;*.bmp;*.tif;*.tiff;*.webp;*.mp4;*.webm;*.mkv;*.mov;*.m4v;*.gif",
    )
}

/// 弹出文件对话框，返回用户选中的路径。
///
/// `title` 是对话框标题，`name` 和 `spec` 是下拉框里那一行的显示名与匹配规则。
pub fn pick_file(title: &str, name: &str, spec: &str) -> Result<Option<PathBuf>> {
    with_com(|| pick_file_inner(title, name, spec))
}

/// 弹出"选择文件夹"对话框，返回用户选中的目录。
///
/// 壁纸库靠它添加扫描目录。用的是同一个 `IFileOpenDialog`，只是多给一个
/// `FOS_PICKFOLDERS`——为这一个标志去引一个额外的 shell 接口不划算。
pub fn pick_folder(title: &str) -> Result<Option<PathBuf>> {
    with_com(|| pick_folder_inner(title))
}

/// 一次选多个文件（轮播清单用），返回选中的全部路径。
///
/// `filters` 是下拉框里的若干行，每项是 `(显示名, 匹配规则)`：轮播清单同时收
/// 图片和视频，给成"图片与视频 / 图片 / 视频"三行，用户想只看视频时能切过去。
///
/// 用户取消时返回空清单，而不是错误——"没选"是正常操作。
pub fn pick_files(title: &str, filters: &[(&str, &str)]) -> Result<Vec<PathBuf>> {
    with_com(|| pick_files_inner(title, filters))
}

/// 在已初始化 COM（STA）的前提下执行 `body`。
///
/// 坑 1：COM 必须先初始化，且 shell 对话框要求 STA。
/// eframe/winit 不保证主线程初始化过 COM，所以这里自己来。
/// 返回 S_FALSE 表示本线程已初始化过（引用计数 +1，仍需配对 CoUninitialize）；
/// 返回 RPC_E_CHANGED_MODE 表示已被初始化成 MTA，这时**不能**配对
/// CoUninitialize（会把别人的引用计数减掉），直接沿用即可。
fn with_com<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if !hr.is_ok() && hr != RPC_E_CHANGED_MODE {
        bail!("初始化 COM 失败（HRESULT 0x{:08X}）", hr.0);
    }
    let need_uninit = hr.is_ok();

    let result = body();

    if need_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// 建一个"打开文件"对话框，带好类型过滤、选项和标题。
///
/// `extra` 是调用方额外要加的选项位（多选、选目录…）。
fn build_open_dialog(
    title_text: &str,
    filters: &[(&str, &str)],
    extra: windows::Win32::UI::Shell::FILEOPENDIALOGOPTIONS,
) -> Result<IFileOpenDialog> {
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("创建系统文件对话框失败")?;

    // 坑 2：`SetFileTypes` 接收的是**数组指针**且不复制内容，所以这些宽字符串
    // 必须活到调用结束，提前 drop 会变成悬垂指针。`names` / `specs` 两个 Vec
    // 就是用来保活的，它们和 `types` 一起活到函数末尾。
    if !filters.is_empty() {
        let names: Vec<Vec<u16>> = filters.iter().map(|(name, _)| to_wide(name)).collect();
        let specs: Vec<Vec<u16>> = filters.iter().map(|(_, spec)| to_wide(spec)).collect();
        let types: Vec<COMDLG_FILTERSPEC> = names
            .iter()
            .zip(specs.iter())
            .map(|(name, spec)| COMDLG_FILTERSPEC {
                pszName: PCWSTR(name.as_ptr()),
                pszSpec: PCWSTR(spec.as_ptr()),
            })
            .collect();
        unsafe { dialog.SetFileTypes(&types) }.context("设置文件类型过滤失败")?;
    }

    // 在原有选项上追加，不要直接覆盖——默认选项里有些是 shell 需要的。
    // FORCEFILESYSTEM 保证拿到的是真实磁盘路径而不是"此电脑"之类的虚拟项。
    let options = unsafe { dialog.GetOptions() }.context("读取对话框选项失败")?;
    let mut wanted = options | extra | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
    if extra.contains(FOS_PICKFOLDERS) {
        // 选目录时不能要求"文件必须存在"。
    } else {
        wanted |= FOS_FILEMUSTEXIST;
    }
    unsafe { dialog.SetOptions(wanted) }.context("设置对话框选项失败")?;

    let title = to_wide(title_text);
    // 标题设置失败不影响使用，忽略即可（不值得为此让整个对话框失败）。
    let _ = unsafe { dialog.SetTitle(PCWSTR(title.as_ptr())) };
    Ok(dialog)
}

/// 真正干活的部分，与 COM 初始化的清理分离，避免每个 `?` 都漏掉 `CoUninitialize`。
fn pick_file_inner(title_text: &str, name: &str, spec: &str) -> Result<Option<PathBuf>> {
    let dialog = build_open_dialog(
        title_text,
        &[(name, spec)],
        windows::Win32::UI::Shell::FILEOPENDIALOGOPTIONS(0),
    )?;
    if !show_dialog(&dialog)? {
        return Ok(None);
    }
    let item = unsafe { dialog.GetResult() }.context("获取对话框选中项失败")?;
    Ok(Some(item_path(&item)?))
}

/// 一次选多个文件。
///
/// 与单选的差别只有两个：多给一个 `FOS_ALLOWMULTISELECT`，以及结果要用
/// `GetResults`（`IShellItemArray`）拿，`GetResult` 在多选下只会给第一项。
fn pick_files_inner(title_text: &str, filters: &[(&str, &str)]) -> Result<Vec<PathBuf>> {
    let dialog = build_open_dialog(title_text, filters, FOS_ALLOWMULTISELECT)?;
    if !show_dialog(&dialog)? {
        return Ok(Vec::new());
    }

    let items: IShellItemArray = unsafe { dialog.GetResults() }.context("获取对话框选中项失败")?;
    let count = unsafe { items.GetCount() }.context("读取选中项数量失败")?;
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let item = unsafe { items.GetItemAt(index) }.context("读取选中项失败")?;
        paths.push(item_path(&item)?);
    }
    Ok(paths)
}

/// 选文件夹的对话框：同一个 `IFileOpenDialog`，多给一个 `FOS_PICKFOLDERS`。
fn pick_folder_inner(title_text: &str) -> Result<Option<PathBuf>> {
    let dialog = build_open_dialog(title_text, &[], FOS_PICKFOLDERS)?;
    if !show_dialog(&dialog)? {
        return Ok(None);
    }
    let item = unsafe { dialog.GetResult() }.context("获取对话框选中项失败")?;
    Ok(Some(item_path(&item)?))
}

/// 显示对话框，返回用户是否确认（取消返回 `false`）。
fn show_dialog(dialog: &IFileOpenDialog) -> Result<bool> {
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
            log::info!("用户取消了文件选择");
            return Ok(false);
        }
        return Err(anyhow::Error::new(err).context("显示文件对话框失败"));
    }
    Ok(true)
}

/// 取一个 shell 项的磁盘路径。
///
/// `PWSTR` 指向 COM 分配的内存，必须自己释放，否则每选一次就漏一小段。
fn item_path(item: &windows::Win32::UI::Shell::IShellItem) -> Result<PathBuf> {
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.context("获取选中路径失败")?;
    let text = unsafe { raw.to_string() }.context("选中路径不是合法的 UTF-16")?;
    unsafe { CoTaskMemFree(Some(raw.0 as *const c_void)) };
    Ok(PathBuf::from(text))
}

/// 转成带结尾 NUL 的 UTF-16。
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
