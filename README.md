# test-wallpaper

一个最小的 Rust 项目骨架（binary + lib 双 target，含单元测试与集成测试）。

## 环境要求

- Rust stable ≥ 1.75（通过 [rustup](https://rustup.rs) 安装）
- 项目已附带 `rust-toolchain.toml`，rustup 会自动切换到 stable 并装好 rustfmt / clippy

Windows 上如果没有 Visual Studio 生成工具，可用 GNU 工具链：

```bash
rustup default stable-x86_64-pc-windows-gnu
```

## 常用命令

```bash
cargo run                 # 运行，输出 Hello, World!
cargo run -- Rust         # 带参数运行，输出 Hello, Rust!
cargo test                # 跑单元测试 + 集成测试
cargo fmt                 # 格式化
cargo clippy -- -D warnings   # 静态检查
cargo build --release     # 发布构建，产物在 target/release/
```

## 目录结构

```
.
├── Cargo.toml
├── rust-toolchain.toml
├── src/
│   ├── main.rs        # 可执行入口
│   ├── lib.rs         # 库入口：参数解析 + 测试
│   └── greeting.rs    # 业务模块：问候语生成
└── tests/
    └── cli.rs         # 集成测试，直接跑二进制
```
