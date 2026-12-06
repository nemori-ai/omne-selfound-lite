# 认知域

本页回答：认知域拥有什么，它怎样借 engram 表达认知，以及它必须守住什么。

## 总体架构

认知域是 engram 之上的一个声明式领域，由一份声明包和一组语义动作组成。它处在领域消费者层，位于边界层之上、产品壳之下。分层见 [layers-and-dependencies.md](../../architecture/layers-and-dependencies.md)，协作见 [structure.md](../../architecture/structure.md)。

认知域不持有图。它的所有读写都经 engram 的契约与 web client 完成。

## 领域边界

认知域拥有：

- 声明包，即认知所用的类型、关系与规则的声明。
- 语义动作，即每个动作展开成的批次。

认知域不拥有：

- 图与日志。它们属于 engram。
- 对批次的裁决。裁决属于[语义内核](../semantic-kernel/README.md)。

认知域只认识 engram 的契约与 web client，不导入 engram 的内部。plugin 依赖认知域，认知域不依赖 plugin。

## 心智模型

认知域的类型名对内核是不透明的字符串。内核不懂认知的含义，只按声明包给出的约束与谓词裁决。

认知记录靠依据成立。一条记录是否有根，由它的依据路径是否终止于当前有效证据决定。有根是一个归纳定义的谓词：能归纳地追到当前有效证据的记录有根，其余没有。

## 应然设计

每个语义动作必须展开成一个批次。动作的前置谓词与后置谓词由批次携带，由内核在同一次裁决里求值。

本页不规定声明包的内容。

## 原则与约束

- 一个语义动作全有或全无。它展开成一个批次，前后置谓词都在同一次裁决里求值。拒绝归内核的裁决，原子性由[提交与账本](../commit-and-ledger/README.md)承担。
- 证据先被接纳，认知后被巩固。巩固是另一批写。巩固失败不毁证据，规则见[产品壳](../product-shell/README.md)。
- 认知域不持有图，不绕过契约访问 engram。

## 不变式

**I-20 派生有根。** 每个现行认知记录至少有一条有限、无环、终止于当前有效证据的依据路径。违反时，证据撤回之后推断仍以现行身份出现。守它的是认知域与语义内核的良基检查。

有根的四条性质由形式化件守着：派生关系良基时每个元素都有根；有根对有效性单调；撤回是非单调的，撤掉一条证据会让下游失根；环不能自证。对应关系见 [algebra/formal-mapping.md](../../architecture/verification/algebra/formal-mapping.md) 与 [structures/formal-mapping.md](../../architecture/verification/structures/formal-mapping.md)。
