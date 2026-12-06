# 元模型与设计的对应

本页回答：OWL 本体与 SHACL 形状校验了元模型的哪些结构规则，元模型为什么有底。

OWL 只固定范畴并对齐 PROV-O，不推导领域结论。SHACL 对断言做封闭世界的校验。

## 守的性质

| 不变式 | 形状或检查 | 性质 |
| --- | --- | --- |
| I-18 | S1、S2 | 节点恰有一个类型、一个租户、一个域、一个 schema 版本；边与它的两个端点同租户 |
| I-6 | S3 | 变更的种类符合 `<域>.<名词>.<动词>` 命名，且带标识、发起者、发生时间与至少一个目标 |
| I-11 | S4、S5 | 同一 schema 下字段标识互不相同；一个字段至多一个墓碑标记 |
| I-13 | S6 | 表象带它所表示的节点与水位，租户信息只经被表示的节点取得 |
| I-20 | S7 | 派生节点沿派生关系到达有效的原始证据，路径上每个节点都有效 |
| I-9 | S8 | 每个域恰有一个生效的 covenant、至多一个生效的 schema |
| I-27、I-29 | S9、S10、`valid-text-only`、`valid-media-only` | 文本与原件条目各恰有一个路径，类型分别是内置的文本基类型与原件基类型；同一个域里不与别的命名条目共用路径；一个没有声明任何类型的域合法地持有文本与原件 |
| I-38、I-39 | S10、`valid-media` | 原件条目带媒体类型、字节数与内容摘要；摘要非空；原件是原始证据，不是派生 |
| I-40 | S11、`valid-media` | 抽取产物带源原件、源版本、区间、正文与处理回执；它不占路径，经依据边指回源 |
| I-7 | 拓扑形状 | 边类型的函数性、逆函数性、无环与度数界，由生成器按原子性质集合生成 |
| I-12 | 形状图自校验、`meta-schema.ttl` | 形状图本身合法；描述元模型的 schema 用元模型自己的词汇写成，并通过 S4 与 S5，所以元模型有底 |

## 模型与设计的对应

| 模型里的名字 | 设计里的名字 |
| --- | --- |
| `eng:Continuant`、`eng:Relator`、`eng:Universal` 等顶层类 | 范畴：持续体、关系体、共相等，两两不交 |
| `eng:Node`、`eng:Edge`、`eng:Mutation` | 节点、边、变更 |
| `eng:Schema`、`eng:NodeType`、`eng:EdgeType`、`eng:Field` | schema、节点类型、边类型、字段 |
| `eng:Representation` | 旁路表象 |
| `eng:TextItem`、`eng:path`、`eng:body` | 文本条目、路径、正文。文本条目是节点的子类，属于持续体 |
| `eng:MediaItem`、`eng:digest`、`eng:mediaType`、`eng:size` | 原件条目与它的内容摘要、媒体类型、字节数。原件是原始证据，字节按摘要寻址 |
| `eng:Extraction`、`eng:sourceItem`、`eng:sourceVersion`、`eng:rangeStart`、`eng:rangeEnd`、`eng:receipt` | 抽取产物与它的源原件、源版本、区间、处理回执。抽取产物是派生，不占路径 |
| `eng:Text`，在 `builtin.ttl` 里 | 元模型自带的文本基类型。校验器把内置件并进每个数据图，对应「每个 schema 里都有」 |
| `eng:Media`，在 `builtin.ttl` 里 | 元模型自带的原件基类型。空声明也接纳原件 |
| `eng:Derived`、`eng:RawEvidence`、`derivedFrom` | 派生元素、原始证据、依据关系 |
| `eng:Domain`、`activeCovenant`、`activeSchema` | 域与它生效的 covenant 和 schema |
| `prov:Activity`、`prov:wasAssociatedWith` | 变更是活动，发起者是关联主体 |

## 前提与上界

- S7 取全称读法：到每个可达原始证据的每条路径上的节点都要有效。精确的存在式读法需要递归，SHACL 加 SPARQL 属性路径表达不了。两种读法只在同一条原始证据同时有干净路径与脏路径时不同。
- S7a 刻画的是「直接来源必须是原始证据」这条更严的规则，不是深度一依据规则。深度一规则由代数模型的 `DepthOne` 与结构模型的 `depthOneActive` 刻画。
- 词汇里没有给边类型指定端点节点类型的属性，三种关系的端点只写在注释里。
- OWL-RL 闭包只用来检测范畴不交与 PROV 对齐，不用来推导领域结论。
- 路径唯一只在一个数据图给出的现行条目之间检查。被删除的条目与历史版本不在样例的范围内。

## 预期违反的配置

每个非法样例都应当被它对应的形状拒绝，并且只被该形状拒绝。检查断言的是（报告形状、约束组件、焦点节点）三元组的精确集合。

| 样例 | 去掉的保护 | 说明 |
| --- | --- | --- |
| `invalid-S1-node-two-types` | 节点类型唯一 | 一个节点有两个类型 |
| `invalid-S2-cross-tenant-edge` | 边与端点同租户 | 一条边连接两个租户的节点 |
| `invalid-S3-mutation-no-initiator` | 归因完整 | 变更缺发起者 |
| `invalid-S3-bad-kind` | 变更种类命名 | 种类只有两段 |
| `invalid-S4-duplicate-field-id` | 标识不复用 | 同一 schema 下两个字段同标识 |
| `invalid-S6-representation-with-tenant` | 租户经被表示的节点取得 | 表象自带租户 |
| `invalid-S7-ungrounded-cycle` | 派生有根 | 两个派生节点互相派生，够不到原始证据 |
| `invalid-S7-retracted-evidence` | 证据有效 | 派生链的原始证据已撤回 |
| `invalid-S8-two-active-covenants` | 唯一生效定义 | 一个域有两个生效的 covenant |
| `invalid-S9-duplicate-path` | 路径唯一 | 同一个域里两个文本条目同路径 |
| `invalid-S9-retyped-text` | 文本不改类型 | 一个文本条目的类型被换成了声明出来的类型 |
| `invalid-S10-duplicate-path` | 路径唯一跨文本与原件 | 同一个域里一个文本条目与一个原件条目同路径 |
| `invalid-S11-no-source-version` | 抽取钉住源版本 | 抽取产物缺少源版本 |
| `invalid-T-forest-cycle` | 森林无环 | 森林类型的边成环 |
| `invalid-T-forest-two-parents` | 森林函数性 | 森林里一个节点有两个父 |
| `invalid-disjoint-node-mutation` | 范畴不交 | 同一个体既是节点又是变更，OWL-RL 闭包判它不一致 |

另有一份样例 `depth2-grounded` 被 S7 接受、被 S7a 拒绝，它说明「直接来源必须是原始证据」不必要。三次形状变异各使指定的检查变红：删去 S2 的租户约束、把森林形状里的无环原子拿掉、把 S7 换成 S7a。

## 复跑

```bash
cd docs/architecture/verification/metamodel/owl && uv run --no-project --python 3.12 --with pyshacl --with rdflib --with owlrl python validate.py
```

脚本逐项打印 PASS 或 FAIL，任一失败就以非零退出。`validate.py` 按相对位置读取同级的 `shacl/`，两个目录的相对位置不得改变。
