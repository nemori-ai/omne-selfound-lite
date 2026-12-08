# Rust 树

本目录装语义内核、数据面、边界层、认知服务与产品壳的 Rust crate。一个 crate 在有了第一个真实类型或行为时才建，不为对称先建空包。

现有的 crate，依赖从上往下：

| crate | 管什么 |
| --- | --- |
| `crates/engram-contract` | [契约](../contracts/README.md)生成的线上类型 |
| `crates/engram-kernel` | 纯的裁决内核：一批写入是否合规、产出哪些效果 |
| `crates/engram-data` | 提交协调、现行状态、读面、血缘、检索与自述；存储端口的定义 |
| `crates/engram-store-fs` | 日志、状态与内容三个端口的文件目录实现 |
| `crates/engram-index-tantivy` | 关键词检索的旁路索引 |
| `crates/engram-boundary` | 令牌、授权与内容端点 |
| `crates/engram-mcp` | MCP 面：工具、会话说明与派发 |
| `crates/engramd` | 守护进程：解析启动配置、装配、监听回环 |
| `tools/contract-gen` | 从契约生成线上类型与内联的工具 Schema |

线上类型不手写：改 `contracts/engram/v1/*.schema.json`，跑 `cargo run -p contract-gen`，把生成物一起提交。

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
