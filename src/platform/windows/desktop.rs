//! 桌面窗口探测（**只读**）。
//!
//! 目的：在写挂载代码之前，先把这台机器上真实的桌面窗口层级打印出来。
//!
//! # 为什么必须先探测
//!
//! Windows 11 24H2（build 26100 起）重构了桌面渲染架构，窗口结构与之前
//! 完全不同：
//!
//! | | Win10 ~ 23H2 | 24H2+ |
//! |---|---|---|
//! | 顶层窗口 | `Progman` + 两个 `WorkerW` | 只剩 `Progman` |
//! | `Progman` | 有 GDI 内容 | `WS_EX_NOREDIRECTIONBITMAP`，没有内容 |
//! | `SHELLDLL_DefView` | 挂在某个 `WorkerW` 下 | 挂在 `Progman` 下，`WS_EX_LAYERED` |
//! | 壁纸渲染 | 一个空的 `WorkerW` | `Progman` 下、Z 序在 DefView 之下的 `WorkerW` 子窗口 |
//!
//! 网上广泛流传的「发 `0x052C` 找一个空 `WorkerW` 再 `SetParent`」是左列的做法。
//! 硬套到右列的机器上会失败：要么根本找不到 `WorkerW`，要么找到了却是错的层级。
//!
//! 所以本模块只做一件事——把窗口树如实打印出来，让挂载代码照着实测数据写，
//! 而不是照着博客猜。
//!
//! # 安全性
//!
//! 全程只有 `EnumWindows` / `GetWindow` / `GetWindowLongPtrW` / `GetWindowRect`
//! 这类读取 API，**不创建窗口、不调 `SetParent`、不发送任何消息**，跑一百遍
//! 也不会改变桌面一个像素。

use std::collections::HashSet;
use std::fmt::Write as _;

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    IsWindowVisible, GWL_EXSTYLE, GWL_STYLE, GW_CHILD, GW_HWNDNEXT,
};

/// 桌面相关的四个关键窗口类名。
const CLASS_PROGMAN: &str = "Progman";
const CLASS_WORKERW: &str = "WorkerW";
const CLASS_DEFVIEW: &str = "SHELLDLL_DefView";
const CLASS_LISTVIEW: &str = "SysListView32";

/// 递归深度上限。桌面窗口树通常不超过 4 层，留余量防止异常结构导致爆栈。
const MAX_DEPTH: usize = 8;
/// 单棵树节点数上限，防止极端情况下卡死。
const MAX_NODES: usize = 400;

/// 一个窗口的静态快照。
#[derive(Debug, Clone)]
struct Node {
    hwnd: isize,
    class: String,
    title: String,
    visible: bool,
    style: u32,
    ex_style: u32,
    /// (左, 上, 宽, 高)，屏幕坐标。
    rect: Option<(i32, i32, i32, i32)>,
    children: Vec<Node>,
}

impl Node {
    fn is_class(&self, class: &str) -> bool {
        self.class.eq_ignore_ascii_case(class)
    }
}

/// 桌面架构类型。判定依据见模块注释的表格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// 经典架构（Win10 ~ 23H2）：`SHELLDLL_DefView` 挂在 `WorkerW` 下。
    Classic,
    /// 新架构（24H2+）：`SHELLDLL_DefView` 直接挂在 `Progman` 下。
    Modern,
    /// 没找到 `SHELLDLL_DefView`，无法判断（Explorer 未运行？）。
    Unknown,
}

impl Layout {
    fn label(self) -> &'static str {
        match self {
            Self::Classic => "经典架构（Win10 ~ 23H2）",
            Self::Modern => "新架构（Windows 11 24H2+）",
            Self::Unknown => "无法判定",
        }
    }
}

/// 判断架构类型。
///
/// 抽成纯函数是为了能单测：真实窗口树没法在 CI 里构造。
fn classify_layout(root_class: &str, parent_class: &str) -> Layout {
    if parent_class.eq_ignore_ascii_case(CLASS_PROGMAN) {
        Layout::Modern
    } else if parent_class.eq_ignore_ascii_case(CLASS_WORKERW) {
        Layout::Classic
    } else {
        // 理论上不会走到这里（DefView 只会挂在这两类下），但真遇到了要如实说，
        // 不能硬猜一个结果。
        let _ = root_class;
        Layout::Unknown
    }
}

