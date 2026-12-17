# 参与 omne-selfound-lite 的研发

这份文件说明怎样准备环境、怎样形成一份可审阅的交付。项目的心智模型与知识的位置见 [AGENTS.md](AGENTS.md)。

## 开始工作

检出时带上子模块：

```bash
git clone --recurse-submodules <仓库地址>
```

已有检出补子模块用 `git submodule update --init`。

### coding agent 的技能

研发流程用 pqw-skills。仓库用子模块钉住它的版本，位置是 `.meta_harness/agents/vendor/pqw-skills`。在宿主里安装时指向这个目录，装法见该目录的 `README.md`。

### 形式工具链

形式化件在 `docs/architecture/verification/` 下。复跑全部件：

```bash
scripts/check_formal.sh
```

需要的工具：

| 工具 | 用途 | 版本从哪来 |
| --- | --- | --- |
| `uv` | Python 环境、依赖与一次性形式化环境 | 本机安装；依赖由 `uv.lock` 锁定 |
| Python 3.12 | 检查脚本与测试 | `uv` 按 `pyproject.toml` 的 `requires-python` 取，不依赖系统 Python |
| Lean 4 与 `lake` | 代数定理 | 版本由 `docs/architecture/verification/algebra/lean-toolchain` 钉住 |
| JDK 21 与 TLA+ 的 `tlc` | 协议模型 | `tla2tools.jar`；版本记在 `scripts/check_formal.sh` 的用法说明里 |
| Alloy 6 | 结构模型 | Alloy 的发行包 |
| Rust 1.100.1 | Rust 树 | 版本由仓库根的 `rust-toolchain.toml` 钉住；`rustup` 按它安装 |
| Node 与 npm | TypeScript 树的类型检查与 lint | 随 `web/package.json` 钉 |
| `cargo-llvm-cov` | Rust 覆盖率读数 | 本机安装的 0.9.x；需要 `llvm-tools` 组件 |
| `rust-code-analysis-cli` | 逐函数复杂度读数 | 本机安装的 0.0.25 |
| `cargo-mutants` | Rust 差分变异 | 本机安装的 27.x |
| `cargo-deny` | 依赖的公告、许可证与来源（T1） | 本机安装的 0.22.2；判据在 `rust/deny.toml`；远端检查按版本与校验和装同一个 |

缺少某个工具时，如实报告哪一类件没有跑。不把没跑的检查写成通过。

### 检查的层级

`scripts/check.py` 按代价从便宜到贵串起全部检查，单层、组合或全量都能跑：

```bash
python3 scripts/check.py                 # T0 到 T3，第一处红就停
python3 scripts/check.py --tier t4       # 只跑一层
python3 scripts/check.py --all --strict  # 合入用：全部层，空层算失败
python3 scripts/check.py --all --strict --no-fail-fast   # 取基线失败清单
```

