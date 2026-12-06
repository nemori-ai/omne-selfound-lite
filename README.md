# omne-selfound-lite

`omne-selfound-lite` 是 omne-engram 的重写：一个带治理的知识底座，也是产品本身。它给 AI agent 自主演化与管理知识和数据本体的能力。agent 从一段无结构的文本或一个原件起步，按自己的需要立出实体、关系与约束，表征任意复杂领域的知识结构；底座机械地判定每一次写入与每一次演化是否合规，并把结果存住。

存储是为了更好地读和使用。每一种存储形态、写路径与后端能力都要指向它使能的读；读的结果有界、可引用、可续取。

文本与原件是一等知识：文本按路径管理；原件按内容摘要寻址，字节不可改写；抽取产物指回原件的确切版本与区间，不替换原件。结构长在它们之上。知识的保留、血缘与可读范围由域声明。

产品对外有两张面：MCP 面向任意 agent 宿主，plugin 面向 `omne-harness-lite`。存储后端经声明接入，可以组合与替换。产品里只有这一个知识底座。

人和 agent 使用同一套正文：[项目要求](docs/requirements.md)、[系统架构](docs/architecture/README.md)、[领域责任](docs/domains/README.md)。agent 从 [AGENTS.md](AGENTS.md) 进入，参与者从 [CONTRIBUTING.md](CONTRIBUTING.md) 进入。