/// 执行探测并打印报告。返回报告文本，方便调用方落盘。
pub fn run_probe(show_all: bool) -> String {
    let report = build_report(show_all);
    print!("{report}");
    report
}

/// 生成完整的探测报告。
///
/// `show_all` 为 false 时只列桌面相关和可见的顶层窗口。实测这台机器上顶层
/// 窗口有 670 多个，绝大多数是不可见的辅助窗口（输入法、缩略图设备、Shell
/// 内部窗口），全打印出来会把真正要看的信息淹掉。
fn build_report(show_all: bool) -> String {
    let mut out = String::new();

    let tops = unsafe { top_level_windows() };
    let mut nodes: Vec<Node> = Vec::with_capacity(tops.len());
    let mut visited = HashSet::new();
    let mut budget = MAX_NODES;

    for hwnd in tops {
        nodes.push(unsafe { collect(hwnd, 0, &mut visited, &mut budget) });
    }

    out.push_str("==== 桌面窗口探测报告 ====\n");
    out.push_str("（只读操作：未创建窗口、未 SetParent、未发送消息）\n\n");

    // 顶层窗口列表。顺序即 Z 序，第 0 个在最上层——
    // 挂载后要确认自己的窗口位于图标之下、其他应用之上，靠的就是这个顺序。
    let shown: Vec<(usize, &Node)> = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| show_all || is_desktop_related(node) || node.visible)
        .collect();

    let _ = writeln!(
        out,
        "--- 顶层窗口（Z 序，0 = 最上层）共 {} 个，显示 {} 个 ---",
        nodes.len(),
        shown.len()
    );
    if !show_all && shown.len() < nodes.len() {
        let _ = writeln!(
            out,
            "（已折叠 {} 个不可见的辅助窗口；要看全部用 `probe all`）",
            nodes.len() - shown.len()
        );
    }
    for (index, node) in shown {
        let _ = writeln!(
            out,
            "[{index:>3}] {:<22} hwnd=0x{:08X} {:<4} {} {}{}",
            node.class,
            node.hwnd as u32,
            vis_label(node.visible),
            format_rect(node.rect),
            format_flags(node.style, node.ex_style),
            class_note(&node.class)
        );
        if !node.title.is_empty() {
            let _ = writeln!(out, "      标题: {}", node.title);
        }
    }
    out.push('\n');

    // 只对桌面相关的树展开子窗口。全部展开会淹没在浏览器/编辑器的窗口里。
    let mut shown_any = false;
    for node in &nodes {
        if node.is_class(CLASS_PROGMAN) || node.is_class(CLASS_WORKERW) {
            shown_any = true;
            let _ = writeln!(
                out,
                "--- 子树 {} (0x{:08X}) ---",
                node.class, node.hwnd as u32
            );
            dump_tree(&mut out, node, 0);
            out.push('\n');
        }
    }
    if !shown_any {
        out.push_str("!! 未找到 Progman / WorkerW —— Explorer 可能没有运行\n\n");
    }

    // 结论段：把人工解读这一步也做掉，避免看漏。
    out.push_str(&conclusion(&nodes));
    out
}

