# 产品壳

本页回答：plugin 作为产品壳负责什么，它与认知域和 engram 怎样分工，以及巩固与暴露必须遵守什么规则。

## 总体架构

产品壳是 plugin 与控制台。plugin 是本地守护进程，职责是：

- 监督子服务。
- 提供两个 MCP 工具。
- 运行 procedure gate。
- 运行 spool。
- 协调巩固。
- 提供控制台接口。

agent 宿主与控制台前端经 plugin 使用系统。plugin 依赖[认知域](../cognition/README.md)与 engram 的契约及 web client。分层见 [layers-and-dependencies.md](../../architecture/layers-and-dependencies.md)，协作见 [structure.md](../../architecture/structure.md)。

## 领域边界

产品壳拥有：

- 两个 MCP 工具构成的工具面。
- procedure gate、spool、巩固协调者与控制台接口。

产品壳不拥有图、日志与认知的语义。这些属于 engram 与认知域。

产品壳只经两个 web client 与已发布的契约访问下层，不导入它们的内部。

## 心智模型

本页不规定。

## 应然设计

工具面的写回执必须带位置。读可以带位置令牌。位置与位置令牌的含义见[统一语言](../../../.meta_harness/design/ubiquitous_language/README.md)，读的准入规则见[投影与读面](../projection-and-read/README.md)。

本页不规定 procedure gate、spool 与控制台接口的内部设计。

## 原则与约束

- 证据与巩固分离。证据先被接纳，巩固是另一批写。
- 巩固失败不毁证据。证据留在窗口里，重跑时仍可被巩固。失败归巩固协调者。
- 上游公开的方法必须在已消费、带理由的豁免两者之中恰好出现一次。
- 工作项可以重复派发，完成只被接受一次。租约规则见 [cross-cutting-concepts.md](../../architecture/cross-cutting-concepts.md)。

## 不变式

**I-23 暴露账本等式。** 上游公开方法的集合，等于已消费集合并上带理由的豁免集合，两者不相交。违反时，能力停在链的中段而无人知晓。守它的是 plugin，由反射闸检查。

**I-24 至少一次派发加围栏完成，等于恰好一次可见。** spool、投影、评测主干的工作项可以重复派发。完成只被接受一次，过期租约持有者的写入被拒。守它的是各自的协调者，在 plugin 里是 spool。它由 TLA+ 模型守着，见 [protocols/formal-mapping.md](../../architecture/verification/protocols/formal-mapping.md)。
