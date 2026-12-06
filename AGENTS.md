# `omne-selfound-lite` 的 agent 入口

这份文件给出项目的心智模型、知识的位置、硬边界与按任务展开的入口。精确的承诺归它链接的拥有者，这里只是导航。

## 项目心智模型

这个系统是一台**带治理的图重写机**。它的全部工作是判定一个函数：给定现行状态与一批变更请求，输出「接受并给出效果」或「拒绝并给出违反项」。存储记下被接受的效果，投影把效果折叠成别的形状，检索读这些形状。

写知识模型的一方是持续运行的 AI agent。agent 写领域本体；底座提供一个最小的、内容中立的元模型，加一套能机械判定「这次改写安不安全、代价多大」的演化规则。底座存的是带来源的断言，不裁决断言的真假与效用。

## 系统的最简模型

```text
内核     = 给定视图与批次，输出接受（带效果）或拒绝（带违反项），纯计算
现行图   = fold(应用, 空, 日志)                        日志追加就是提交点
旁路视图 = fold(投影, 空, 日志的前 w 条)                w 是这个视图的水位
```

三行对应三组责任：[语义内核](docs/domains/semantic-kernel/README.md)拥有第一行，[提交与账本](docs/domains/commit-and-ledger/README.md)拥有第二行，[投影与读面](docs/domains/projection-and-read/README.md)拥有第三行。组成、分层与依赖方向见[结构与责任](docs/architecture/structure.md)与[分层与依赖](docs/architecture/layers-and-dependencies.md)。

## 心智模型要点

- **裁决先于效果。** 先在叠加视图上算出裁决，接受了才追加日志。被拒的请求不留任何痕迹。恢复只有重做，没有补偿。
- **裁决只有一份实现。** 别的语言要用它就调用它，不重写它。
- **约束生效就是合取。** 派生基线与显式规格都生效，任何声明都不能削弱基线。放宽安全，收紧要查已有数据。
- **就绪是水位谓词，不是状态标志。** 读带着位置令牌，视图没追平就具名拒绝。
- **隔离是类型的结构。** 全局状态按租户分量存取，没有不带租户的读写。
- **每个结果都可辨。** 写的结果只有已应用、重放、拒绝、冲突、不可服务。没有静默空操作。
- **面向 agent 的出口有界。** 截断要明说，并给出续取的途径。

这些要点是[驱动因素与约束](docs/architecture/drivers-and-constraints.md)的短投影，条文以那一页为准。

<!-- BEGIN:pqw-skills-resident-card -->

## 做事方式

一个前提，两句总纲，九个想法，一个立场。正文在同名技能里，记不清就加载。

**你不是人。** 人的做法是对人的成本最划算的做法：人读码、建模慢，跑实验时可以去做别的。你正相反：读、盘点、建模、推导快，一次运行让整个回路停下来等，发现得越晚，返工越挤占上下文。所以能读能算的不跑，能一次盘全的不逐个撞。你也有比人更重的短处：自评不可靠，会把猜的说成知道的，规则错了也照做。所以证据要确定，回看要独立，规则要懂原因。

前提的展开在技能 `single-session-dev-flow` 的「你不是人」一页；每个想法的技能里另有一节「人会怎样做」。

**少即是多。** 少的是范围与产出，不是验证：差异之外不做，同一个结构只设计一次，一类问题只修一次，能自己做的不转手。管拆、找差异、升维、转手。

**慢即是快。** 慢的是不可逆的和决定后面很多步的地方，不是所有地方：先定形再写，先暴露再推进，先对再好，先有证据再说完成，先查再定。管定形、早暴露、建、证、问。

