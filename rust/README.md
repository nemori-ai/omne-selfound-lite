# Rust 树

本目录装语义内核、数据面、边界层、认知服务与产品壳的 Rust crate。一个 crate 在有了第一个真实类型或行为时才建，不为对称先建空包。

现有的 crate：`crates/engram-contract`（[契约](../contracts/README.md)生成的线上类型）与 `tools/contract-gen`（生成器）。线上类型不手写：改 `contracts/engram/v1/*.schema.json`，跑 `cargo run -p contract-gen`，把生成物一起提交。

## 工作区

根 `Cargo.toml` 是虚拟工作区，成员逐个加入。工具链钉在仓库根的 `rust-toolchain.toml`，格式与 lint 用同一份配置。

## 测试放哪

| 层 | 位置 | 守什么 |
| --- | --- | --- |
| 单元 | crate 内的 `#[cfg(test)]` 模块 | 纯逻辑与类型的局部行为 |
| 性质 | crate 内，用 `proptest` | 任意输入下成立的性质，与形式化件对应的那条 |
| 契约 | crate 的 `tests/` | 公开接缝上的行为，每个文件写明去掉哪个检查它会红 |
| 端到端 | 仓库根的 `tests/e2e/` | 从对外入口走完一条纵线 |

层的定义与顺序见[保证](../docs/architecture/assurance.md#检查与测试的层级)。

## 运行

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

仓库根的 `python3 scripts/check.py --tier t1` 把前两条与别的语言的静态检查一起跑。
