# 运行时指标

## 健康状态

现有 `metrics` 路由新增两项 gauge，不自动创建监控端口或路由：

| 指标 | 含义 |
|---|---|
| `gatel_ready` | readiness 可服务时为 1（包括 degraded），本地阻塞故障时为 0 |
| `gatel_health_reason{reason}` | 指定原因当前存在为 1，否则为 0；同类多个资源故障只汇总为一个值 |

`reason` 固定为 starting、no_listeners、draining、persistence_unknown、reload_failing、
upstream_down、certificate_pending、log_io_failed，共 8 条序列，始终输出零值。不把配置内容、错误详情、
站点/上游名称作为这些指标的标签。两项取自同一次健康报告；不承诺与其他指标形成原子快照。
普通配置拒绝可能是 degraded 且 `gatel_ready=1`；持久化结果不明为
`gatel_health_reason{reason="persistence_unknown"}=1` 且 `gatel_ready=0`。
该故障锁存于当前宿主生命周期，不能用后续内存提交清除；指标不是写入回执或自动重启授权。

## 访问日志与连接池

文件日志按规范化路径共享单个 writer。`sink` 标签只取配置指定的文件路径或固定 `stderr`，
不从请求或错误文本生成。队列写入不等待磁盘；故障诊断由 writer 直接输出 stderr，
每个 writer 最多每 30 秒一次，不重新入队。以下指标与原有的队列丢行计数分别统计：

| 指标 | 类型 | 含义 |
|---|---|---|
| `gatel_log_lines_dropped_total{sink}` | counter | 有界队列已满或 writer 已断开而丢弃的日志行 |
| `gatel_log_write_errors_total{sink}` | counter | 写入或重新打开文件失败的次数 |
| `gatel_log_flush_errors_total{sink}` | counter | flush 失败的次数 |
| `gatel_log_rotation_errors_total{sink}` | counter | 轮换删除、重命名或新文件打开失败的次数 |
| `gatel_log_last_success_timestamp_seconds{sink}` | gauge | 最近一次成功写入的 Unix 秒；尚未成功为 0 |
| `gatel_log_io_failed{sink}` | gauge | 最近失败的操作尚未恢复为 1，否则为 0 |
| `gatel_log_shutdown_timeouts_total` | counter | 宿主日志排空预算耗尽的次数；固定单序列，无标签 |
| `gatel_log_pending_writers` | gauge | 尚未完成最终目标关闭的活动或退休 writer 数；固定单序列，无标签 |

失败累计值不会因恢复清零；成功执行对应操作清除当前故障。后续成功写入且无需轮换时，
旧轮换故障也视为恢复。存在活动 sink 的 I/O 故障时健康报告为 degraded，固定原因
`log_io_failed` 为 1，仍可服务且 `gatel_ready=1`；该原因不是自动重启授权。
成功 write/flush 只表示操作系统接受该调用，不承诺 fsync 持久性。关闭最后一个 sink
只关闭队列，不在调用线程等待磁盘；注册表继续拥有尚未退出的 writer，指标快照释放
最后一个 Arc 也不执行 join。宿主关闭时主动关闭所有队列（包括仍被 runtime 持有的
sink），在原有连接/插件 grace 之后最多额外等待 2 秒日志排空。超时累计
`gatel_log_shutdown_timeouts_total` 并停止等待，`gatel_log_pending_writers` 继续显示
剩余 writer；此路径不在调用线程写 tracing 或 stderr。不能强行中断阻塞的操作系统
I/O，其线程继续持有目标直至调用返回。
这些指标不保证进程崩溃或强制结束后的计量。

每个 Sinks 注册表最多拥有 128 个活动或退休中的 writer；尚未退出的旧 writer 仍占用
额度。旧 writer 未退出时不重新打开同一路径，新候选会得到可重试的准备失败；这避免
磁盘持续阻塞期间反复重载无界创建线程。达到额度、关闭期间的构造失败也适用于 stderr；
公共 `Sinks::stderr` 因此与 `file` 一样返回 Result。该额度来自宿主注册表，不从请求
创建路径或标签。

