//! 本地壁纸库：把「用户添加的文件夹」变成可浏览的文件清单。
//!
//! 三栏界面里的中栏要用到这个模块的两种查询：
//!
//! - [`scan_folders`]：把所有已添加文件夹**递归**扫一遍，给「全部本地壁纸」用；
//! - [`list_directory`]：只列**当前一层**，给「文件夹目录视图」用（能逐层点进去）。
//!
//! 这里只做纯文件系统的事，不碰界面、不碰配置——这样它能被单测覆盖，
//! 也能被以后的命令行工具直接调用。
//!
//! # 为什么要给扫描设上限
//!
//! 用户完全可能把 `D:\` 整个加进来。没有上限的话一次扫描要几万次
//! `metadata`，界面会像卡死一样。所以这里有两个上限：深度和条数。
//! 达到上限时如实标记 `truncated`，由界面提示"只显示了一部分"，
//! 而不是悄悄少列几个文件让人以为文件丢了。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::model::{classify, display_name, WallpaperKind};

/// 递归扫描的最大目录深度（相对根目录）。
///
/// 壁纸一般不会埋得太深；5 层已经能覆盖 `图片\壁纸\2026\12\xxx` 这种结构，
/// 再深基本是别人软件的资源目录，列出来也没意义。
pub const MAX_DEPTH: usize = 5;

/// 一次扫描最多收集多少个文件。
pub const MAX_ITEMS: usize = 2000;

/// 目录视图里单层最多列多少个文件。
///
/// 单层上千个文件的目录很常见（比如下载目录），但界面一次渲染几千个格子
/// 没有意义——用户是靠滚动找文件，不是靠数数。
pub const MAX_ENTRIES: usize = 800;

/// 壁纸库里的一个文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryItem {
    /// 绝对路径。
    pub path: PathBuf,
    /// 走静态图片还是走播放器，决定右栏显示哪套参数。
    pub kind: WallpaperKind,
    /// 文件大小（字节），界面上做弱化显示。
    pub size: u64,
    /// 修改时间，用于"最近添加在前"的排序。取不到时是 `None`。
    pub modified: Option<SystemTime>,
}

impl LibraryItem {
    /// 文件名，用于界面展示。
    pub fn display_name(&self) -> String {
        display_name(&self.path)
    }

    /// 排序用的时间戳（毫秒）。取不到修改时间时返回 0，自然排到最后。
    pub fn modified_millis(&self) -> u64 {
        self.modified
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|dur| dur.as_millis() as u64)
            .unwrap_or(0)
    }

    /// "12.4 MB" 这种给人看的大小。
    pub fn size_label(&self) -> String {
        const KB: f64 = 1024.0;
        const MB: f64 = KB * 1024.0;
        const GB: f64 = MB * 1024.0;
        let bytes = self.size as f64;
        if bytes >= GB {
            format!("{:.1} GB", bytes / GB)
        } else if bytes >= MB {
            format!("{:.1} MB", bytes / MB)
        } else if bytes >= KB {
            format!("{:.0} KB", bytes / KB)
        } else {
            format!("{} B", self.size)
        }
    }
}

/// 一次扫描的结论。
#[derive(Debug, Default)]
pub struct ScanOutcome {
    /// 扫到的壁纸文件，已按"最近修改在前"排好序。
    pub items: Vec<LibraryItem>,
    /// 是否因为上限而截断（界面要据此提示用户）。
    pub truncated: bool,
}

/// 目录视图的一层内容。
#[derive(Debug, Default)]
pub struct DirListing {
    /// 这份清单是哪一层的目录。界面靠它判断"当前目录是否已经扫过"——
    /// 只看清单空不空不行，空文件夹会导致每帧都重扫一次。
    pub scanned_for: Option<PathBuf>,
    /// 子文件夹（按名字排序），供逐层进入。
    pub folders: Vec<PathBuf>,
    /// 当前层里的壁纸文件（按名字排序）。
    pub files: Vec<LibraryItem>,
    /// 是否因为上限被截断。
    pub truncated: bool,
}