/// 结论：架构判定 + 挂载候选 + 风险提示。
fn conclusion(nodes: &[Node]) -> String {
    let mut out = String::new();
    out.push_str("--- 结论 ---\n");

    let progman = nodes.iter().find(|node| node.is_class(CLASS_PROGMAN));
    // 屏幕尺寸拿 Progman 的矩形当参照——它本身就是一个全屏窗口。
    let screen = progman
        .and_then(|node| node.rect)
        .map(|(_, _, w, h)| (w, h));

    match progman {
        Some(node) => {
            let _ = writeln!(
                out,
                "Progman: 0x{:08X} {} {}",
                node.hwnd as u32,
                format_rect(node.rect),
                format_flags(node.style, node.ex_style)
            );
        }
        None => out.push_str("Progman: 未找到\n"),
    }

    // 类名同为 WorkerW 的窗口有两种完全不同的东西：桌面壁纸层，和 Shell
    // 内部的工作窗口。后者尺寸通常只有一百多像素，靠尺寸就能分开。
    // 实测这台机器上 19 个顶层 WorkerW 里 0 个是全屏的。
    let all_workerw: Vec<&Node> = nodes
        .iter()
        .filter(|node| node.is_class(CLASS_WORKERW))
        .collect();
    let fullscreen_workerw: Vec<&Node> = all_workerw
        .iter()
        .copied()
        .filter(|node| is_fullscreen(node, screen))
        .collect();

    let _ = writeln!(
        out,
        "顶层 WorkerW: {} 个，其中全屏尺寸 {} 个",
        all_workerw.len(),
        fullscreen_workerw.len()
    );
    if all_workerw.len() > fullscreen_workerw.len() {
        let _ = writeln!(
            out,
            "  其余 {} 个是 Shell 内部辅助窗口（类名相同，与壁纸层无关，\
             挂载时不要误选）",
            all_workerw.len() - fullscreen_workerw.len()
        );
    }

    // DefView 这个类名不止桌面在用：每个资源管理器文件夹窗口（CabinetWClass）
    // 里也有一个。所以只在 Progman 和全屏 WorkerW 这些真正的桌面根节点下搜，
    // 否则会抓到某个恰好开着的文件夹窗口。
    let mut roots: Vec<&Node> = Vec::new();
    if let Some(node) = progman {
        roots.push(node);
    }
    roots.extend(fullscreen_workerw.iter().copied());

    let mut finding: Option<Finding> = None;
    for root in roots {
        if let Some((hwnd, parent_class, depth)) = find_defview(root, 0) {
            finding = Some(Finding {
                hwnd,
                root_class: root.class.clone(),
                parent_class,
                depth,
            });
            break;
        }
    }

    let Some(finding) = finding else {
        out.push_str("SHELLDLL_DefView: 在桌面根节点下未找到\n");
        out.push_str("架构判定: 无法判定（Explorer 可能没有正常运行）\n");
        return out;
    };

    let layout = classify_layout(&finding.root_class, &finding.parent_class);
    let _ = writeln!(
        out,
        "SHELLDLL_DefView: 0x{:08X}，位于 {} 子树下，深度 {}，直接父窗口 = {}",
        finding.hwnd as u32, finding.root_class, finding.depth, finding.parent_class
    );
    let _ = writeln!(out, "架构判定: {}", layout.label());

    match layout {
        Layout::Modern => {
            out.push_str("\n--- 挂载候选（新架构）---\n");
            if let Some(progman) = progman {
                out.push_str("Progman 的子窗口按 Z 序（第一个最靠上）：\n");
                for (index, child) in progman.children.iter().enumerate() {
                    let mark = if child.is_class(CLASS_DEFVIEW) {
                        "  <- SHELLDLL_DefView（图标层）"
                    } else if child.is_class(CLASS_WORKERW) {
                        "  <- WorkerW（壁纸层候选）"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "  [{index}] {:<20} hwnd=0x{:08X} {:<4} {} {}{}",
                        child.class,
                        child.hwnd as u32,
                        vis_label(child.visible),
                        format_rect(child.rect),
                        format_flags(child.style, child.ex_style),
                        class_note(&child.class)
                    );
                    if !mark.is_empty() {
                        let _ = writeln!(out, "      {mark}");
                    }
                }

                // 关键判断：DefView 之后（Z 序更低）是否已经存在 WorkerW。
                let defview_index = progman
                    .children
                    .iter()
                    .position(|child| child.is_class(CLASS_DEFVIEW));
                if let Some(index) = defview_index {
                    let below: Vec<&Node> = progman
                        .children
                        .iter()
                        .skip(index + 1)
                        .filter(|child| child.is_class(CLASS_WORKERW))
                        .collect();
                    if below.is_empty() {
                        out.push_str(
                            "\n!! DefView 之下暂时没有 WorkerW。壁纸层还不存在，\
                             需要发送 0x052C（lParam 传 1）让 Explorer 创建它。\n",
                        );
                    } else {
                        out.push_str("\nDefView 之下已有 WorkerW，可直接作为 SetParent 目标：\n");
                        for node in below {
                            let _ = writeln!(out, "  0x{:08X}", node.hwnd as u32);
                        }
                    }
                }
            } else {
                out.push_str("!! 找到 DefView 却没有 Progman，结构异常，需人工确认\n");
            }
        }
        Layout::Classic => {
            out.push_str("\n--- 挂载候选（经典架构）---\n");
            out.push_str("DefView 挂在 WorkerW 下，需找到位于它之下、没有子窗口的那个 WorkerW：\n");
            for node in &fullscreen_workerw {
                let empty = node.children.is_empty();
                let _ = writeln!(
                    out,
                    "  hwnd=0x{:08X} 子窗口 {} 个{}",
                    node.hwnd as u32,
                    node.children.len(),
                    if empty {
                        "（空，适合挂载）"
                    } else {
                        ""
                    }
                );
            }
        }
        Layout::Unknown => {
            out.push_str("\n!! 结构不符合两种已知架构，挂载代码需要按上面的实际树重新设计\n");
        }
    }

    out
}

