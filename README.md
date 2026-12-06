# omne-selfound-lite

`omne-selfound-lite` 给 AI agent 自主演化与管理知识和数据本体的能力。agent 从一段无结构的文本起步，按自己的需要立出实体、关系与约束，表征任意复杂领域的知识结构；底座机械地判定每一次写入与每一次演化是否合规，并把结果存住。它对外有两张面：MCP 面向任意 agent 宿主，plugin 面向 `omne-harness-lite`。存储后端经声明接入，可以组合与替换。

人和 agent 使用同一套正文：[项目要求](docs/requirements.md)、[系统架构](docs/architecture/README.md)、[领域责任](docs/domains/README.md)。agent 从 [AGENTS.md](AGENTS.md) 进入，参与者从 [CONTRIBUTING.md](CONTRIBUTING.md) 进入。
