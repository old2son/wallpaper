# Rust 动态视频壁纸

Windows 桌面动态视频壁纸。参考 Wallpaper Engine 的核心能力，但只做一件事：
**把本地视频文件放到桌面图标后面循环播放**。

目标是轻量、稳定、低占用——不是壁纸商城。

- 技术栈：Rust + egui/eframe + mpv（子进程）+ 原生 Win32
- 目标平台：Windows 10 1809+ / Windows 11（含 24H2 新桌面架构）
- 不使用 WebView / Electron / Tauri

## 当前进度

| 阶段 | 内容 | 状态 |
|---|---|---|
| 0 | 工具链、模块骨架、配置层、空界面 | ✅ 已完成并验证 |
| 1a | **静态图片壁纸**（选图 / 应用 / 契合度 / 重启恢复） | ✅ 已完成并真机验证 |
| 1b | 桌面窗口探测 `probe`（只读） | ✅ 已完成，实测确认本机为 24H2 新架构 |
| 1c | 宿主窗口创建 + 桌面挂载 | ⏳ 待开始（最高风险） |
| 2 | mpv 播放集成（含 GIF） | 待开始 |
| 3 | egui 管理界面 + 持久化 | 待开始 |
| 4 | 健壮性与资源优化 | 待开始 |

技术方案细节见 [`docs/技术方案.md`](docs/技术方案.md)。

## 开发命令

```bash
cargo run                      # 启动管理界面
cargo run -- probe             # 打印桌面窗口结构（只读，不改动桌面）
cargo test                     # 单元测试（36 个）
cargo clippy --all-targets -- -D warnings
cargo build --release          # 发布构建，产物 target/release/
```

静态壁纸的实机验证工具（不开界面，可脚本化）：

```bash
cargo run --example wallpaper_tool                          # 打印当前系统壁纸
cargo run --example wallpaper_tool -- apply <图片> center    # 设置并回读校验，同时写配置
cargo run --example wallpaper_tool -- dialog                 # 单独验证系统文件对话框
```

退出码 0 表示"已设置且回读一致"，非 0 表示没真正生效——避免只看返回值就下结论。

日志级别可用环境变量覆盖：

```bash
RUST_LOG=test_wallpaper=debug cargo run
```

## 目录结构

```
src/
├── main.rs                  # 入口：日志 → DPI 感知 → 启动界面
├── lib.rs                  # 模块声明与分层约定
├── logging.rs              # 日志初始化
├── wallpaper/              # 业务层（不碰 Win32）
│   ├── mod.rs
│   ├── model.rs            # 壁纸状态、契合度、视频源（已实现 + 单测）
│   ├── manager.rs          # 壁纸管理器：选图/应用/恢复/落盘（已实现 + 单测）
│   └── player.rs           # Player trait + mpv 实现（阶段 2）
├── platform/windows/       # 平台层（所有 unsafe 集中于此）
│   ├── mod.rs
│   ├── dpi.rs              # 进程 DPI 感知（已实现）
│   ├── desktop_wallpaper.rs# 静态壁纸设置 + 回读校验（已实现 + 单测）
│   ├── dialog.rs           # 系统文件对话框 IFileOpenDialog（已实现）
│   ├── desktop.rs          # 桌面窗口探测 probe（已实现 + 单测），挂载待做
│   └── job.rs              # Job Object 子进程绑定（阶段 2）
├── ui/
│   ├── mod.rs
│   └── app.rs              # egui 界面（已实现）
└── storage/
    ├── mod.rs
    └── config.rs           # JSON 配置读写，原子写（已实现 + 单测）
examples/
└── wallpaper_tool.rs       # 静态壁纸的实机验证工具（不参与打包）
```

分层约定：依赖方向只能是 `ui -> wallpaper -> platform`，反向依赖不允许。
所有 `unsafe` 与 Win32 调用限制在 `platform/windows/` 内。

## 已知注意事项

- **DPI 感知必须最先设置**：`main` 里在创建任何窗口前调用，晚于窗口创建会被系统拒绝。
- **eframe 0.37 的 `App` trait**：必需方法是 `ui(&mut self, ui, frame)`（旧版是 `update`）。
- Vulkan 层启动时可能打印 `VK_LAYER_HEYBOX_overlay` 警告，来自系统里第三方注入的 Vulkan 层，
  与本项目无关，不影响渲染。
- **`SPI_SETDESKWALLPAPER` 的三个坑**（详见 `desktop_wallpaper.rs` 模块注释）：
  `\\?\` 前缀路径不被接受；路径超过 `MAX_PATH`(260) 会被静默忽略；
  它只换图不管铺法，契合度要写注册表 `HKCU\Control Panel\Desktop`。
- **"调用成功"不等于"壁纸生效"**：接口返回 TRUE 只是请求被接受，
  所以每次设置后都用 `SPI_GETDESKWALLPAPER` 回读比对，不一致会在界面上报出来。

## 本机实测：24H2 桌面结构（build 26300）

`cargo run -- probe` 的实测结果，三个与网上教程对不上的点：

```
Progman: 0x000101B6 (0,0 1920x1080) ex=[WS_EX_TOOLWINDOW WS_EX_NOREDIRECTIONBITMAP]
顶层 WorkerW: 19 个，其中全屏尺寸 0 个
SHELLDLL_DefView: 0x000101CA，位于 Progman 子树下，深度 1，直接父窗口 = Progman
架构判定: 新架构（Windows 11 24H2+）
```

1. **没有顶层 Wallpaper WorkerW**。19 个名为 `WorkerW` 的顶层窗口全是 136x39 的
   Shell 内部辅助窗口，与壁纸无关。按类名找 `WorkerW` 会全部选错，必须叠加尺寸过滤
   （`desktop.rs` 里的 `is_fullscreen`）。
2. **`Progman` 下只有 `SHELLDLL_DefView` 一个子窗口，没有 WorkerW**。
   壁纸层当前并不存在，挂载前需要先向 `Progman` 发 `0x052C`（lParam 传 1）
   让 Explorer 创建它——这一步是社区经验，必须在真机上验证，不能默认生效。
3. **`SHELLDLL_DefView` 不是桌面独有**。每个资源管理器文件夹窗口（`CabinetWClass`）
   里也有一个。不加限定的 `FindWindow` 会抓到文件夹窗口那个，
   所以探测只在 `Progman` / 全屏 `WorkerW` 子树里搜索。
