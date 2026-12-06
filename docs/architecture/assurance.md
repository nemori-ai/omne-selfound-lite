# 保证：证据与有效范围

本页回答：每条不变式由什么守，守到什么范围为止，哪些东西没有被证明。

## 保证的分工

一条性质只落在一处。能被形式化件或静态检查守住的，规格里只留一句话指向它，不再留文字版。

| 不变式 | 守它的东西 | 件 |
| --- | --- | --- |
| I-3、I-9、I-14、I-24 | TLA+ 规格，在有限规模内检查协议次序 | [`protocols/`](verification/protocols/formal-mapping.md) |
| I-4、I-5、I-7、I-8、I-10、I-11、I-13、I-15、I-17、I-18、I-19、I-27、I-28、I-29、I-30、I-31 | Lean 定理，对任意规模成立 | [`algebra/`](verification/algebra/formal-mapping.md) |
| I-12 | 形状图的自校验 | [`metamodel/`](verification/metamodel/formal-mapping.md) |
| I-27、I-29 | 文本条目的形状与一个零声明域的合法样例 | [`metamodel/`](verification/metamodel/formal-mapping.md) |
| I-1、I-22 | 静态检查：构建图里只有一份语义内核；依赖方向检查 | [layers-and-dependencies.md](layers-and-dependencies.md) |
| I-23 | 静态检查：暴露账本的反射闸 | [`product-shell`](../domains/product-shell/README.md) |
| I-32 | 契约测试：同一个请求经两张面得到同一个裁决 | [`product-shell`](../domains/product-shell/README.md) |
| I-33 | 契约测试：端口符合性用例与隔离契约，每种后端跑同一套 | [`storage-backends`](../domains/storage-backends/README.md) |
| I-2、I-6、I-16 | 规格，由类型守：穷尽的和类型，envelope 的必填字段 | [`semantic-kernel`](../domains/semantic-kernel/README.md) |
| I-20、I-21、I-25、I-26 | 规格，写在各自领域页 | [`cognition`](../domains/cognition/README.md)、[`evaluation`](../domains/evaluation/README.md)、[`procedural-runtime`](../domains/procedural-runtime/README.md) |

Alloy 的结构模型与 SHACL 形状补充其中几条：有界的反例实例见 [`structures/`](verification/structures/formal-mapping.md)，演化分类与约束合取的判定见 [`evolution/`](verification/evolution/formal-mapping.md)。

## 检查与测试的层级

检查按代价从便宜到贵分八层。一次改动从 T0 往下跑，前一层红就停；合入跑全部。

| 层 | 回答什么 | 红的样子 |
| --- | --- | --- |
| T0 设计 | 链接与锚点、常驻卡片、领域页的六个标题、统一语言表、AGENTS 必填节 | 任何一项不符 |
| T1 静态 | 格式、lint、类型、依赖方向 | 任何一条诊断 |
| T2 负对照 | 每条检查在故意破坏的副本上确实会红 | 有一条检查在该红时没红 |
| T3 形式化正模型 | 定理成立，规格没有未预期的反例 | 任一模型失败 |
| T4 单元与性质 | 纯逻辑的行为与生成式性质 | 任一用例失败 |
| T5 契约 | 公开接缝上的行为 | 同上 |
| T6 集成 | 对真实存储与真实进程的行为 | 同上 |
| T7 端到端 | 从对外入口走完一条纵线，含恢复演练 | 同上 |

T2 先于 T3。一条检查必须先在坏输入上红过，它在好输入上的绿才作数。负对照失败时先修对照，再看正模型。

每条契约测试写明它守哪条性质，以及去掉哪个检查会让它红。没有对应契约测试的模型结论不算落实，见下一节。

一层的用例目录还不存在时，该层报 SKIP，不算通过。目录在但没有用例时报 EMPTY；严格模式下 EMPTY 是失败。两种都不许混进绿。

各层用哪些工具、命令怎么写、版本怎么钉，归 [CONTRIBUTING](../../CONTRIBUTING.md)；本页只规定层、判定与顺序。形式化件的版本钉在各自工程文件里，升级它们要复跑 T3。

## 模型与代码的对接

每条模型结论必须有一条在真实代码上跑的契约测试与它对应。契约测试写明去掉哪个检查它会变红。没有对应测试的模型结论，不算已落实。

模型说的是抽象的设计，不说某份实现满足什么。代码是否精化了模型，只由这些契约测试回答。

## 有效范围

- TLA+ 与 Alloy 的结论只在给定规模内成立：两到三个事务、两到三条日志、两个工作者、五到六个节点。它们用来找反例和排除协议层面的设计错误，不是无界证明。无界的部分由 Lean 承担。
- Lean 的定理是关于抽象定义的。它们说应然的设计满足什么，不说代码满足什么。
- 提交协议里先写后查的对照配置，依据对该协议的静态阅读，没有做故障注入。它说明的是这个抽象协议有缺口。
- SHACL 的 S7 用的是比规格更严的全称读法：到每个可达原始证据的每条路径上的节点都要有效。精确的存在式读法需要递归，SHACL 加 SPARQL 属性路径表达不了。S7a 刻画的是「直接来源必须是原始证据」，不是深度一依据规则。深度一规则由 Lean 的 `DepthOne` 与 Alloy 的 `depthOneActive` 刻画。

## 没有证明的东西

- 实现是否精化了这些定义，要靠契约测试，以及以后可能在代码上跑的验证器。
- 性能没有被证明。增量判据的代价类可以从定理的形状读出，数值要测量。
- 认知层的语义，如置信度、矛盾、衰减，不在形式化件之内。engram 不裁决真假与效用（I-21），认知层的这些机制只有规范。
- CEL 表达式的语义没有被形式化。第二层约束在模型里只被当作一个谓词。
- 哈希的抗碰撞性是假设。
- 日志角色的迁移协议没有建模。它的规则只有规格。
- 一种后端的声明是否如实，不由模型回答，由端口符合性用例回答。模型只说声明如实时规划满足什么。
- 不靠模型守的不变式，靠构建结构、依赖方向检查、反射闸、差分符合性套件与评审。

复跑方式与所需工具见 [`scripts/check_formal.sh`](../../scripts/check_formal.sh) 的用法说明。
