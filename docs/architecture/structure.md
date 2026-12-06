# 结构

本文回答：系统的主要组成部分是什么，它们怎样协作，几个局部成功拼成整体成立时职责归谁。

## 组成部分与职责

| 部分 | 职责 | 规格 |
| --- | --- | --- |
| 契约 | 定义线上形状。一份模式文件是唯一源头，各语言的类型由它生成 | [边界层](../domains/access-boundary/README.md) |
| 语义内核 | 给定视图与批次，算出接受与效果，或拒绝与违反项。还算演化分类、访问计划、违反聚合。不做 IO | [语义内核](../domains/semantic-kernel/README.md) |
| 提交协调 | 每个租户一个写者。调用内核，把被接受的效果追加进日志，发回执 | [提交与账本](../domains/commit-and-ledger/README.md) |
| 物化器 | 把日志按位置应用到现行图，维护图的水位 | [提交与账本](../domains/commit-and-ledger/README.md) |
| 投影引擎 | 把日志按位置应用到每个旁路视图，维护各自的水位 | [投影与读面](../domains/projection-and-read/README.md) |
| 读面 | 准入（声明了吗，追平了吗），取候选，对照现行图复核，有界返回 | [投影与读面](../domains/projection-and-read/README.md) |
| 模型治理 | Domain、covenant、schema、声明包与 changeset 的生命周期，原子激活 | [模型治理](../domains/model-governance/README.md) |
| 边界层 | 认证主体，把线上请求解析成契约类型，把领域错误映射成线上错误 | [边界层](../domains/access-boundary/README.md) |
| 认知域 | 一个声明式领域加一组语义动作。不持有图 | [认知域](../domains/cognition/README.md) |
| plugin | 本地守护进程。监督子服务，提供两个 MCP 工具、procedure gate、spool、巩固协调与控制台 | [产品壳](../domains/product-shell/README.md) |
| 评测框架 | 数据集、考试协议、编排主干、中继面、评分、封存 | [评测框架](../domains/evaluation/README.md) |
| 过程运行时 | 过程快照的加载与带回执的执行 | [过程运行时](../domains/procedural-runtime/README.md) |

## 关系图

```mermaid
flowchart TB
  subgraph consumers[消费者]
    agent[agent 宿主]
    eval[评测框架]
    proc[过程运行时]
  end

  subgraph shell[产品壳]
    plugin[plugin 守护进程<br/>MCP 两工具 · gate · spool · 巩固]
    ui[控制台前端]
  end

  subgraph cog[认知域]
    cogsvc[认知服务<br/>声明包 · 语义动作]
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

  subgraph stores[存储]
    log[(日志与回执)]
    graph[(现行图)]
    side[(向量 · 关键词 · 关系 · 对象)]
  end

  contracts{{契约}}

  agent --> plugin
  ui --> plugin
  eval -. 只经已发布面 .-> plugin
  eval -. 只经已发布面 .-> boundary
  proc --> boundary
  plugin --> cogsvc
  plugin --> boundary
  cogsvc --> boundary
  boundary --> read
  boundary --> commit
  boundary --> gov
  commit --> kernel
  gov --> kernel
  read --> kernel
  commit --> log
  log --> mat --> graph
  log --> proj --> side
  read --> graph
  read --> side
  kernel -. 读端口 .-> graph
  contracts -.- boundary
  contracts -.- kernel
  contracts -.- plugin
  contracts -.- cogsvc
```

图中箭头的方向就是依赖的方向。依赖规则见 [分层与依赖](layers-and-dependencies.md)。

## 组合保证

几个局部成功不等于整体成立。每条组合保证写明谁参加、成立条件、失败归谁、由谁承担。

| 保证 | 参加者 | 成立条件 | 失败归谁 | 承担者 |
| --- | --- | --- | --- | --- |
| 写后读到自己写的 | 提交协调、投影引擎、读面 | 读带的位置令牌不大于视图水位 | 条件不满足时读面具名拒绝，不算失败 | 读面 |
| 认知的一个语义动作全有或全无 | 认知域、提交协调、内核 | 动作展开成一个批次，前后置谓词都在同一次裁决里 | 拒绝归内核的裁决 | 提交协调 |
| 巩固失败不毁证据 | plugin 的 spool、认知域、engram | 证据先被接纳，巩固是另一批写 | 巩固失败归巩固协调者，证据留在窗口里 | 巩固协调者 |
| 各语言的裁决一致 | 内核、各语言绑定 | 所有绑定指向同一份内核产物 | 差分测试变红时归绑定 | engram 的内核发布 |
| 评测的证据是它自己观察到的 | 评测的中继面、被测对象的适配器 | 模型调用都经中继面 | 未计量的调用不铸回执 | 评测框架 |
| 至少一次派发下恰好一次可见 | 账本、工作者、接收方存储 | 完成带纪元的比较交换，接收方按幂等键去重 | 重复执行归接收方去重 | 各自的协调者 |

最后一条的规则见 [横切概念](cross-cutting-concepts.md#至少一次执行恰好一次可见)。