/// 在子树里找到的 `SHELLDLL_DefView` 及其位置信息。
struct Finding {
    hwnd: isize,
    /// 搜索起点（Progman 或某个全屏 WorkerW）。
    root_class: String,
    /// 直接父窗口类名——判定架构的关键。
    parent_class: String,
    depth: usize,
}

/// 在子树里找 `SHELLDLL_DefView`，返回 (句柄, 直接父窗口类名, 深度)。
fn find_defview(node: &Node, depth: usize) -> Option<(isize, String, usize)> {
    for child in &node.children {
        if child.is_class(CLASS_DEFVIEW) {
            return Some((child.hwnd, node.class.clone(), depth + 1));
        }
        if let Some(found) = find_defview(child, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// 是否是桌面结构相关的窗口类。
fn is_desktop_related(node: &Node) -> bool {
    node.is_class(CLASS_PROGMAN)
        || node.is_class(CLASS_WORKERW)
        || node.is_class(CLASS_DEFVIEW)
        || node.is_class(CLASS_LISTVIEW)
}

/// 是否接近全屏尺寸。
///
/// 用于把桌面壁纸层和同名的 Shell 内部窗口分开。留 10% 余量是照顾不同
/// DPI 与任务栏占位。
fn is_fullscreen(node: &Node, screen: Option<(i32, i32)>) -> bool {
    let Some((screen_w, screen_h)) = screen else {
        return false;
    };
    let Some((_, _, w, h)) = node.rect else {
        return false;
    };
    w > 0 && h > 0 && w * 10 >= screen_w * 9 && h * 10 >= screen_h * 9
}

/// 按缩进打印子树。子窗口顺序就是 Z 序（第一个最靠上）。
fn dump_tree(out: &mut String, node: &Node, depth: usize) {
    let indent = "  ".repeat(depth);
    let _ = writeln!(
        out,
        "{indent}{:<20} hwnd=0x{:08X} {:<4} {} {}{}",
        node.class,
        node.hwnd as u32,
        vis_label(node.visible),
        format_rect(node.rect),
        format_flags(node.style, node.ex_style),
        class_note(&node.class)
    );
    if !node.title.is_empty() {
        let _ = writeln!(out, "{indent}  标题: {}", node.title);
    }
    for child in &node.children {
        dump_tree(out, child, depth + 1);
    }
}

/// 枚举所有顶层窗口，返回顺序即 Z 序。
unsafe fn top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam 是下面传进来的 `&mut Vec<HWND>` 指针，生命周期覆盖整个枚举过程。
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        list.push(hwnd);
        // 返回 TRUE 继续枚举。
        BOOL(1)
    }

    let mut list: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(callback), LPARAM(&mut list as *mut _ as isize)) };
    list
}

