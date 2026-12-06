# Meta Harness

这个工作区放两类东西：研发 agent 用的外部技能集的钉住版本，与本项目的统一语言。

项目要求、系统架构与领域责任的正文在仓库的 [`docs/`](../docs/architecture/README.md) 下，不在这里。

## 工作区结构

```text
.meta_harness/
├── README.md / AGENTS.md / CLAUDE.md
├── design/
│   └── ubiquitous_language/   同一个概念只有一个词
└── agents/
    ├── pqw/contract-version   接入约定的版本
    └── vendor/pqw-skills/     子模块，钉住 pqw-skills 的一个提交
```

## 当前入口

| 手上的任务 | 从哪进 |
| --- | --- |
| 要用到某个概念，或要引入新概念 | [统一语言](design/ubiquitous_language/README.md)。先有词条，再动正文 |
| 升级 pqw-skills | 移动子模块指向的提交，再把根 `AGENTS.md` 的「做事方式」一节与新的 `resident-card.md` 对齐，由 `scripts/check_docs.py` 核对 |
| 判断一条承诺的拥有者 | [系统架构入口](../docs/architecture/README.md)与[领域入口](../docs/domains/README.md) |