轮换 size/keep 仅在成功配置发布时更新共享 writer，失败或 stale 候选不改变现行策略。
同一候选中同路径配置不同策略会拒绝发布。keep 缩小时在下一次实际轮换清理多余备份；
禁用轮换保留已有备份。各日志字段独立采样，不是跨字段事务快照。

`gatel_upstream_pool_connections{upstream,state}` 统计物理连接，state 为 idle 或 in_use；
HTTP/2 的一个繁忙连接可以承载多个请求。新增 gauge
`gatel_upstream_pool_streams_in_use{upstream}` 统计预约中的 HTTP/2 stream（包括等待响应），
HTTP/1 为 0。标签仍只使用配置中的 upstream 名称。两者按 census 采样，可能短暂落后
于当前请求，不能用 stream 数替代物理连接数计算连接上限。

## 配置代号与通知顺序

`gatel_generation` 是同一进程/事务存储中已上报成功代号的最大值，类型仍为 gauge。
Started、Reloaded、NoOp 的迟到通知不能把它写回旧值，内部使用原子 u64 最大值，
不经过有符号截断。新 App 创建独立 Telemetry；嵌入者不能跨新 store/boot 复用这项
累计最大值。通知尚未送达时仍可能落后于事务存储，不能作为写入前提或激活完成信号。
十进制导出保留整数值，不承诺下游浮点指标系统对任意 u64 都有精确表示。

`gatel_reloads_total` 仍按收到的各类结果分别计数，迟到结果不丢弃、不自动去重。
最近成功时间记录通知处理时刻，不是原始提交时刻；跨指标抓取不是一致性快照。

## 后台服务恢复

现有 metrics 路由输出以下固定指标，无需新监听器。service 仅为 probe、resolver、
census，不使用上游名、错误文本、panic 内容或请求数据作标签，含零值共 12 条序列。

| 指标 | 类型 | 含义 |
|---|---|---|
| `gatel_worker_starts_total{service}` | counter | 子任务开始执行工厂，包含首次启动，不保证启动成功 |
| `gatel_worker_exits_total{service,reason}` | counter | 将进入退避的意外退出，reason 为 panic 或 returned，不是已完成重启数 |
| `gatel_workers_backoff{service}` | gauge | 当前等待重启的受管服务数 |

主动关闭不算意外退出；退避被关闭/abort 时等待数回零，不增加启动数。普通下游
健康检查失败不等于 worker 退出。指标归属 Telemetry，跨配置代保留，进程重建后重置。
使用独立原子量，抓取不是跨字段的一致事务快照。panic=abort/进程崩溃无法保证计量。

## 阻塞工作预算

现有 `metrics` 终端现在追加其 BuildContext 注入的预算指标，不另开监听器，
也不自动添加监控路由。它们与认证、其他使用 Executor 的插件共用同一计量域，
不是“认证请求总数”。CLI App 的各路由/代共享预算；独立控制器彼此独立。

| 指标 | 类型 | 含义 |
|---|---|---|
| `gatel_blocking_jobs` | gauge | 已准入的排队与运行任务总数 |
| `gatel_blocking_running_jobs` | gauge | 已开始执行、尚未结束的闭包数 |
| `gatel_blocking_memory_bytes` | gauge | 预留的算法声明工作内存，不是 RSS |
| `gatel_blocking_jobs_limit` | gauge | 当前任务准入上限 |
| `gatel_blocking_memory_limit_bytes` | gauge | 当前声明内存准入上限 |
| `gatel_blocking_closed` | gauge | 关闭为 1，否则 0 |
| `gatel_blocking_admissions_total` | counter | 接受的工作预约 |
| `gatel_blocking_rejections_total{reason}` | counter | `closed`、`jobs`、`memory` 三种拒绝原因 |
| `gatel_blocking_completions_total{outcome}` | counter | `completed`、`panicked`、`abandoned` 三种结束结果 |

