# 驱动因素与约束

本文回答：哪些驱动因素与假设决定了架构。它列出三组驱动因素、十二条公理、全系统的不变式与六个性能类。

## 驱动因素：自主演化的知识建模

写知识模型的一方是持续运行的 agent，不是偶尔动手的人类设计者。

### A1 模型与它描述的数据同权

模型元素（类型、字段、关系、约束、访问路径、知识策略）是数据。它可寻址、有版本、有来源，经同一种 envelope 变更，经同一种读面查询。

不存在只有人能走的模型变更旁路。凡是改变现行定义的动作，都是带归因的治理变更。

### A2 演化是日常操作

演化的代价与改动的大小成正比，不与数据量成正比。常见的演化不停机。

每类模型变更有明确的代价类。放宽类变更不触碰已有数据。收紧类变更的符合性检查可以延后、并发地做，但激活是原子的。

### A3 agent 要的是梯度，不只是闸门

闸门回答行不行。要把模型改好，agent 需要知道模型哪里不合身：

- 没人用的类型与字段
- 兜底字段里反复出现的临时模式
- 违反密度高的约束
- 从没被走过的访问路径
- 因路径未声明而被拒的查询

最后一项是未被满足的读意图，是模型演化最直接的需求信号。

底座负责把观察量完整、便宜地给出来。提议与决定归 agent，演化决定在 engram 之外。

### A4 提议便宜，验证必须机械

agent 能成批生成候选模型，瓶颈在验证。底座提供不提交的试算：给定一个 changeset，算出它的兼容类、已有数据上的符合性报告、受影响的访问路径与重建代价、可逆性。

演化的安全性由底座裁决，不由提议者自证。裁决是确定性的纯计算，放在语义内核里。同一个 changeset 在同一状态上试算两次，结果相同。试算不留任何现行状态的痕迹。

### A5 不过早定型

agent 以后还会重新建模，所以底座留住足以重新推导的原始信息。原始观察不可变、可寻址。每个建模后的元素指回它的来源。巩固不销毁原始证据，除非经治理的清除。

派生关系是良基的。每个派生元素沿派生边走有限步能到达原始证据。抽取产物是派生元素的一种，它指回原件的某个版本与区间，而不是只指回「那个文件」。

### A6 多个 agent，多个模型

本体是复数的、局部的。互通靠显式的态射，不靠一个被强加的全局 schema。

Domain 是本体自治与演化的单位。租户是隔离与写入串行化的单位。两者不是同一个单位，因为同一租户里的边可以跨 schema，一次事务可以跨域。跨域的边必须声明端点资格。

### A7 底座对它的使用者可读，使用者是 agent

agent 的上下文是有限资源。每个面向 agent 的响应有与数据量无关的上界，截断显式，可续取。错误是结构化、可行动的。

违反聚合不是界面修饰，是接口契约。

### A8 建模不是前提

agent 的知识大多先以自然语言出现。要求先建模再存，会把最常见的用法挡在门外。

最简的知识是一段无结构的文本，放在一个路径上。底座把它当成完整的知识来存取，不当成没建完的半成品。结构是 agent 后来按需要立的，立了也不替换文本。从只有文本到任意复杂的领域是一条连续的坡，agent 可以停在任何一处，往上长的每一步都是一次普通的模型演化。

### A9 知识不只有文字

企业知识库、科研、个人代理的很多知识先以原件出现：合同、扫描件、图表、录音、视频、数据集。把原件只当成抽取文字的原料，会丢掉原件本身：版式、笔迹、声音、时间轴、原始数值都可能是依据。

底座因此把原件当成一等知识：字节按摘要保存，不可改写；抽取产物是派生，指回原件的确切版本与区间。只存抽取文字、不存原件，等于把证据换成了摘要。

### A10 修改者是复数，人也在其中

一个租户里同时有多个修改者：几个 agent，几个人，替人行动的 agent。他们改同一批知识，多数时候改的不是同一处。他们的修改仍由这个租户唯一的写者依次提交。

每个租户已经有一个全序，所以并发的修改不需要另一种合并。后到的修改按它所基于的版本重新定位；只有它要改的那一段被别人动过，它才被拒绝。两个修改者改写同一段是语义上的冲突，要让后到的一方知道，不替他们合并。

