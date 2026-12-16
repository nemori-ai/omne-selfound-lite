# 保证：证据与有效范围

本页回答：每条不变式由什么守，守到什么范围为止，哪些东西没有被证明。

## 保证的分工

一条性质只落在一处。能被形式化件或静态检查守住的，规格里只留一句话指向它，不再留文字版。

| 不变式 | 守它的东西 | 件 |
| --- | --- | --- |
| I-3、I-9、I-14、I-24、I-53 | TLA+ 规格，在有限规模内检查协议次序 | [`protocols/`](verification/protocols/formal-mapping.md) |
| I-4、I-5、I-7、I-8、I-10、I-11、I-13、I-15、I-17、I-18、I-19、I-20、I-27、I-28、I-29、I-30、I-31、I-34、I-38、I-39、I-40 | Lean 定理，对任意规模成立 | [`algebra/`](verification/algebra/formal-mapping.md) |
| I-12 | 形状图的自校验 | [`metamodel/`](verification/metamodel/formal-mapping.md) |
| I-20、I-27、I-29 | 派生、文本与路径的形状，以及一个零声明域的合法样例 | [`metamodel/`](verification/metamodel/formal-mapping.md) |
| I-38、I-40 | 原件与抽取产物的形状：摘要、来源版本、区间、回执 | [`metamodel/`](verification/metamodel/formal-mapping.md) |
| I-1、I-22 | 静态检查：构建图里只有一份语义内核；依赖方向检查 | [layers-and-dependencies.md](layers-and-dependencies.md) |
| I-23 | 静态检查：暴露账本的反射闸 | [`product-shell`](../domains/product-shell/README.md) |
| I-32 | 契约测试：同一个请求经两张面得到同一个裁决 | [`product-shell`](../domains/product-shell/README.md) |
| I-33 | 契约测试：端口符合性用例与隔离契约，每种后端跑同一套 | [`storage-backends`](../domains/storage-backends/README.md) |
| I-2、I-6、I-16 | 规格，由类型守：穷尽的和类型，envelope 的必填字段 | [`semantic-kernel`](../domains/semantic-kernel/README.md) |
| I-21、I-25、I-26、I-35、I-36、I-37、I-41 | 规格，写在各自领域页；清除与策略的传播由契约测试核对 | [`product-shell`](../domains/product-shell/README.md)、[`commit-and-ledger`](../domains/commit-and-ledger/README.md)、[`access-boundary`](../domains/access-boundary/README.md) |
| I-42、I-43、I-44、I-45、I-46、I-47、I-48、I-49 | 规格，写在各自领域页；区间编辑与区间换算由性质测试核对，其余由契约测试与端口符合性用例核对 | [`semantic-kernel`](../domains/semantic-kernel/README.md)、[`commit-and-ledger`](../domains/commit-and-ledger/README.md)、[`projection-and-read`](../domains/projection-and-read/README.md)、[`access-boundary`](../domains/access-boundary/README.md)、[`storage-backends`](../domains/storage-backends/README.md)、[`product-shell`](../domains/product-shell/README.md) |
| I-50、I-51、I-52 | 规格，写在各自领域页；结构的地址与边由性质测试核对，状态视图与记录的原样存取由端口符合性用例核对，旧格式的记录由逐版读回的比对核对 | [`semantic-kernel`](../domains/semantic-kernel/README.md)、[`projection-and-read`](../domains/projection-and-read/README.md)、[`commit-and-ledger`](../domains/commit-and-ledger/README.md)、[`storage-backends`](../domains/storage-backends/README.md) |
| I-54、I-55、I-56 | 规格，写在各自领域页；密钥的三种答复由端口符合性用例核对，权威副本里没有明文由对写下的字节的扫描核对，清除对重放封闭由增量折叠与从头折叠的差分性质测试核对 | [`storage-backends`](../domains/storage-backends/README.md)、[`commit-and-ledger`](../domains/commit-and-ledger/README.md) |

Alloy 的结构模型与 SHACL 形状补充其中几条：有界的反例实例见 [`structures/`](verification/structures/formal-mapping.md)，演化分类与约束合取的判定见 [`evolution/`](verification/evolution/formal-mapping.md)。

## 检查与测试的层级

检查按代价从便宜到贵分八层。一次改动从 T0 往下跑，前一层红就停；合入跑全部。

| 层 | 回答什么 | 红的样子 |
| --- | --- | --- |
| T0 设计 | 链接与锚点、常驻卡片、领域页的六个标题、统一语言表、AGENTS 必填节 | 任何一项不符 |
| T1 静态 | 格式、lint、类型、依赖方向；plugin 只有数据成员，它的文本与会话说明同源；每个存储适配器调用了它担任的角色的符合性套件，它的声明与它实现的端口一致 | 任何一条诊断 |
| T2 负对照 | 每条检查在故意破坏的副本上确实会红 | 有一条检查在该红时没红 |
| T3 形式化正模型 | 定理成立，规格没有未预期的反例 | 任一模型失败 |
| T4 单元与性质 | 纯逻辑的行为与生成式性质 | 任一用例失败 |
| T5 契约 | 公开接缝上的行为 | 同上 |
| T6 集成 | 对真实存储与真实进程的行为 | 同上 |
| T7 端到端 | 从对外入口走完一条纵线，含恢复演练；在每一种存储搭配上各走一遍，只看某个后端自己文件的用例在别的搭配上跳过并报出个数 | 同上 |