/// 把一个窗口连同它的子窗口树快照成一个 [`Node`]。
unsafe fn collect(
    hwnd: HWND,
    depth: usize,
    visited: &mut HashSet<isize>,
    budget: &mut usize,
) -> Node {
    let key = hwnd.0 as isize;

    let mut node = Node {
        hwnd: key,
        class: unsafe { class_name(hwnd) },
        title: unsafe { window_title(hwnd) },
        visible: unsafe { IsWindowVisible(hwnd).0 != 0 },
        style: unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 },
        ex_style: unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 },
        rect: unsafe { window_rect(hwnd) },
        children: Vec::new(),
    };

    // 三重保护：已访问过的句柄、深度上限、总节点预算。
    // 桌面窗口树理论上是一棵树，但 SetParent 之后可能出现环，必须防。
    if depth >= MAX_DEPTH || *budget == 0 || !visited.insert(key) {
        return node;
    }

    for child in unsafe { children_of(hwnd) } {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        node.children
            .push(unsafe { collect(child, depth + 1, visited, budget) });
    }

    node
}

/// 枚举直接子窗口，顺序即 Z 序（第一个最靠上）。
///
/// 抽成独立函数是因为挂载逻辑（[`super::mount`]）也要用它：挂载前必须知道
/// `SHELLDLL_DefView` 和 `WorkerW` 的兄弟顺序，否则没法判断该往哪一层塞。
pub(crate) unsafe fn children_of(hwnd: HWND) -> Vec<HWND> {
    let mut list = Vec::new();
    // GW_CHILD = 第一个子窗口，之后用 GW_HWNDNEXT 沿 Z 序往后走。
    let mut child = unsafe { GetWindow(hwnd, GW_CHILD) }.unwrap_or_default();
    while !child.0.is_null() {
        list.push(child);
        child = unsafe { GetWindow(child, GW_HWNDNEXT) }.unwrap_or_default();
    }
    list
}

/// 读取窗口类名。空字符串表示取不到（句柄失效或权限不足）。
pub(crate) unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

unsafe fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // GetWindowTextW 对别的进程的窗口读的是 Explorer 缓存的标题，不会发
    // WM_GETTEXT 卡住对方消息循环，所以在这里用是安全的。
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    let text = String::from_utf16_lossy(&buf[..len as usize]);
    // 标题只用于辨认窗口，过长会破坏排版。
    if text.chars().count() > 40 {
        format!("{}…", text.chars().take(40).collect::<String>())
    } else {
        text
    }
}

unsafe fn window_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some((
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    ))
}

/// 可见性标记。
///
/// 注意 `IsWindowVisible` 与 `WS_VISIBLE` 位不等价：它要求自身**及所有祖先**
/// 都可见。挂载后如果宿主窗口自己 `WS_VISIBLE` 却显示不出来，通常就是父窗口
/// 不可见，所以这两个信息要分开看。
fn vis_label(visible: bool) -> &'static str {
    if visible {
        "vis"
    } else {
        "hid"
    }
}

/// 给关键窗口类补一句人话说明，避免看报告时来回对照类名表。
fn class_note(class: &str) -> &'static str {
    if class.eq_ignore_ascii_case(CLASS_DEFVIEW) {
        "  <- 图标视图容器"
    } else if class.eq_ignore_ascii_case(CLASS_LISTVIEW) {
        "  <- 桌面图标列表"
    } else {
        ""
    }
}

fn format_rect(rect: Option<(i32, i32, i32, i32)>) -> String {
    match rect {
        Some((x, y, w, h)) => format!("({x:>5},{y:>5} {w:>4}x{h:<4})"),
        None => "(     ,      ?     x?    )".to_string(),
    }
}

