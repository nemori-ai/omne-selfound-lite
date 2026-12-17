# 契约

这里的 JSON Schema 是 engram 线上面唯一的源头。Rust 类型、MCP 工具输入 Schema 与将来的其他语言绑定都从它生成；没有任何一份手写的线上类型与它并存。

## 目录

`engram/v1/` 装第一版契约，十份 Schema 与一份说明：

| 文件 | 装什么 |
| --- | --- |
| `common.schema.json` | 租户、域名、路径、标识、版本、位置、摘要、操作标识、错误码、警告、违规（可带是成批写里的第几个元素）、错误体、回执、提交结果 |
| `text.schema.json` | 文本条目、写入、追加、读取请求与读取结果 |
| `media.schema.json` | 原件条目、登记、元数据读取、区间读取请求与结果；分片上传开始时的请求与答复 |
| `items.schema.json` | 列举行、列举请求与有界列举结果；移动、删除、清除与版本列表的请求与结果 |
| `search.schema.json` | 检索请求、命中（含命中上的出处）、覆盖与有界结果 |
| `lineage.schema.json` | 派生声明与引用、源区间、引用状态、血缘读的请求、两个方向的行与结果 |
| `describe.schema.json` | 自述的请求与结果：服务、调用者（身份、类别、组、被代表者与读范围的摘要）、工具清单、限额、每个存储角色的后端、这个进程是不是写者、十八条访问路径的状态与提供者 |
| `graph.schema.json` | 类型声明与列出类型的请求与结果；字段的声明与五种值；成批写节点与边的请求、回执与结果；按标识或按类型与键指一个节点；读节点或边（含按标识读到墓碑时的答复）、按类型列节点、沿边走的请求与结果 |
| `edit.schema.json` | 区间编辑的请求、回执与结果：一处编辑的三种指明方式（旧文字、字节区间、插入点），每处新文字落在新版本的哪里；变更流的请求、每一项变更（含授予与边界的变更）与有界的一页；按区间定位的请求与四种答复 |
| `record.schema.json` | 日志记录的形：现行格式的记录（批次、归因（谁、作为哪一类、替谁）、效果、回执，以及它所在的域与裁决时的 schema 版本；文本的一个版本记整条，或记相对上一版改了的段），和早先的版本写下的格式 1 的记录。已经写下的行不改写，所以旧格式的定义只增不改 |
| `access.schema.json` | 授予与收回、设与撤继承边界的请求与结果；按持有者或范围列出生效的授予与边界的请求与结果；持有者、范围与动词 |
| `model.schema.json` | 建域的请求与结果 |
| `tools.schema.json` | 全部 agent 工具的名字、描述与输入 Schema；输入用 `$ref` 指向上面的定义 |

| `instructions.md` | 会话说明：每个会话连上时收到的那段文本，编进 MCP 面；plugin 的技能正文与提示词段是它的拷贝 |

十一份线上定义文件合并成一个命名空间；`record.schema.json` 单独生成进数据面，它点名的线上类型用线上那一份；`tools.schema.json` 不参与类型生成，它的 `$ref` 在生成时被就地展开，交给 MCP 面的是自足的 JSON Schema。

## 生成

```bash
cargo run --manifest-path rust/Cargo.toml -p contract-gen
```

生成三个入库文件：

- `rust/crates/engram-contract/src/generated.rs`：Rust 类型，只依赖 `serde`。
- `rust/crates/engram-contract/src/tool_schemas.json`：全部工具的输入 Schema，已内联。
- `rust/crates/engram-data/src/record_types.rs`：日志记录的类型。

`--check` 重新生成到内存并逐字节比较，`python3 scripts/check.py --tier t1` 会跑它。改了 Schema 忘了重新生成，或手改了生成物，都会红。

## 改契约

1. 改 `engram/v1/*.schema.json`。
2. 跑一次生成命令，把生成物一起提交。
3. 跑 `cargo test -p engram-contract`；契约定下的形状由那里的用例守。

## 边界

- 线上形状只在这里定义。内核、提交、读面与 MCP 面消费生成的类型，不另写一份。
- `Bounded<T>` 是 Rust 侧的泛型出口；线上以 `ItemListResult` 的 `total`、`partial`、`next` 三个字段表达同一条约束。
- 本版契约不含抽取、正文历史、旁路检索与多节点形状；它们出现时加到下一版目录，不改 `v1`。