agent 的写大多是受人之托。归因因此分清谁在行动、替谁行动；替人行动不放大权限。

在线状态、光标这类东西的寿命是一次会话。它们不是知识，不进日志。

## 驱动因素：本体论

本体论先问四件事：存在什么，凭什么算同一个，怎样变化，彼此怎样依赖。

### B1 固定范畴要少

底座自己的元模型是一个上层本体。它的范畴集合最小，并且对领域内容中立。

| 范畴 | 含义 | engram 里的对应 |
| --- | --- | --- |
| 持续体 | 穿过变化保持同一的东西 | Node，含文本条目、原件条目与抽取产物 |
| 关系体 | 把持续体连起来、自身也有属性的关系实例 | Edge |
| 共相 | 类型 | NodeType、EdgeType、Field |
| 语境 | 语义与隔离的边界 | Tenant、Domain、Schema、Covenant |
| 发生体 | 事件 | 变更（envelope）与事务 |
| 能动者 | 承担权限与归因的一方 | Initiator、Principal |
| 时间 | 世界里何时成立，系统何时得知 | 有效时间、事务时间 |
| 表象 | 依附于持续体的派生表示，没有独立身份 | 向量、关键词文档、关系行 |

「图是唯一事实源」是一条本体依赖陈述。旁路存储里的记录是表象，离开图上的持续体就不存在。

文本条目不另设范畴。它是持续体：身份穿过正文的修订与路径的移动保持不变。原件条目同样是持续体：身份不变，版本换摘要。目录不是实体，只是路径的前缀。

### B2 同一性要有判据

`revise`、`transition_status`、`deprecate` 不改变同一性。`supersede` 是另一个持续体接替。`merge` 与 `split` 各有两种读法。

| 读法 | merge 的意思 | 对历史的效果 |
| --- | --- | --- |
| 认识修正 | 原先以为是两个，其实是一个 | 过去的陈述回溯地指向同一个 |
| 世界事件 | 两个东西在某一时刻合成了一个 | 该时刻之前仍是两个 |

双时态区分这两种读法。认识修正是事务时间上的新记录，有效时间不变。世界事件是有效时间上的一个点。

身份类操作必须声明自己是修正还是事件。身份的合并应当可撤销，所以合并的依据必须留下。

### B3 存的是断言，不是事实