/// 把关键样式位翻译成人能看懂的名字。
///
/// 只看与桌面挂载相关的位：能不能当子窗口、是不是分层窗口、有没有重定向表面。
/// 其它位（边框、滚动条之类）对判断层级没有帮助，不打印。
///
/// 同时供 `host` 子命令打印宿主窗口的样式，避免两边各维护一份标志表。
pub fn format_flags(style: u32, ex_style: u32) -> String {
    const STYLE_FLAGS: [(u32, &str); 6] = [
        (0x4000_0000, "WS_CHILD"),
        (0x8000_0000, "WS_POPUP"),
        (0x1000_0000, "WS_VISIBLE"),
        (0x0200_0000, "WS_CLIPCHILDREN"),
        (0x0400_0000, "WS_CLIPSIBLINGS"),
        (0x2000_0000, "WS_MINIMIZE"),
    ];
    const EX_FLAGS: [(u32, &str); 7] = [
        (0x0000_0008, "WS_EX_TOPMOST"),
        (0x0000_0020, "WS_EX_TRANSPARENT"),
        (0x0000_0080, "WS_EX_TOOLWINDOW"),
        (0x0008_0000, "WS_EX_LAYERED"),
        (0x0020_0000, "WS_EX_NOREDIRECTIONBITMAP"),
        (0x0200_0000, "WS_EX_COMPOSITED"),
        (0x0800_0000, "WS_EX_NOACTIVATE"),
    ];

    let mut names: Vec<&str> = Vec::new();
    for (bit, name) in STYLE_FLAGS {
        if style & bit != 0 {
            names.push(name);
        }
    }
    for (bit, name) in EX_FLAGS {
        if ex_style & bit != 0 {
            names.push(name);
        }
    }

    if names.is_empty() {
        "style=0x00000000 ex=0x00000000".to_string()
    } else {
        format!(
            "style=0x{style:08X} ex=0x{ex_style:08X} [{}]",
            names.join(" ")
        )
    }
}

/// 把控制台输出代码页切到 UTF-8。
///
/// 不切的话 Windows 控制台默认 GBK，中文报告会变成乱码。
/// stdout 被重定向到文件/管道时这个调用无影响（本来就按字节写）。
pub fn ensure_utf8_console() {
    // 65001 = CP_UTF8
    let _ = unsafe { windows::Win32::System::Console::SetConsoleOutputCP(65001) };
}

/// 主显示器的工作区（扣掉任务栏）与系统 DPI 缩放。
///
/// 界面窗口要靠它居中。用**工作区**而不是显示器全尺寸：后者会把任务栏
/// 高度也算进去，窗口垂直方向会偏下小半个任务栏。
#[derive(Debug, Clone, Copy)]
pub struct WorkArea {
    /// 工作区左上角的物理像素坐标。
    pub x: i32,
    pub y: i32,
    /// 工作区的物理像素尺寸。
    pub width: i32,
    pub height: i32,
    /// 系统 DPI 缩放（96 DPI = 1.0）。
    pub scale: f32,
}

/// 读主显示器工作区。取不到时返回 `None`，由调用方决定退化成什么样。
///
/// 只读：`MonitorFromPoint` + `GetMonitorInfoW`，不改任何系统状态。
pub fn primary_work_area() -> Option<WorkArea> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::UI::HiDpi::GetDpiForSystem;

    // 主显示器的原点永远是 (0,0)，所以用它来找主屏最省事。
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if monitor.is_invalid() {
        return None;
    }

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: monitor 来自 MonitorFromPoint，info 是已初始化、cbSize 正确的结构体。
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.0 == 0 {
        return None;
    }

    // GetDpiForSystem 要求进程已是 DPI 感知的（本程序在启动最早处就声明了）。
    let dpi = unsafe { GetDpiForSystem() };
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };

    let work = info.rcWork;
    Some(WorkArea {
        x: work.left,
        y: work.top,
        width: work.right - work.left,
        height: work.bottom - work.top,
        scale,
    })
}