层次、每层守什么与判定标准见[保证](docs/architecture/assurance.md#检查与测试的层级)。

结构读数与差分变异不进 `scripts/check.py`，它们是改进的输入而不是门禁：

```bash
python3 scripts/quality_read.py            # 覆盖率、复杂度与 CRAP 最高的一批函数
cargo mutants --manifest-path rust/Cargo.toml --file crates/<crate>/src/<file>.rs
```

读数的来源、覆盖范围与节拍见[保证](docs/architecture/assurance.md#结构读数与差分变异)。T2 的负对照会复制仓库并在副本上故意改坏一处；它要求每条检查都在坏输入上红过。T3 复跑形式化件。T4 起是 `tests/` 下的 pytest 层，目录不存在时报 SKIP。

### 起服务与装进宿主

`engramd` 不带配置就能起。数据与令牌表放在家目录：`ENGRAM_HOME`，没有时 `$XDG_DATA_HOME/engram`，再没有时 `~/.local/share/engram`。令牌在首次启动时生成，文件只有本人可读，只经 `token` 子命令写到标准输出：

```bash
cargo run --manifest-path rust/Cargo.toml -p engramd              # 第一行监听地址，第二行家目录
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- token
```

同时给 `ENGRAM_DATA_ROOT` 与 `ENGRAM_TOKENS` 时按显式配置起，不读也不建家目录。

令牌表就是身份文件：每个凭据对应一个身份（租户、主体、类别、组、替谁行动）和部署给它的初始授予。每个请求都要带凭据，初始化会话与列工具也一样；没有或认不出时答 401。家目录里的身份文件在运行中改了就生效，不用重启：改坏了，服务照用上一份好的；启动时就是坏的，进程不启动。签发、吊销与列出：

```bash
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- identity issue \
    --name lin-laptop --tenant default --principal lin --kind human --grant read@default:notes/
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- identity revoke lin-laptop
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- identity list
```

`issue` 只在标准输出印一次新凭据。`--grant` 写成 `<动词>@tenant`、`<动词>@<域>`、`<动词>@<域>:<前缀>` 或 `<动词>@<域>#<类型>`，动词是 `read`、`write`、`define`、`erase`、`share`；替人行动的 agent 加 `--kind agent --on-behalf-of <主体>`，它能做的是它自己与那个人的授予都放行的。运行中的分享与收回走 `access_grant` 工具，记进日志，按位置生效；`access_list` 列出生效的授予与边界。早先只有 `tokens` 一段的令牌表照样能读，每个令牌读成一个在整个租户上持有它那几个动词的人。

哪个后端担任日志、现行状态、内容、旁路与密钥，由一份搭配说明。不给搭配时，文件目录后端担任日志、现行状态、内容与密钥，关键词索引是旁路。要换后端，在家目录放一份 `composition.json`，或让 `ENGRAM_COMPOSITION` 指向一份：

```json
{
  "backends": [{"name": "main", "kind": "sqlite"}, {"name": "files", "kind": "file"}],
  "roles": {"log": ["main"], "state": ["main"], "content": ["files"], "keys": ["main"]}
}
```

搭配不合法、`ENGRAM_COMPOSITION` 指的文件不在或读不通时，进程不启动，并说出违反的是哪一条。规则见[存储后端](docs/domains/storage-backends/README.md)。

日志与现行状态都放在 SQLite 里时，可以对同一个数据根再起一个进程。它只服务读，写被拒为 `not_writer`；写者退出或死掉之后，它在一个租约时长加一个续期间隔之内自己接手。租约缺省 10 秒，用 `ENGRAM_LEASE_SECONDS` 改，续期间隔是它的十分之三。文件目录搭配只由一个进程服务：第二个进程不启动，并说出是哪个租户被占着。

原件字节走内容端点。一次整传（`PUT /content/<摘要>`）最多 64 MiB，用 `ENGRAM_MEDIA_PUT_BYTES` 改；更大的分片传，一个原件最多 16 GiB（`ENGRAM_MEDIA_BYTES`），一片 8 MiB（`ENGRAM_PART_BYTES`），没人碰的上传留 24 小时（`ENGRAM_UPLOAD_SECONDS`）。这几个数 `describe` 都会报。

文件目录后端担任日志时，每个租户的目录下有一份 `files/`：默认域的每条文本是同路径的一个文件，给人直接打开看；别的域各在 `domains/<域名>/files/` 下。它是由日志折出来的副本，系统不从它读；手改它不改变任何读的结果。路径不能安全落成文件名的条目不写文件，记在旁边的 `files.skipped.json` 里。两个子命令都要先停掉服务进程：

```bash
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- check-files     # 与日志比，有不同时退出码非零并逐个列出
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- rebuild-files   # 删掉副本，由日志重建
```

已有的文件目录数据要搬进搭配指的日志，用 `import` 子命令。它只读文件，按位置原样搬记录，可以重复执行；目标里已经有别的历史时拒绝并保持原样：

```bash
ENGRAM_COMPOSITION=<搭配文件> cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- import
```

`plugin/harness-lite/` 是给 `omne-harness-lite` 的 plugin：一个接入点、一个技能、一段提示词，没有代码。在宿主的命令行里装上、填地址与密钥、连上：

```bash
omne asset create plugin:engram --dir plugin/harness-lite
omne setting set --independent plugin:engram/mcp:engram target --value '"http://127.0.0.1:8787/mcp"'
cargo run --quiet --manifest-path rust/Cargo.toml -p engramd -- token | omne setting set plugin:engram mcp-engram-credential
omne mcp refresh engram
```

技能正文与提示词段是 `contracts/engram/v1/instructions.md` 的拷贝；改说明时同步两处，`scripts/check_plugin.py` 守着三处逐字节一致。

### 过程材料

一程自己用的材料放在工作树的 `tmp/<任务>/`。这个目录被忽略，不提交。

## 形成可审阅的交付

- 一个 PR 只做一件事。改承诺先改它的拥有者，再改引用它的地方。
- 提交前跑 `python3 scripts/check.py --all --strict`，把结果贴进 PR 评论。只改文档时至少跑 `python3 scripts/check.py --tier t0 --tier t2`。
- 提交标题用「类型: 做了什么」的形式，类型取 `feat`、`fix`、`docs`、`chore`、`refactor`、`test` 之一。正文说明为什么，不复述 diff。

使用 AI 辅助不改变权责归属。指导和调用工具的人对最终内容、事实来源和验证声明负责，生成成功不等于验证。

工作分支名以负责人的 git username 开头，写成 `<username>/<主题>`。不用 `claude/`、`codex/`、`cursor/` 这类工具或 agent 前缀。

commit 的 author 与 committer 只有实际负责的人。GitHub 协作者只加真人账号。commit、PR 标题和描述不写 `Co-Authored-By: Claude`、`Generated with <agent>` 等作者式工具署名；宿主自动附加的同类提示也不采用。agent 参与产出的提交在信息末尾带两条来源 trailer：

- `Harness: <宿主名>`，例如 `claude-code` 或 `codex`。
- `Agent-Role: <角色名>`，主会话写 `main`。

署名回答谁负责，来源回答怎样产生；来源不表示作者身份，也不转移责任。`scripts/check_commits.py` 查当前提交可达的全部历史，拦作者式工具署名；它不能判断哪些提交实际有 agent 参与，也不核对来源 trailer 是否如实填写。

## 评审与接受

评审核的是承诺有没有做到：对照正文、形式化件与检查的结果逐条核。检查通过与评审通过都不等于接受。架构与领域正文由仓库负责人接受，正文以仓库里已提交的版本为准。