engram 不裁决真假。这条驱动因素决定了系统的范围，见 [上下文与范围](context-and-scope.md#系统不负责什么)。

### B4 关系的形式性质是一个小代数

森林、DAG、链、星这些拓扑形状，是关系的原子性质的组合。

| 原子性质 | 含义 |
| --- | --- |
| 函数性 | 每个源至多一条出边 |
| 逆函数性 | 每个目标至多一条入边 |
| 无环 | 传递闭包反自反 |
| 基数界 | 入度或出度落在给定区间 |
| 中心存在 | 所有边共享一个端点 |

森林等于「子到父函数」加「无环」。链等于「函数」加「逆函数」加「无环」。DAG 等于「无环」。

形状之间的放宽关系不另外规定，它就是原子性质集合的包含关系。去掉一个原子性质是放宽，永远安全。加上一个是收紧，必须查已有数据。

### B5 约束按局部性分层

约束的表达力决定它的检查代价。

| 类 | 看多远 | 例 | 增量检查 |
| --- | --- | --- | --- |
| 点局部 | 一条记录 | 载荷的结构与类型（Layer 1） | 只查被改的记录 |
| 邻域局部 | 一条记录与它的有界邻域，或新旧两个状态 | CEL 不变式与守卫（Layer 2）、度数类拓扑约束 | 只查被触碰元素的有界邻域 |
| 全局 | 无界可达性 | 无环 | 需要可达性查询或维护的辅助结构 |

三层约束按局部性划分。「只判被触碰的元素」对前两类直接成立，对第三类靠专门的增量算法。前两类是纯计算，第三类是图算法，是最耗 CPU 的一块。

### B6 层级有底

实例、领域模型、元模型三层。agent 自由演化领域模型。元模型固定，自己描述自己，能校验它自身。

### B7 认识状态分层

原始观察、记忆、整理过的知识，是同一批信息在不同认识状态上的形态。层与层之间是派生关系。原件字节、抽取产物、可弃的查询投影、派生主张四者保持可区分。

### 合题

agent 写领域本体。底座提供一个最小的、内容中立的元模型，加一套演化演算，机械地判定一次改写安不安全、代价多大、能不能撤；再加一套内容寻址与派生规则，让原件与它的抽取产物都成为可治理的知识。

自主演化与本体论这两组驱动因素在三处相交：

1. **演化演算。** 约束集与被接纳状态集之间是反序的对应。放宽就是安全，其余必须查。
2. **身份与时间。** 稳定标识、双时态、派生良基，使系统可以重新建模。
3. **有界观察。** 每层只向上一层暴露有界的摘要与可续取的句柄。

## 驱动因素：产品定位

### D0 存是为了更好地读和使用

知识底座的价值不在存了多少，而在 agent 需要时能不能找到、读到、用上。写是手段，读与使用是目的。每一种存储形态、每一条写路径、每一个后端能力，都要指向它使能的读；没有读路径的存储不进来。读的结果要有界、可引用、可继续取用，否则存下来的东西对 agent 等于不存在。

这条是产品化的第一性原理。它决定了读面是产品的中心，写面、存储搭配与模型治理都围着「以后怎样读得到、读得准、读得起」来设计。

### D1 它是生产系统

每条承诺都要有失败语义、恢复路径与可核对的证据。隔离、恢复、重放、可观测与性能是必须兑现的承诺，不是愿望。形式化件与分层检查为此服务。

### D2 它就是 engram，产品化是两张面

产品里只有一个知识底座：engram。认知、评测、过程运行时不是产品的组成部分；如果存在，它们是 engram 的外部消费者。

两张面是 engram 的交付面。MCP 面向任意 agent 宿主，不假设宿主是谁。plugin 面向 `omne-harness-lite`，可以用那个宿主特有的能力。两张面背后是同一个底座、同一份裁决。面不拥有语义，所以多一张面不多一份语义。

### D3 存储靠声明接入

系统要在很不一样的部署里运行：从一个本地文件目录，到一组专门的存储服务。所以哪种存储担任什么职责不能写死。

存储能力靠三份声明对上：域声明需要什么，后端声明提供什么，部署声明谁在场。日志是知识语义的唯一权威；原件的字节由内容角色持有，按摘要校验，不能由日志重建；封着内容的密钥由密钥角色持有，同样不能由日志重建；其余后端的内容都能由日志重建，所以它们可以增加、减少与替换。缺的能力具名拒绝，不悄悄降级。agent 不点名用哪种存储。

## 公理

系统必须让下面十二条成立。定理从它们的形式定义推出，见 [algebra/formal-mapping.md](verification/algebra/formal-mapping.md)。

| 公理 | 陈述 |
| --- | --- |
| P1 状态即折叠 | 每个租户的现行图是该租户日志的折叠。现行图是日志的现在形态，日志是图的历史形态 |
| P2 裁决即纯全函数 | 裁决以（图，批次）为输入，结果只有接受（带效果）与拒绝（带违反）两种。它不做 IO，对每个输入都有定义。已在目标状态是接受的子情形，效果为空 |
| P3 规范形 | envelope 有一个规范形。执行与指纹都只依赖规范形。两个规范形相同的请求是同一个请求 |
| P4 约束即谓词，生效即合取 | 一个域的有效约束集是派生基线与已接纳显式规格的并集。图被接纳，当且仅当它满足并集里每一条 ERROR 级约束（即二者合取） |
| P5 标识单调 | 字段、类型、节点与边的标识一经分配永不复用。墓碑永久 |
| P6 租户即积 | 全局状态是按租户索引的积。读与写都先取分量再操作 |
| P7 表象即折叠 | 每个旁路视图是日志前缀的折叠，前缀长度是它的水位。旁路视图不是事实源，承载它的旁路产物只拥有内容与水位 |
| P8 历史只增 | 事务时间上的记录只追加，不改写。治理清除与运维回收各自留下记录 |
| P9 派生良基 | 派生关系没有无穷下降链 |
| P10 观察有界 | 每一层向上一层暴露的是有界的摘要加可续取的句柄 |
| P11 能力覆盖 | 一条访问路径可服务，当且仅当它需要的每种能力在现行搭配里有后端声明提供。每个租户恰有一个后端担任日志角色 |
| P12 文本为底 | 空声明是合法的现行定义，它接纳文本条目。它是模型演化次序的底：从它出发只增不减的声明，接纳的东西只增不减 |

约束的局部性决定增量检查的代价。这一条从 P4 推出，对应 I-8。

## 不变式

「谁守」指领域或接缝。I-1 到 I-20 与 I-27 到 I-56 的完整陈述归它所属领域的领域页，本表只索引；I-21 到 I-26 跨领域，完整陈述在本表。有形式化件守着的，最后一列链接到对应的形式化映射。

| 编号 | 性质 | 谁守 | 形式化 |
| --- | --- | --- | --- |
| I-1 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、内核与各语言绑定的接缝 |  |
| I-2 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[边界层](../domains/access-boundary/README.md) |  |
| I-3 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md)、[protocols](verification/protocols/formal-mapping.md) |
| I-4 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-5 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md)、[protocols](verification/protocols/formal-mapping.md) |
| I-6 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)（envelope 的形状） | [metamodel](verification/metamodel/formal-mapping.md) |
| I-7 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md)、[structures](verification/structures/formal-mapping.md) |
| I-8 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-9 | 见[它所属领域](../domains/model-governance/README.md)的不变式一节 | [模型治理](../domains/model-governance/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) | [protocols](verification/protocols/formal-mapping.md)、[structures](verification/structures/formal-mapping.md) |
| I-10 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md)、[evolution](verification/evolution/formal-mapping.md) |
| I-11 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md)、[structures](verification/structures/formal-mapping.md) |
| I-12 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、契约 | [metamodel](verification/metamodel/formal-mapping.md) |
| I-13 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md) | [algebra](verification/algebra/formal-mapping.md)、[protocols](verification/protocols/formal-mapping.md) |
| I-14 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md) | [algebra](verification/algebra/formal-mapping.md)、[protocols](verification/protocols/formal-mapping.md) |
| I-15 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-16 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)（规划） |  |
| I-17 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md)、[边界层](../domains/access-boundary/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-18 | 见[它所属领域](../domains/access-boundary/README.md)的不变式一节 | 存储端口的类型结构、[边界层](../domains/access-boundary/README.md) | [algebra](verification/algebra/formal-mapping.md)、[structures](verification/structures/formal-mapping.md) |
| I-19 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md)、[structures](verification/structures/formal-mapping.md) |
| I-20 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[模型治理](../domains/model-governance/README.md) | [algebra](verification/algebra/formal-mapping.md)、[structures](verification/structures/formal-mapping.md)、[metamodel](verification/metamodel/formal-mapping.md) |
| I-21 | 真值与效用中立。系统不因真假、信念或预期效用拒绝、降级、归档或删除知识。 | engram 的边界，见 [上下文与范围](context-and-scope.md) |  |
| I-22 | 依赖单向。消费者只经已发布的契约与客户端越界，不读内部与持久化。 | 构建图，见 [分层与依赖](layers-and-dependencies.md) |  |
| I-23 | 暴露账本等式。上游的公开方法集合等于已消费的集合加带理由的豁免集合，两者不相交。 | [产品壳](../domains/product-shell/README.md) |  |
| I-24 | 至少一次派发加围栏完成，等于恰好一次可见。完成只被接受一次，过期租约持有者的写入被拒。 | 各自的协调者，见 [横切概念](cross-cutting-concepts.md#工作项租约) | [protocols](verification/protocols/formal-mapping.md) |
| I-25 | 观察即证据。任何进入知识的外部观察带可核对的回执；未经计量的调用不铸回执。 | [产品壳](../domains/product-shell/README.md)、抽取协调者 |  |
| I-26 | 回执先于状态确认。先执行外部动作再记知识的接入，只有外部动作回执成功之后才提交知识。 | [产品壳](../domains/product-shell/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-27 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[模型治理](../domains/model-governance/README.md) | [algebra](verification/algebra/formal-mapping.md)、[metamodel](verification/metamodel/formal-mapping.md) |
| I-28 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-29 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md) | [algebra](verification/algebra/formal-mapping.md)、[metamodel](verification/metamodel/formal-mapping.md) |
| I-30 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)（规划）、[投影与读面](../domains/projection-and-read/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-31 | 见[它所属领域](../domains/storage-backends/README.md)的不变式一节 | [存储后端与搭配](../domains/storage-backends/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-32 | 见[它所属领域](../domains/product-shell/README.md)的不变式一节 | [产品壳](../domains/product-shell/README.md) |  |
| I-33 | 见[它所属领域](../domains/storage-backends/README.md)的不变式一节 | [存储后端与搭配](../domains/storage-backends/README.md) |  |
| I-34 | 见[它所属领域](../domains/model-governance/README.md)的不变式一节 | [模型治理](../domains/model-governance/README.md)、[投影与读面](../domains/projection-and-read/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-35 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) |  |
| I-36 | 见[它所属领域](../domains/model-governance/README.md)的不变式一节 | [模型治理](../domains/model-governance/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-37 | 见[它所属领域](../domains/access-boundary/README.md)的不变式一节 | [边界层](../domains/access-boundary/README.md)、[投影与读面](../domains/projection-and-read/README.md) |  |
| I-38 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-39 | 见[它所属领域](../domains/storage-backends/README.md)的不变式一节 | [存储后端与搭配](../domains/storage-backends/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md) |
| I-40 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) | [algebra](verification/algebra/formal-mapping.md)、[metamodel](verification/metamodel/formal-mapping.md) |
| I-41 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[边界层](../domains/access-boundary/README.md)、[产品壳](../domains/product-shell/README.md) |  |
| I-42 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-43 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-44 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[投影与读面](../domains/projection-and-read/README.md) |  |
| I-45 | 见[它所属领域](../domains/access-boundary/README.md)的不变式一节 | [边界层](../domains/access-boundary/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-46 | 见[它所属领域](../domains/access-boundary/README.md)的不变式一节 | [边界层](../domains/access-boundary/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-47 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md)、[边界层](../domains/access-boundary/README.md) |  |
| I-48 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) |  |
| I-49 | 见[它所属领域](../domains/product-shell/README.md)的不变式一节 | [产品壳](../domains/product-shell/README.md)、契约 |  |
| I-50 | 见[它所属领域](../domains/semantic-kernel/README.md)的不变式一节 | [语义内核](../domains/semantic-kernel/README.md)、[提交与账本](../domains/commit-and-ledger/README.md)、[投影与读面](../domains/projection-and-read/README.md) |  |
| I-51 | 见[它所属领域](../domains/projection-and-read/README.md)的不变式一节 | [投影与读面](../domains/projection-and-read/README.md)、[存储后端与搭配](../domains/storage-backends/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-52 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) |  |
| I-53 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) | [protocols](verification/protocols/formal-mapping.md) |
| I-54 | 见[它所属领域](../domains/storage-backends/README.md)的不变式一节 | [存储后端与搭配](../domains/storage-backends/README.md)、[提交与账本](../domains/commit-and-ledger/README.md) |  |
| I-55 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md)、[存储后端与搭配](../domains/storage-backends/README.md) |  |
| I-56 | 见[它所属领域](../domains/commit-and-ledger/README.md)的不变式一节 | [提交与账本](../domains/commit-and-ledger/README.md) |  |

## 性能类

模块按时间花在哪里分成六类。每个模块属于哪一类，见 [分层与依赖](layers-and-dependencies.md#逐模块的语言)。

| 类 | 特征 | 代表 |
| --- | --- | --- |
| C1 计算受限，在请求路径上 | 每个请求做确定量的纯计算。延迟敏感，分配密集 | 语义内核 |
| C2 IO 受限，交互延迟 | 时间花在等存储 | 提交、读、模型治理 |
| C3 IO 受限，吞吐 | 时间花在等外部供应商。要重试、限流、背压 | 投影，尤其是向量；原件的分块读写 |
| C4 编排，长时 | 一次运行以分钟到小时计，被模型调用支配 | 抽取、批量导入 |
| C5 启动延迟敏感 | 每次调用都是一个新进程 | 命令行、宿主钩子 |
| C6 交互界面 | 运行在浏览器里 | 控制台 |