/// 标准可调边框窗口的外框尺寸（物理像素）。
///
/// 客户区尺寸不等于窗口在屏幕上占的矩形：标题栏和边框会额外吃掉几十像素。
/// 要让**外框**在屏幕上真正居中，得先把客户区换算成外框——否则窗口中心会
/// 偏右下（实测 100% DPI 下差 8px / 20px）。
///
/// 用 `AdjustWindowRectExForDpi` 而不是自己加常量：边框宽度随系统主题和
/// DPI 变，写死 8px 在 150% 缩放下就错了。
pub fn frame_size(client_width: i32, client_height: i32, dpi: u32) -> (i32, i32) {
    use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
    use windows::Win32::UI::WindowsAndMessaging::{WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW};

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_width,
        bottom: client_height,
    };

    // SAFETY: rect 是合法的可写 RECT；样式取系统定义的常量。
    // 调用失败时 rect 保持原样，退化成"没有边框"，最多偏几像素。
    unsafe {
        let _ = AdjustWindowRectExForDpi(
            &mut rect,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        );
    }

    (rect.right - rect.left, rect.bottom - rect.top)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 架构判定按父窗口类名分流() {
        assert_eq!(
            classify_layout("Progman", "Progman"),
            Layout::Modern,
            "DefView 直接挂 Progman 下 = 新架构"
        );
        assert_eq!(
            classify_layout("WorkerW", "WorkerW"),
            Layout::Classic,
            "DefView 挂 WorkerW 下 = 经典架构"
        );
        assert_eq!(
            classify_layout("Progman", "未知类"),
            Layout::Unknown,
            "不认识的父窗口不能硬猜"
        );
    }

    #[test]
    fn 类名比较忽略大小写() {
        // Win32 类名本身是大小写敏感的，但这里统一按不敏感比较，
        // 避免将来有人写 "workerw" 时静默失效。
        assert!(classify_layout("progman", "PROGMAN") == Layout::Modern);
    }

    #[test]
    fn 样式位翻译只输出命中的标志() {
        let text = format_flags(0x4000_0000, 0x0020_0000);
        assert!(text.contains("WS_CHILD"));
        assert!(text.contains("WS_EX_NOREDIRECTIONBITMAP"));
        assert!(!text.contains("WS_POPUP"), "没置位的标志不该出现");
    }

    #[test]
    fn 没有任何标志时输出原始值() {
        let text = format_flags(0, 0);
        assert_eq!(text, "style=0x00000000 ex=0x00000000");
    }

    #[test]
    fn 矩形格式化包含宽高() {
        let text = format_rect(Some((0, 0, 1920, 1080)));
        assert!(text.contains("1920x1080"));
        assert!(format_rect(None).contains('?'));
    }

    #[test]
    fn defview_查找返回直接父窗口与深度() {
        let tree = Node {
            hwnd: 1,
            class: "Progman".to_string(),
            title: String::new(),
            visible: true,
            style: 0,
            ex_style: 0,
            rect: None,
            children: vec![Node {
                hwnd: 2,
                class: "SHELLDLL_DefView".to_string(),
                title: String::new(),
                visible: true,
                style: 0,
                ex_style: 0,
                rect: None,
                children: vec![],
            }],
        };

        let (hwnd, parent, depth) = find_defview(&tree, 0).expect("应能找到 DefView");
        assert_eq!(hwnd, 2);
        assert_eq!(parent, "Progman");
        assert_eq!(depth, 1);
    }

    fn node(class: &str, w: i32, h: i32) -> Node {
        Node {
            hwnd: 1,
            class: class.to_string(),
            title: String::new(),
            visible: true,
            style: 0,
            ex_style: 0,
            rect: Some((0, 0, w, h)),
            children: vec![],
        }
    }

    #[test]
    fn 全屏判断能区分桌面层与同名辅助窗口() {
        let screen = Some((1920, 1080));
        assert!(is_fullscreen(&node("WorkerW", 1920, 1080), screen));
        assert!(
            is_fullscreen(&node("WorkerW", 1920, 1032), screen),
            "留出任务栏高度应仍算全屏"
        );
        assert!(
            !is_fullscreen(&node("WorkerW", 136, 39), screen),
            "Shell 内部辅助窗口不应被当成桌面层"
        );
    }

    #[test]
    fn 没有屏幕参照时不猜全屏() {
        assert!(!is_fullscreen(&node("WorkerW", 1920, 1080), None));
    }

    #[test]
    fn 只把桌面四个类当作相关窗口() {
        assert!(is_desktop_related(&node("Progman", 0, 0)));
        assert!(is_desktop_related(&node("SHELLDLL_DefView", 0, 0)));
        assert!(!is_desktop_related(&node("CabinetWClass", 0, 0)));
    }
}