/// 扫描多个文件夹，合并去重。
///
/// `recursive` 为真时逐层向下；为假只扫根目录一层。
/// 多个文件夹互相包含时（比如同时加了 `图片` 和 `图片\壁纸`），
/// 同一个文件只会出现一次——否则中栏里会有两份一模一样的缩略图。
pub fn scan_folders(folders: &[PathBuf], recursive: bool) -> ScanOutcome {
    let mut items = Vec::new();
    let mut truncated = false;
    let mut seen: HashSet<String> = HashSet::new();

    for folder in folders {
        if !folder.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        walk(folder, 0, recursive, &mut found, &mut truncated);
        for item in found {
            // Windows 路径大小写不敏感，按小写比较才不会把同一个文件当两个。
            let key = item.path.to_string_lossy().to_lowercase();
            if seen.insert(key) {
                items.push(item);
                if items.len() >= MAX_ITEMS {
                    truncated = true;
                    break;
                }
            }
        }
        if items.len() >= MAX_ITEMS {
            break;
        }
    }

    // 最近改动的排前面：用户刚放进去的壁纸应该一眼能看到，而不是翻到底。
    items.sort_by(|a, b| {
        b.modified_millis()
            .cmp(&a.modified_millis())
            .then_with(|| a.display_name().cmp(&b.display_name()))
    });

    ScanOutcome { items, truncated }
}

/// 扫描单个文件夹。`recursive` 为假时只扫一层。
pub fn scan_root(root: &Path, recursive: bool) -> ScanOutcome {
    let mut items = Vec::new();
    let mut truncated = false;
    walk(root, 0, recursive, &mut items, &mut truncated);
    items.sort_by_key(|a| std::cmp::Reverse(a.modified_millis()));
    ScanOutcome { items, truncated }
}

/// 列出某一层的内容：子文件夹 + 壁纸文件。
///
/// 目录视图**不递归**——递归会让"逐层浏览"失去意义，还会在点进一个
/// 深层目录时突然列出一大堆不相干的文件。
pub fn list_directory(dir: &Path, limit: usize) -> DirListing {
    let mut listing = DirListing {
        scanned_for: Some(dir.to_path_buf()),
        ..DirListing::default()
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        // 无权限或目录已删除：返回空清单，界面显示"这里是空的"即可。
        return listing;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_hidden_name(&name) {
            continue;
        }
        let path = entry.path();
        // `symlink_metadata` 不跟随链接：目录联接（junction）跟进去会绕圈，
        // 遍历到一半变成无限循环是这类工具最典型的卡死原因。
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            listing.folders.push(path);
        } else if let Some(kind) = classify(&path) {
            if listing.files.len() >= limit {
                listing.truncated = true;
                continue;
            }
            listing.files.push(LibraryItem {
                path,
                kind,
                size: meta.len(),
                modified: meta.modified().ok(),
            });
        }
    }

    // 目录视图按名字排序：逐层浏览时"位置"比"时间"更重要，
    // 用户是在脑子里找"我记得它叫 xxx"，不是找"最近改过的"。
    listing
        .folders
        .sort_by_key(|path| display_name(path).to_lowercase());
    listing
        .files
        .sort_by_key(|item| item.display_name().to_lowercase());
    listing
}

/// 首次运行时默认加进来的文件夹。
///
/// 只加"存在且里头真有东西"的：一个空目录列表除了让人以为程序没工作，
/// 没别的作用。
pub fn default_folders() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile = PathBuf::from(profile);
        candidates.push(profile.join("Pictures"));
        candidates.push(profile.join("Videos"));
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        candidates.push(PathBuf::from(public).join("Pictures"));
    }

    candidates.into_iter().filter(|dir| dir.is_dir()).collect()
}