始终是 13 条预算序列，只有上述固定枚举标签，没有用户名、密码、哈希、路径、
算法参数或插件动态名称标签。其他原有 HTTP 指标仍有其配置来源的路由标签。
零值序列也输出，数值直接以无符号整数呈现。Prometheus 客户端如何存储和取整
超大整数不属于该文本输出的保证。

拒绝原因互斥，优先级为 closed → jobs → memory；两种容量同时不足时只增加
jobs，不重复计数。内存相加溢出也属于 memory 拒绝。缩容后在途数量或内存可以
暂时高于新上限，直到已有工作释放，这不表示计数损坏。

completed 表示闭包正常返回，包括密码验证结果为 false，不表示认证成功。
panicked 表示已开始的闭包展开 panic；abandoned 表示尚未开始的预约被丢弃。
取消 HTTP 等待者不会结束已排队/运行的工作，其完成计数仍由工作守卫更新。
panic=abort 或进程被终止时不保证能记录结束。这里不是工作超时、CPU 时间或
每租户公平性指标，也不暴露 panic 内容；默认 panic hook 的日志行为另行约束。

所有预算值从同一把锁下复制，一次预算采样内部一致；整个 HTTP/上游/预算
抓取不是跨所有模块的全局原子快照。计数使用饱和加法，达到 u64 上限后保持
上限，不回绕。成功调限、失败/stale/NoOp 候选、关闭与重载均不清零计数；
创建全新的预算对象才开始新的计量生命周期。

纯 `gatel_observe::prometheus(telemetry)` 不知道宿主执行器；嵌入式监控端点应
显式用 `append_blocking` 追加 `executor.metrics()`。标准 metrics 终端已接入。
抓取本身不消耗阻塞任务额度。若把监控路由放在同一 Basic Auth 后，预算耗尽
仍可能令抓取返回 503；系统不会绕过该认证。运维可显式选择受网络限制的
独立监控路由，避免缓存指标响应，不应无意将监控公开到互联网。

验证覆盖固定标签/无符号输出、拒绝分类、正常返回/panic、取消等待者后的计数、
饱和不回绕，以及真实 HTTP 重载后计数保留、关闭后可抓取和凭据不进入输出。

## 请求并发与重放预算

```kdl
global {
    http ":8080"
    limits requests=10000 replay-memory="256MiB" h2-streams=128
}
```

示例为默认值。每个 Server 跨监听器和配置代共用请求数及重放字节预算。容量在
Server::sync 时更新，缩容不取消旧请求。h2-streams 是每条新入站 H2 连接的并发流上限，
与上游池独立。请求许可覆盖处理链和响应体生产，升级后的隧道继续占用连接许可。
达到请求上限会在路由前返回 503，包括同一服务器上的指标路由。按监听器查看
`gatel_requests_rejected_total`。请求在响应头前被取消时，路由计数
`gatel_requests_cancelled_before_head_total` 增加，在途数回落；响应头已生成后，
若流式响应体在到达流末尾（`is_end_stream` 或最终 `None`）前因客户端断开或正文流错误而提前结束，
路由计数 `gatel_abandoned_responses_total{site,route}` 增加。

仅 replay 策略下符合缓冲条件的正文按声明长度预留，直到最后一份 Bytes 释放。
预留不足会在读取和连接后端之前返回 503，H1 关闭连接。未知长度和超出策略缓冲上限的
请求仍然按原策略流式转发。`gatel_replay_reserved_bytes` 是预留有效载荷字节，
不含分配器余量和协议缓冲。`gatel_replay_rejected_total` 记录拒绝次数。

## 写入停滞

