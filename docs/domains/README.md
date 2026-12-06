# 领域与能力责任

本区说明责任怎样分工、领域之间怎样协作、精确的承诺由谁维护。先从任务找到责任，再展开那个领域的页面。

## 责任入口

| 阅读组 | 入口 |
| --- | --- |
| 知识底座的核心 | [语义内核](semantic-kernel/README.md)、[提交与账本](commit-and-ledger/README.md)、[投影与读面](projection-and-read/README.md)、[模型治理](model-governance/README.md) |
| 知识底座的边界 | [访问边界](access-boundary/README.md)、[存储后端与搭配](storage-backends/README.md) |
| 底座之上的领域 | [认知](cognition/README.md) |
| 产品的两张面 | [产品壳](product-shell/README.md) |
| 底座的消费者 | [过程运行时](procedural-runtime/README.md) |
| 评测 | [评测](evaluation/README.md) |

这些是初始的责任入口，不是固定数量的包、服务或进程。新责任按知识与维护的需要增加。

## 每个领域页装什么

每个领域页用同样的六个标题：总体架构、领域边界、心智模型、应然设计、原则与约束、不变式。碰到状态与操作的领域，全化表放在「应然设计」里。

一条不变式有形式化件守着时，页面只写一句话并链接到对应的 `formal-mapping.md`。不变式的全表与各自的拥有者在[驱动因素与约束](../architecture/drivers-and-constraints.md)。

## 向下阅读与唯一源

[系统架构](../architecture/README.md)拥有全系统的约束，本区细化到每个领域的角色、事实归属、允许的依赖与公开的协作。

领域页说明设计要承接的契约，不推测实现已经满足。成员出现之前，领域页就是这个领域的规格。成员出现之后，公开类型、完整的行为契约与验证资源归成员自己的 `SPEC.md`，领域页只留边界与导航。还没有成员时不造空包。

词的精确含义归[统一语言](../../.meta_harness/design/ubiquitous_language/README.md)。