T2 先于 T3。一条检查必须先在坏输入上红过，它在好输入上的绿才作数。负对照失败时先修对照，再看正模型。

每条契约测试写明它守哪条性质，以及去掉哪个检查会让它红。没有对应契约测试的模型结论不算落实，见下一节。

一层的用例目录还不存在时，该层报 SKIP，不算通过。目录在但没有用例时报 EMPTY；严格模式下 EMPTY 是失败。两种都不许混进绿。

各层用哪些工具、命令怎么写、版本怎么钉，归 [CONTRIBUTING](../../CONTRIBUTING.md)；本页只规定层、判定与顺序。形式化件的版本钉在各自工程文件里，升级它们要复跑 T3。

## 模型与代码的对接

每条模型结论必须有一条在真实代码上跑的契约测试与它对应。契约测试写明去掉哪个检查它会变红。没有对应测试的模型结论，不算已落实。

模型说的是抽象的设计，不说某份实现满足什么。代码是否精化了模型，只由这些契约测试回答。

## 结构读数与差分变异

读数和变异是改进的输入，不是门禁：`scripts/check.py` 不跑它们，它们也不决定合入。它们回答两个检查答不出的问题：哪一段代码又复杂又没被走到；哪一条行为没有任何用例能发现它坏了。

- **结构读数**由 `scripts/quality_read.py` 产出。它把 `cargo llvm-cov` 的逐行执行计数与 `rust-code-analysis-cli` 的逐函数圈复杂度、认知复杂度按文件与行区间连起来，算 CRAP 并列出最高的若干函数。覆盖率来自 Rust 测试；端到端套件另起的进程不并入报告，`engram-mcp` 与 `engramd` 因此在读数里标为未插桩。
- **差分变异**由 `cargo-mutants` 按文件跑。契约测试在文件头写明去掉哪个检查会红；变异体存活说明用例没有覆盖到那处判断。存活的变异体逐条处置：补用例、说明它等价、或记为已知缺口。
- **节拍**是每片收口读一次关键位置，一程末做一次全量读数，再做一轮集中优化。不为读数本身优化，也不把读数写成通过或不通过。

## 有效范围

- TLA+ 与 Alloy 的结论只在给定规模内成立：两到三个事务、两到三条日志、两个工作者、一次回收与至多三次崩溃、五到六个节点。它们用来找反例和排除协议层面的设计错误，不是无界证明。无界的部分由 Lean 承担。
- Lean 的定理是关于抽象定义的。它们说应然的设计满足什么，不说代码满足什么。
- 提交协议里先写后查的对照配置，依据对该协议的静态阅读，没有做故障注入。它说明的是这个抽象协议有缺口。
- SHACL 的 S7 用的是比规格更严的全称读法：到每个可达原始证据的每条路径上的节点都要有效。精确的存在式读法需要递归，SHACL 加 SPARQL 属性路径表达不了。S7a 刻画的是「直接来源必须是原始证据」，不是深度一依据规则。深度一规则由 Lean 的 `DepthOne` 与 Alloy 的 `depthOneActive` 刻画。

## 没有证明的东西

- 实现是否精化了这些定义，要靠契约测试，以及以后可能在代码上跑的验证器。
- 性能没有被证明。增量判据的代价类可以从定理的形状读出，数值要测量。
- 置信度、矛盾、衰减这类消费者域的语义不在形式化件之内。engram 不裁决真假与效用（I-21），这些机制只有规范。
- CEL 表达式的语义没有被形式化。第二层约束在模型里只被当作一个谓词。
- 区间编辑的重定位与区间换算没有被形式化，成组提交与写者租约也没有。前者的结论来自对任意输入的性质测试，后者来自契约测试与端口符合性用例。
- 哈希与内容摘要的抗碰撞性是假设。字节的持久性、备份与复制不由模型回答，由内容角色的端口符合性用例与恢复演练回答。
- 加密与密钥销毁没有被形式化。密文在没有密钥时不可读是所用算法的假设。清除的彻底性由契约测试、对后端文件的扫描与后端的清除能力回答；文件系统与介质上的残留不在回答之内。
- 抽取处理器对媒体的语义没有被形式化。模型只说抽取产物的依据形状，不说 OCR 或转写是否正确。
- 媒体格式、编解码与浏览器呈现不在模型范围内。
- 回收协议的次序有模型：写基线、追加回收记录、删前缀三步在崩溃与并发的备份下的次序。基线的内容对不对不由模型回答，由「基线加它之后的记录折叠出同一个现行状态」的比对回答。备份能不能恢复由恢复演练回答。
- 日志角色的迁移协议没有建模。它的规则只有规格。
- 一种后端的声明是否如实，不由模型回答，由端口符合性用例回答。模型只说声明如实时规划满足什么。
- 两张面语义相同不由模型回答，靠构造：plugin 不带代码，只声明同一个接入点；文本走样由 T1 守。
- agent 能否只凭面上给出的说明与自述用好这块存储，不由模型回答，由真实 agent 场景回答：同一场景连跑三次，至少两次成立。
- 不靠模型守的不变式，靠构建结构、依赖方向检查、反射闸、差分符合性套件与评审。

复跑方式与所需工具见 [`scripts/check_formal.sh`](../../scripts/check_formal.sh) 的用法说明。
