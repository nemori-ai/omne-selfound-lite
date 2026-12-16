# 协议模型与设计的对应

本页回答：TLA+ 规格守住了哪些协议性质，每个配置去掉了哪个保护，结论在什么规模内成立。

协议性质关于事件次序：崩溃、重试、并发和投递失败下，事件会不会以坏的次序发生。

## 守的性质

| 不变式 | 规格 | 性质 |
| --- | --- | --- |
| I-3、I-7 | `CommitProtocol` | 裁决先于效果的协议里，已提交的状态满足约束，未提交的写对读者不可见，崩溃之后物化收敛到日志的折叠 |
| I-13、I-14 | `ProjectionGate` | 持久账本加水位读门：被放行的读从不陈旧，视图是日志的前缀，追平后完整 |
| I-9 | `Activation` | 原子翻转加所基于版本的核对：每个域任一时刻生效的 covenant 与 schema 来自同一个 changeset，过期的激活被拒，重试收敛 |
| I-24 | `LeaseFence` | 完成是带纪元的比较交换：完成至多被接受一次，过期持有者的完成被拒 |
| I-53、I-4 | `Reclaim` | 先落盘基线、再追加回收记录、最后删前缀：任何一步崩溃之后读者都有一个完整并且还在的来源，备份拷不到缺了一段的日志，回收做得完 |

## 模型与设计的对应

| 模型里的名字 | 设计里的名字 |
| --- | --- |
| `Mode = "redo"` | 提交协议：先判，判过了追加进日志，追加是提交点，然后从水位物化到图 |
| `Mode = "undo"` | 先写后查、失败补偿的协议，作为对照 |
| `Bad` | 通不过提交期检查的事务 |
| `AtomicApply` | 物化一批写是否原子 |
| `Revalidate` | 对账器是否在补成已提交之前重新校验 |
| `Delivery = "ledger"`、`"bus"` | 投影器按水位从持久日志取下一条；提交后把事件放进进程内总线 |
| `Gate = "watermark"`、`"flag"` | 读带着回执里的位置令牌，水位不低于令牌才放行；读门只看一个恒为已物化的标志 |
| `Changeset`、`AtomicFlip`、`CheckBase` | changeset 的激活、两个指针是否一起翻、是否核对所基于的版本 |
| `Worker`、`MaxEpoch`、`Fenced` | 工作项租约的持有者、纪元号、完成是否围栏 |
| `baseline`、`record`、`prefix` | 基线（没有、写了没落盘、已落盘）、日志里的回收记录、日志的旧前缀（完整、删了一部分、删完） |
| `Order`、`Durable`、`Hold` | 回收三步的次序、追加回收记录之前基线是否已落盘、有备份在读前缀时是否不删 |
| `Restart` | 取到租约之后丢掉没有回收记录指着的基线 |
| `backup`、`copied` | 一个按读者的规则选来源的备份，与它拷到的东西 |

## 前提与上界

- 结论只在给定规模内成立：两到三个事务、两到三条日志、两个工作者、最多三个纪元、一次回收与至多三次崩溃。它用来找反例和排除协议层面的设计错误，不是无界证明。无界的部分由代数模型承担。
- 配置里的三个事务与两个好事务，用来排除小模型的空真。
- 崩溃模型是进程崩溃：在途事务的内存进度丢失，图与日志留下。不含存储自身的损坏。
- 围栏只守住账本的完成记录。账本之外的副作用仍可能被执行多于一次，所以经租约派发的工作，接收方必须按幂等键去重。至少一次执行、恰好一次可见，指的就是这一点。
- 对照协议的结论依据对该协议的静态阅读，没有做故障注入。它说明的是这个抽象协议有缺口。
- 回收的模型把「装入基线」与「删前缀的一步」各当成一个不可分的步骤。后端是否真的这样，由端口符合性用例回答。模型里只有一个回收者：两个回收同时跑由写者租约排除。

## 预期违反的配置

下面每个配置都应当报告违反，TLC 给出反例轨迹。它们说明性质能失败，也说明哪个保护是必需的。

| 配置 | 去掉的保护 | 说明 |
| --- | --- | --- |
| `CommitProtocol.undo` | 裁决先于效果 | 崩溃使没过提交期检查的事务被对账器补成已提交 |
| `CommitProtocol.undo_revalidate_leftover` | 补偿数据的持久性 | 对账器重校验之后坏事务不再被提交，但补偿数据随崩溃丢失，图上留着清不掉的半个事务 |
| `CommitProtocol.undo_dirty` | 先判后写 | 先写后查使未提交的写对读者可见 |
| `CommitProtocol.redo_nonatomic_exact` | 物化的原子性 | 物化不原子时读者会看到半条，所以读侧要靠水位栅栏 |
| `ProjectionGate.bus_stale_read` | 水位读门 | 读被放行却看不到自己写的 |
| `ProjectionGate.bus_lost` | 持久账本 | 事件超时被丢，视图永久缺一条 |
| `ProjectionGate.ledger_flag` | 水位读门 | 有持久账本但读门只看标志：最终一致，读己之写仍不成立 |
| `LeaseFence.unfenced` | 围栏 | 过期持有者的完成被重复接受 |
| `LeaseFence.fenced_side_effect` | 账本之外的幂等去重 | 围栏守不住账本之外的副作用 |
| `Activation.atomic_unchecked` | 所基于版本的核对 | 过期的激活顶替了生效定义 |
| `Activation.nonatomic` | 原子翻转 | 半激活的一对对读者可见 |
| `Reclaim.record_first` | 基线先于回收记录 | 回收记录指着一份还不存在的基线 |
| `Reclaim.delete_first` | 回收记录先于删前缀 | 崩溃后前缀缺了一段，而日志里没有回收记录 |
| `Reclaim.baseline_not_synced` | 追加回收记录之前基线已落盘 | 崩溃带走基线，回收记录还在 |
| `Reclaim.no_backup_hold` | 备份占位 | 正在读前缀的备份拷到缺了一段的日志 |

其余配置预期成立。它们是：`CommitProtocol` 的 `undo_revalidate_ok`、`redo`、`redo_three`、`redo_nonatomic`、`redo_nonatomic_three`；`ProjectionGate` 的 `ledger_watermark`；`LeaseFence` 的 `fenced`；`Activation` 的 `atomic_checked`；`Reclaim` 的 `baseline_first`。

## 复跑

```bash
cd docs/architecture/verification/protocols && uv run --no-project --python 3.12 python run_all.py
```

脚本逐配置打印预期与实际，任一不一致就以非零退出。配置与日志写入 `out/`。
