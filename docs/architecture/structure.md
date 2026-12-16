# 结构

本文回答：engram 的主要组成部分是什么，它们怎样协作，几个局部成功拼成整体成立时职责归谁。

## 组成部分与职责

| 部分 | 职责 | 规格 |
| --- | --- | --- |
| 契约 | 定义线上形状。一份模式文件是唯一源头，各语言的类型由它生成 | [边界层](../domains/access-boundary/README.md) |
| 语义内核 | 给定视图与批次，算出接受与效果，或拒绝与违反项。还算演化分类、访问计划、违反聚合、策略前置条件与抽取产物的依据。不做 IO | [语义内核](../domains/semantic-kernel/README.md) |
| 存储后端与搭配 | 存储端口、后端适配器、后端声明与搭配。校验搭配，替换与迁移后端，核对原件摘要 | [存储后端与搭配](../domains/storage-backends/README.md) |
| 提交协调 | 每个租户一个写者。调用内核，把被接受的效果追加进日志，发回执 | [提交与账本](../domains/commit-and-ledger/README.md) |
| 物化器 | 把日志按位置应用到现行图，维护图的水位 | [提交与账本](../domains/commit-and-ledger/README.md) |
| 投影引擎 | 把日志按位置应用到每个旁路视图，维护各自的水位 | [投影与读面](../domains/projection-and-read/README.md) |
| 读面 | 准入（声明了吗，有授予吗，追平了吗），取候选，对照现行图复核，有界返回；按区间读原件字节；按位置续读变更；换算区间 | [投影与读面](../domains/projection-and-read/README.md) |
| 模型治理 | Domain、covenant、schema、知识策略、声明包与 changeset 的生命周期，原子激活 | [模型治理](../domains/model-governance/README.md) |
| 边界层 | 认证主体与它所代表的主体，拥有授予判定并给出每次读的读范围，把线上请求解析成契约类型，把领域错误映射成线上错误 | [边界层](../domains/access-boundary/README.md) |
| MCP 面 | 面向任意 agent 宿主的工具面，按地址可达 | [产品壳](../domains/product-shell/README.md) |
| plugin 面 | `omne-harness-lite` 的一份 plugin 资产，用那个宿主的拓展点 | [产品壳](../domains/product-shell/README.md) |
| 服务进程 | 两张面与控制台背后的进程。监督子服务，运行写入门、宿主事件 spool、抽取协调与控制台接口 | [产品壳](../domains/product-shell/README.md) |
| 抽取处理器 | 按声明的规则读取原件区间，提交派生批次与处理回执。可替换，不属于内核 | [语义内核](../domains/semantic-kernel/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |

## 关系图

```mermaid
flowchart TB
  subgraph consumers[消费者]
    agent[任意 agent 宿主]
    lite[omne-harness-lite]
    ext[外部消费者<br/>不属于产品]
    live[会话服务与编辑器<br/>不属于产品]
  end

  subgraph shell[产品壳]
    mcp[MCP 面]
    hplugin[plugin 面]
    svc[服务进程<br/>写入门 · spool · 抽取协调]
    ui[控制台前端]
  end

  subgraph engram[engram]
    boundary[边界层]
    read[读面]
    commit[提交协调]
    gov[模型治理]
    kernel[[语义内核<br/>纯计算]]
    mat[物化器]
    proj[投影引擎]
  end

  subgraph stores[存储后端，按搭配担任角色]
    log[(日志角色<br/>日志与回执)]
    graph[(现行状态角色<br/>现行图，含文本与原件元数据)]
    side[(旁路角色<br/>检索用的产物)]
    content[(内容角色<br/>封好的原件字节)]
    keys[(密钥角色<br/>封装后的密钥)]
  end

  processor[抽取处理器<br/>OCR · ASR · 视觉]

  contracts{{契约}}

  agent --> mcp
  lite --> hplugin
  ext -. 只经已发布面 .-> mcp
  live -. 只经已发布面 .-> mcp
  ext -. 只经已发布面 .-> boundary
  mcp --> svc
  hplugin --> svc
  ui --> svc
  svc --> boundary
  svc -. 派发抽取 .-> processor
  processor -. 只经契约 .-> boundary
  boundary --> read
  boundary --> commit
  boundary --> gov
  commit --> kernel
  gov --> kernel
  read --> kernel
  commit --> log
  commit --> content
  log --> mat --> graph
  log --> proj --> side
  read --> graph
  read --> side
  read --> content
  kernel -. 读端口 .-> graph
  contracts -.- boundary
  contracts -.- kernel
  contracts -.- svc
  contracts -.- processor
```

图中箭头的方向就是依赖的方向。存储一框里画的是角色，不是具体的存储：哪种后端担任哪个角色由搭配声明，一个后端可以身兼数职。依赖规则见 [分层与依赖](layers-and-dependencies.md)。

## 组合保证

几个局部成功不等于整体成立。每条组合保证写明谁参加、成立条件、失败归谁、由谁承担。

| 保证 | 参加者 | 成立条件 | 失败归谁 | 承担者 |
| --- | --- | --- | --- | --- |
| 写后读到自己写的 | 提交协调、投影引擎、读面 | 读带的位置令牌不大于视图水位 | 条件不满足时读面具名拒绝，不算失败 | 读面 |
| 原件先落地，后引用 | 内容角色、提交协调、内核 | 引用某个摘要之前，该摘要的字节已持久并可校验 | 字节缺失或校验不符时提交被具名拒绝 | 提交协调 |
| 抽取失败不毁原件 | 抽取处理器、提交协调、内容角色 | 原件先被接纳，抽取是另一批写；失败只写回执 | 失败归抽取协调者，原件与已有抽取保留 | 抽取协调者 |
| 各语言的裁决一致 | 内核、各语言绑定 | 所有绑定指向同一份内核产物 | 差分测试变红时归绑定 | engram 的内核发布 |
| 两张面的裁决一致 | MCP 面、plugin 面、内核 | 两张面消费同一套已发布的契约，背后是同一份内核 | 面不拥有语义，差异归面的实现 | 产品壳 |
| 换派生后端不改事实 | 存储搭配、提交协调、投影引擎 | 被换的后端不担任日志、内容或密钥角色；换上的后端由日志重建 | 追平之前读面具名拒绝，不算失败 | 存储后端与搭配 |
| 换内容后端不改字节 | 存储搭配、提交协调 | 目标逐摘要与源相同，搬运后逐个校验 | 任一摘要不符即停止，源继续保持权威 | 存储后端与搭配 |
| 需要的能力有人提供 | 域的声明、后端声明、存储搭配、内核的规划 | 每种需要的能力在搭配里有后端声明提供 | 缺口由规划具名给出 | 语义内核 |
| 改不同段落的修改都生效 | 内核、提交协调、现行状态 | 提交协调供给内核的改动段覆盖所基于的版本到现行版本之间的每一版 | 供给不出时内核具名拒绝，不算失败 | 提交协调 |
| 收回的权限不再可用 | 边界层、提交协调、读面 | 收回是一次提交，有位置；读带着不早于它的位置令牌 | 不带令牌的读可以按稍旧的授予表判定，落后的上界由部署声明 | 边界层 |
| 会话服务丢了不丢知识 | 会话服务、提交协调 | 会话服务只经面提交；它没提交的内容不是事实 | 没提交的输入归会话服务 | 会话服务，在系统之外 |
| 至少一次派发下恰好一次可见 | 账本、工作者、接收方存储 | 完成带纪元的比较交换，接收方按幂等键去重 | 重复执行归接收方去重 | 各自的协调者 |

最后一条的规则见 [横切概念](cross-cutting-concepts.md#至少一次执行恰好一次可见)。