/// 递归遍历。深度与条数都受上限保护。
fn walk(
    dir: &Path,
    depth: usize,
    recursive: bool,
    out: &mut Vec<LibraryItem>,
    truncated: &mut bool,
) {
    if out.len() >= MAX_ITEMS {
        *truncated = true;
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_hidden_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            subdirs.push(path);
            continue;
        }
        let Some(kind) = classify(&path) else {
            continue;
        };
        if out.len() >= MAX_ITEMS {
            *truncated = true;
            return;
        }
        out.push(LibraryItem {
            path,
            kind,
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }

    if !recursive || depth + 1 >= MAX_DEPTH {
        return;
    }
    for sub in subdirs {
        walk(&sub, depth + 1, recursive, out, truncated);
        if out.len() >= MAX_ITEMS {
            *truncated = true;
            return;
        }
    }
}

/// 该不该在列表里忽略这个名字。
///
/// 只做名字层面的判断（不读 Windows 隐藏属性）：读属性要再开一次文件句柄，
/// 而真正会污染列表的恰恰就是这几类固定名字——回收站、系统卷信息、
/// 以及以 `.` / `$` 开头的元数据目录。
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with('$')
        || name.eq_ignore_ascii_case("System Volume Information")
        || name.eq_ignore_ascii_case("Recovery")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 独占的临时目录。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("test-wallpaper-lib-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录");
        }
        fs::write(path, b"x").expect("写入文件");
    }

    #[test]
    fn 递归扫描能穿过子目录() {
        let dir = temp_dir("recursive");
        touch(&dir.join("a.png"));
        touch(&dir.join("sub/b.mp4"));
        touch(&dir.join("sub/deep/c.gif"));
        touch(&dir.join("note.txt"));

        let outcome = scan_folders(&[dir], true);
        assert_eq!(outcome.items.len(), 3, "三个壁纸文件都要扫到");
        assert!(!outcome.truncated);
    }

    #[test]
    fn 不递归时只看一层() {
        let dir = temp_dir("flat");
        touch(&dir.join("a.png"));
        touch(&dir.join("sub/b.mp4"));

        let outcome = scan_folders(&[dir], false);
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].display_name(), "a.png");
    }

    #[test]
    fn 多个重叠文件夹不会重复列出同一个文件() {
        let dir = temp_dir("dedup");
        touch(&dir.join("wall/one.png"));
        let root = dir.join("wall");

        // 同时加根目录和它的子目录，同一个文件只能出现一次。
        let outcome = scan_folders(&[dir.clone(), root], true);
        assert_eq!(
            outcome.items.len(),
            1,
            "重复路径必须去重：{:?}",
            outcome.items
        );
    }

    #[test]
    fn 不支持的格式不会进列表() {
        let dir = temp_dir("filter");
        touch(&dir.join("a.png"));
        touch(&dir.join("readme.md"));

        let outcome = scan_folders(&[dir], true);
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(outcome.items[0].kind, WallpaperKind::Image);
    }

    #[test]
    fn 动图在库里算视频() {
        let dir = temp_dir("gif");
        touch(&dir.join("anim.gif"));

        let outcome = scan_folders(&[dir], true);
        assert_eq!(outcome.items.len(), 1);
        assert_eq!(
            outcome.items[0].kind,
            WallpaperKind::Video,
            "gif 必须归动态，否则设上去只画第一帧"
        );
    }

    #[test]
    fn 隐藏目录会被跳过() {
        let dir = temp_dir("hidden");
        touch(&dir.join("ok.png"));
        touch(&dir.join(".cache/skip.png"));
        touch(&dir.join("$RECYCLE.BIN/skip.png"));

        let outcome = scan_folders(&[dir], true);
        assert_eq!(outcome.items.len(), 1, "隐藏目录里的文件不该出现");
    }

    #[test]
    fn 目录视图只列一层且文件夹在前() {
        let dir = temp_dir("listing");
        touch(&dir.join("z.png"));
        touch(&dir.join("a.mp4"));
        fs::create_dir_all(dir.join("子目录")).expect("建目录");

        let listing = list_directory(&dir, 100);
        assert_eq!(listing.folders.len(), 1);
        assert_eq!(listing.files.len(), 2);
        assert_eq!(listing.files[0].display_name(), "a.mp4", "文件按名字排序");
        assert!(!listing.truncated);
    }

    #[test]
    fn 目录视图超过上限会标记截断() {
        let dir = temp_dir("limit");
        touch(&dir.join("a.png"));
        touch(&dir.join("b.png"));

        let listing = list_directory(&dir, 1);
        assert_eq!(listing.files.len(), 1);
        assert!(listing.truncated, "被截断时必须标记，界面要据此提示");
    }

    #[test]
    fn 大小显示带单位() {
        let item = LibraryItem {
            path: PathBuf::from("a.png"),
            kind: WallpaperKind::Image,
            size: 2 * 1024 * 1024,
            modified: None,
        };
        assert_eq!(item.size_label(), "2.0 MB");

        let small = LibraryItem {
            size: 512,
            ..item.clone()
        };
        assert_eq!(small.size_label(), "512 B");
    }

    #[test]
    fn 最近修改的文件排在前面() {
        let dir = temp_dir("order");
        let old = dir.join("old.png");
        let new = dir.join("new.png");
        touch(&old);
        // 稍微等一下，保证两个文件的时间戳不同。
        std::thread::sleep(std::time::Duration::from_millis(20));
        touch(&new);

        let outcome = scan_folders(&[dir], true);
        assert_eq!(outcome.items.len(), 2);
        assert_eq!(
            outcome.items[0].display_name(),
            "new.png",
            "刚放进去的应该排最前"
        );
    }

    #[test]
    fn 不存在的文件夹被静默跳过() {
        let outcome = scan_folders(&[PathBuf::from(r"D:\绝对不存在\壁纸")], true);
        assert!(outcome.items.is_empty());
        assert!(!outcome.truncated);
    }
}