在 global 的 limits 上设置 `write-stall="30s"` 启用，默认关闭。取值为正时长，
最大 365 天。已建立的连接继续使用原配置。TCP 或 TLS 写入、刷新、关闭连续处于
Pending 达到期限会结束传输，包括升级后的阻塞写入。隧道原有的空闲和寿命限制继续生效。

启用后，由连接任务统一驱动 H2 响应和计时器，每条流最多预取一帧。以 Hyper 的取帧请求
作为可继续写入的信号。帧准备好后若到期仍未被取走，释放正文和请求许可。该流下次取帧时收到错误，
其他流可继续服务。对端完全不更新窗口时，协议层的流仍可能存在直到重置或连接关闭。
等待上游生成数据本身不触发写入停滞。这个期限度量应用向传输层交付的进展，
不保证客户端已读取套接字缓冲中的数据。

## 上游压力与阶段时长

以下指标只按配置中的 upstream 聚合。`gatel_upstream_pool_waiting` 包含 H2 建连期间
的 checkout。pool_opened、pool_reused 和 pool_discarded 使用相同的 gatel_upstream_
前缀，均为当前池的 census 快照。换池可能回落，不宜跨池直接计算累计增量。

- `gatel_upstream_queue_time_seconds` 统计准入到离开等待队列的时长，含立即拒绝和取消，
  扣除 H2 拨号。H1 在取得许可后才检查复用或拨号。
- `gatel_upstream_head_time_seconds` 统计从开始发送至收到响应头的成功样本。
- `gatel_upstream_lease_time_seconds` 覆盖代理持有 Lease 的时间。H2 仍在上传的请求体
  可以继续持有底层流，升级后的隧道另受连接配额和隧道期限约束。
- `gatel_upstream_retries_total` 统计通过重试预算的额外尝试。
  `gatel_upstream_queue_full_total` 与 `gatel_upstream_queue_timeout_total` 分别统计
  等待队列满和等待超时。两者不再计为后端被动健康失败。

`gatel_pinned_generations` 统计仍被连接持有的配置代数，包括持有当前配置的连接。
`gatel_generation_drain_seconds` 从首次显式通知排空起算，直到该代最后的连接释放。
启用 write-stall 后，`gatel_write_wait_seconds` 记录传输写入从阻塞到恢复或超时的时长，
`gatel_write_stalls_total` 和 `gatel_h2_delivery_stalls_total` 分别统计传输层与单流超时。
这些指标不使用配置代号或流 ID 作为标签。

启用 `write-stall` 时，`gatel_active_responses` 按响应头生成后仍由应用持有的正文年龄分组。
`age` 的四个固定值为 `lt1`、`1to9`、`10to59`、`ge60`，单位秒，按单调时钟整秒近似。
取消、超时或正文交给协议层后移除，已在内核或协议缓冲区的字节不计入。

### 上游短时突发与复用

HTTP/1.1 的每个请求在读完上游响应体前独占一条连接。每端点的并发连接上限和
空闲保留上限默认均为 128，按需建连。HTTP/2 仍为 32 条物理连接、8 条空闲连接。
调低 `max-per-endpoint` 时，未指定的空闲上限自动收窄到该值。
显式 `max-idle-per-endpoint` 优先，设为 0 可禁用空闲复用。

从默认 32/32 升级时，每个 HTTP/1.1 端点最多可能多占用 96 个套接字。
如果后端依赖旧的并发保护，显式配置 `pool max-per-endpoint=32 max-idle-per-endpoint=32`。
只设置并发上限的配置也要核对空闲保留预算。调整后比较
`gatel_upstream_queue_time_seconds` 和 `gatel_upstream_head_time_seconds`，
排队缩短时也要确认后端响应延迟和错误率是否上升。

按端点数核算网关和后端的文件描述符预算。大量低频端点可显式设回 8。
对比同一池内 `gatel_upstream_pool_opened` 和 `gatel_upstream_pool_reused` 的增量，
同时检查系统 TIME_WAIT 与本地套接字错误，区分连接周转和后端变慢。