- **拆。** 先找独立变化的量和各自的拥有者，交叉成表逐格看，同一个结构只设计一次。`think-orthogonal`
- **找差异。** 先写它应该是什么样，再看它现在是什么样。差异就是全部工作，不多做。`think-ought-vs-is`
- **升维。** 回到第一性原理：要守的性质、必须做的功、下限、归属。看导数，不只看值：斜率与曲率，这一类以什么速率出现、什么在产生它。在最划算的那一阶动手，往上升要有证据。`think-higher-order`
- **定形。** 碰到状态与操作先写全化表，翻成领域模型和对象模型，再写代码。`think-model-first`
- **早暴露。** 先列会让后面白做的假设，每条放到最早、最便宜能推翻它的那一层：推导与模型、类型与静态检查、性质测试、先红的用例、影子运行、真实系统，并且先建。能读能算的不跑；要跑先写预测，一次分开全部候选。`think-expose-early`
- **建。** 先做对，再专门做好一轮。好不好看结构读数、差分变异和品味核对单。`think-right-then-well`
- **证。** 每个结论带证据，或者标明是推出来的、猜的。证据要真的检验了它声称检验的东西。`think-evidence`
- **转手。** 写不下来的上下文用得多的事自己做；决定后面很多步的事放在每一步都看得见的回路里；一块多大由接的一方验得完多少定。`think-closed-loop`
- **问。** 没说清的地方先分清归谁：事实先读、先算，读不出再跑，惯例去查，偏好归人。人不在时两种读法都满足，或选限制更少的一种，收在一处并明说。不猜。`think-unknowns`
- **对人。** 看到需求不清、不值得做，或一程大过人验得完的量，说一次，带依据和建议。人催进度而约定的验证还没跑完，也说一次：还要多久，卡在哪。人定了就照做。`candid-friend`

<!-- END:pqw-skills-resident-card -->

## 知识放哪

约束后来的 agent 的只有四样：架构与领域的边界（[架构](docs/architecture/README.md)、[领域](docs/domains/README.md)），规格，静态检查，形式化证明。源码已经表达的不另写文档。

- 规格：成员出现之前，一个领域的规格就是它的领域页 `docs/domains/<领域>/README.md`。成员出现之后，规格随成员，放在成员目录的 `SPEC.md`，领域页只留边界与导航。
- 形式化件：在 [`docs/architecture/verification/`](docs/architecture/assurance.md) 下，每个目录一份 `formal-mapping.md`。一条性质有形式化件守着时，正文只写一句话并链接过去。
- 统一语言：[`.meta_harness/design/ubiquitous_language/`](.meta_harness/design/ubiquitous_language/README.md)。先有词条，再动正文。
- 一程自己用的材料留在工作树的 `tmp/<任务>/`，不提交。

信息的源头只有一处：改承诺先改它的拥有者，再改引用它的地方。不造空包，不为还没有的成员写规格。

## 研发流程

大改动（新增领域、跨领域纵线、子系统重构）走 pqw `single-session-dev-flow`。小修、原型、诊断按它的「不够格」一节处理。流程的环节与做法只归 pqw 各技能，本仓库只在下面的接入节给出命令与位置。

## 研发品味

- **先做对，再做好。** 第一版只要求行为正确与接口稳定；优化在有了测量之后做，测量在有了真实负载之后做。
- **可逆的直接做，不可逆的先写下来。** 数据格式、公开类型、事件语义属于不可逆；进 PR 之前先在 issue 里写清代价与替代。
- **能写成检查的不写成句子。** 一条规则如果能在 T0 到 T3 里机械判定，就写成检查；正文只留一句指向它。
- **一处事实一个源头。** 新机制先问能不能减到已有原语，再问它给哪一层加了协调成本。减不掉的，写进拥有者的正文。
- **不造空包、不写占位。** 没有第一个真实类型的目录不建；没有行为的模块不拆。

## pqw-skills 接入

pqw 技能里写「从项目接入点取」的地方都读这一节。写「未提供」的格，技能跳过该步并在交付声明里写明。

