# Rust 树

本目录装语义内核、数据面、边界层、认知服务与产品壳的 Rust crate。一个 crate 在有了第一个真实类型或行为时才建，不为对称先建空包。

现有的 crate，依赖从上往下：

| crate | 管什么 |
| --- | --- |
| `crates/engram-contract` | [契约](../contracts/README.md)生成的线上类型 |
| `crates/engram-access` | 授权的判定：一个纯函数，由身份、要做的事与生效的授予和边界答放行或拒绝，并说缺的是谁的哪条授予；读范围要的区域与前缀 |
| `crates/engram-kernel` | 纯的裁决内核：变更种类的注册表；一批写入是否合规、产出哪些效果；区间编辑的位置算术 |
| `crates/engram-data` | 五个异步的存储端口（日志、现行状态、旁路、内容、密钥）；键的编排与折叠，一个租户的每个域各有自己的键；文本版本的两种记法与读回；每个租户的写者任务与成组提交；写者里按提交次序判写授权；搭配的校验；按读范围裁剪的读面、血缘、检索、变更流、按区间定位与自述 |
| `crates/engram-conformance` | 端口的符合性套件：每个角色一组用例，适配器在自己的测试里调用；测试里写信封用的有名字的形 |
| `crates/engram-store-fs` | 文件目录后端：日志、现行状态、内容与密钥四个角色；文本物化成的文件，每个域一个目录 |
| `crates/engram-store-sqlite` | SQLite 后端：日志、现行状态与密钥三个角色，同一台主机上的几个进程可以共用 |
| `crates/engram-index-tantivy` | 关键词检索的旁路索引 |
| `crates/engram-boundary` | 身份文件与认证（运行中重读）、内容端点（整传、区间读、分片上传）及它的授权 |
| `crates/engram-mcp` | MCP 面：工具、会话说明与派发 |
| `crates/engramd` | 守护进程：解析启动配置、读搭配并照计划装配、监听回环；签发、吊销与列出身份，导入、重建与检查的子命令 |
| `tools/contract-gen` | 从契约生成线上类型、日志记录的类型与内联的工具 Schema |

线上类型与日志记录的类型不手写：改 `contracts/engram/v1/*.schema.json`，跑 `cargo run -p contract-gen`，把生成物一起提交。

数据面不认识具体的后端，适配器不认识键。加一种后端：实现它担任的角色的端口，在自己的测试里调用那个角色的符合性套件，发布一份后端声明，在 `engramd` 的装配里加一支。漏掉套件的调用，或声明与实现的端口对不上，`python3 scripts/check.py --tier t1` 会红。

## 工作区

根 `Cargo.toml` 是虚拟工作区，成员逐个加入。工具链钉在仓库根的 `rust-toolchain.toml`，格式与 lint 用同一份配置。

## 测试放哪

| 层 | 位置 | 守什么 |
| --- | --- | --- |
| 单元 | crate 内的 `#[cfg(test)]` 模块 | 纯逻辑与类型的局部行为 |
| 性质 | crate 内，用 `proptest` | 任意输入下成立的性质，与形式化件对应的那条 |
| 契约 | crate 的 `tests/` | 公开接缝上的行为，每个文件写明去掉哪个检查它会红 |
| 符合性 | `crates/engram-conformance`，由各适配器的 `tests/` 调用 | 一个角色的端口对任何后端都成立的行为 |
| 差分 | `crates/engram-data/tests/differential.rs` | 同一串写经不同搭配提交，每一种读逐个相同 |
| 端到端 | 仓库根的 `tests/e2e/` | 从对外入口走完一条纵线 |

层的定义与顺序见[保证](../docs/architecture/assurance.md#检查与测试的层级)。

## 运行

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

仓库根的 `python3 scripts/check.py --tier t1` 把前两条与别的语言的静态检查一起跑。