| 槽位 | 本仓库的值 |
| --- | --- |
| 类型检查与 lint 命令 | `python3 scripts/check.py --tier t1`。各语言跑什么见该脚本；没有源码的树报 SKIP，不算通过 |
| 改动成员的合入检查 | `python3 scripts/check.py --all --strict`。分层与每层的判据见[保证](docs/architecture/assurance.md#检查与测试的层级) |
| 基线失败清单怎样取 | 改动之前跑 `python3 scripts/check.py --all --strict --no-fail-fast`，把红色行原样贴进 PR 评论；改动之后同一条命令不得多出红行 |
| 影响面怎样算到用例文件 | 用例按层放在 `tests/<层>/`，契约用例按领域命名文件。改动沿[分层与依赖](docs/architecture/layers-and-dependencies.md)的依赖方向向下展开到调用方的用例；跨语言改动按接缝所在的领域页确认 |
| 结构读数的覆盖率文件、范围与带位线 | 文件 `coverage.xml`；范围与带位线都在 `pyproject.toml` 的 `[tool.coverage.run]` 与 `[tool.coverage.report]` |
| 差分变异的范围与点名文件 | 契约测试自己在文件头写明守哪条性质、去掉哪个检查会红。形式化件的变异由 `scripts/check_lean_mutants.py` 点名 |
| 文档检查命令 | `python3 scripts/check.py --tier t0` |
| 文档写作规则 | 加载 pqw `clear-writing`，照它的规则写 |
| 三层正式文档的位置 | 项目要求 `docs/requirements.md`；架构 `docs/architecture/`；领域 `docs/domains/`；规格见上面的「知识放哪」 |
| 统一语言与领域对象的位置 | `.meta_harness/design/ubiquitous_language/README.md`。哪些词是对象看词条的「形态」一列 |
| 形式化工具链与声明边界 | Lean 4、TLC、Alloy、pyshacl、Z3，环境见 [CONTRIBUTING](CONTRIBUTING.md#形式工具链)；复跑 `scripts/check_formal.sh`；声明边界见[质量与符合性](docs/architecture/assurance.md) |
| spec 与 plan 的项目模板 | pqw 自带模板 |
| 项目专有的清理项 | `tmp/<任务>/`；各形式化件目录下的 `out/` |
| 验收处 | PR 评论 |
| 子代理的模型与档位政策 | 按 pqw `delegate-brief` 的表定档 |
| 交接信息包与路线图放哪 | GitHub issue 正文 |
| 跨会话协调用什么 | GitHub issue |
| 不做与推迟的记录放哪 | GitHub issue，带「不做」或「推迟」标签；部件与原因写进正文的拥有者，不留在 issue 里 |
| 常驻卡片 | 本文件「做事方式」一节，取自 pqw 的 `resident-card.md`，`scripts/check_docs.py` 核逐字相同，不手改 |
| pqw 的版本 | 子模块 `.meta_harness/agents/vendor/pqw-skills` 钉住的提交 |

## 信息权威与演进边界

用户明确的新要求优先于历史交接。评审、文件存在和检查通过都不能授予接受。架构与领域正文以仓库里已提交的版本为准。

源与源冲突、或正文与形式化件冲突时，报告具体反例和影响，只暂停依赖它的部分，交拥有者裁定。不从实现反推目标。模型与证明的结论带着它的前提与上界，见[质量与符合性](docs/architecture/assurance.md)。

## 署名与分支

负责的人承担最终内容、来源和验证责任。提交的作者与 committer 只有实际负责的人；agent 不进 GitHub 协作者，不做作者，也不做共同作者。人类署名、用户名分支与 `Harness`、`Agent-Role` 来源 trailer 的唯一规则归[贡献交付](CONTRIBUTING.md#形成可审阅的交付)，由 `scripts/check_commits.py` 拦作者式工具署名。

合入前在分支上跑 `python3 scripts/check.py --all --strict`，把结果原样贴进 PR 评论。合入即接受这一版的正文与检查。

## 按任务展开

| 当前判断 | 加载入口与停止点 |
| --- | --- |
| 开工前建立系统图景 | 上面的最简模型与要点；要展开时从[架构入口](docs/architecture/README.md)与[领域入口](docs/domains/README.md)进。找到本次责任就停 |
| 新要求、系统边界或跨领域保证 | 从[项目要求](docs/requirements.md)、[架构](docs/architecture/README.md)、[领域](docs/domains/README.md)定位拥有者，只展开本次必要输入 |
| 设计或改动一个领域 | 读它的领域页。碰到状态与操作先看页里的全化表 |
| 改动一条有形式化件守着的性质 | 读对应的 `formal-mapping.md`，改完复跑 `scripts/check_formal.sh` |
| 要用到某个概念，或要引入新概念 | [统一语言](.meta_harness/design/ubiquitous_language/README.md) |
| 文档、AGENTS 或技能维护 | 文档加载 pqw `clear-writing`，AGENTS 加载 pqw `write-agents-md`；改了锚点或路径之后跑文档检查 |
| 环境、提交与评审 | [CONTRIBUTING](CONTRIBUTING.md) |
