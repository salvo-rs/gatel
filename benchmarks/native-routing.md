# Salvo 原生路由基准

[Salvo #2111 升级复测](salvo-2111.md) 包含解码通配符、大路由表和反向代理的升级前后对比。

2026-12-26，Windows 11，Intel Core Ultra 9 285H，16 个逻辑处理器，Rust 1.100.0。
改造前使用 Gatel `4128390` 和 Salvo `7cc0d254`，改造后使用这两个版本加本地修改。
测量时 Gatel 和 Salvo 源码目录同级。所有进程内测量使用 release 优化配置。

## Gatel 请求分派

[每轮数据](native-routing.csv) 来自 `route_cost`。改造前后的可执行文件交替运行 10 轮，
每轮互换先后顺序。每项先在进程内取 5 批耗时的中位数，再取 10 轮中位数。请求在计时前创建。
分派包括 Salvo 服务、Gatel 入口和空终点。分配次数由全局计数器记录，不含重新分配。
计时不含网络、反向代理或响应正文传输。变化为耗时变化，负数代表耗时减少。

| 原有场景 | 改造前 ns | 改造后 ns | 变化 | 改造后分配次数 |
| --- | ---: | ---: | ---: | ---: |
| 任意主机 | 1157.4 | 1157.2 | 0.0% | 11 |
| 精确主机及路径 | 1143.6 | 1183.0 | +3.4% | 11 |
| 64 站点末站 | 1167.8 | 1192.1 | +2.1% | 11 |
| 两条条件路由 | 1360.0 | 1401.6 | +3.1% | 14 |
| 条件未命中回退 | 1532.8 | 1559.9 | +1.8% | 16 |
| 4 个中间件 | 1386.1 | 1416.3 | +2.2% | 15 |
| 1 万条精确路由末项 | 1013.9 | 1031.8 | +1.8% | 11 |
| 1 万条含条件路由末项 | 1098.5 | 1116.8 | +1.7% | 12 |

小路由表中，条件未命中回退前 5 轮的中位数上升 8.2%，扩展到 10 轮后为 1.8%。
精确主机及路径场景的中位耗时增加 39.5 ns。1 万条精确路由末项有 9 轮耗时更高，
两组中位数相差约 18 ns。这几项的分配次数保持不变。短测中可见小幅开销，
当前数据无法把差异归因到某一个具体实现。

## 原生语法

以下均在改造后的同一程序中测量。每个模式独立建立服务并断言命中和未命中，批量参数路由另测末项。
1 万条 `/rNNNNN/{id}` 的 `Service::router_compilation()` 为 `Full { routes: 10002, hosts: 1 }`，
其中包含两个回退节点。

| 场景 | ns/请求 | 分配次数 |
| --- | ---: | ---: |
| 兼容写法 `/api/*` | 1381.4 | 17 |
| 原生写法 `/api/{**rest}` | 1356.6 | 17 |
| 单段 `{id}` | 1288.5 | 15 |
| 可选单段 `{*?item}` | 1397.2 | 17 |
| 非空子孙路径 `{*+rest}` | 1365.2 | 17 |
| 数字约束 | 1348.2 | 16 |
| 混合段 `{name}.css` | 1589.5 | 18 |
| 正则约束 | 1436.9 | 17 |
| 编码分隔符回退 | 2070.2 | 29 |
| 1 万条参数路由末项 | 1270.5 | 15 |
| 单段和实际文件探测 | 48797.8 | 29 |
| 单段和实际目录探测 | 47708.9 | 29 |

相同请求 `/api/a/b` 的原生与兼容写法耗时差为 -1.8%。
文件探测的测量目标为 `gatel-http/Cargo.toml` 和 `gatel-http/src`，
包含工作池调度、规范化和元数据读取，不包含文件正文读取。结果随操作系统和存储介质变化。
只需区分路径深度时，使用模板可省去文件系统开销。

## Salvo 已解码路径

Criterion 对预先构造的 `PathFilter::capture_decoded` 测量 25 个样本。以下是中心估计值，
只计完整匹配和参数提取。

| 场景 | ns/次 |
| --- | ---: |
| segment | 233.65 |
| percent | 238.40 |
| descendants | 327.61 |
| optional | 227.74 |
| numeric | 240.01 |

## Docker HTTP 验证

[wrk 每轮数据](http-servers/native-routing.csv) 使用同一份改造后镜像和 Docker Desktop
绑定挂载。两种配置各有 9,999 条无关路由和 1 条末尾文件路由。原生组交替使用
`/{id}` 和 `/{*+path}` 后缀，末尾使用 `/{**rest}`。兼容组交替使用精确路径和
前缀路径，末尾使用 `/*`。两组均校验 HTTP 200 和 4,096 字节响应。
wrk 使用 4 个线程、128 个连接、2 秒预热和 3 轮各 5 秒采样。下表取各指标的中位数。

| 路由表 | 请求/秒 | P50 ms | P99 ms | HTTP 异常、套接字错误、超时 |
| --- | ---: | ---: | ---: | ---: |
| 兼容组 | 8,900.76 | 13.00 | 26.17 | 0 |
| 原生组 | 8,988.54 | 13.09 | 26.92 | 0 |

原生组吞吐量相对兼容组增加 1.0%，P99 增加 0.75 ms。
绑定挂载存在文件系统和虚拟化抖动，三轮短测只用于验证大路由表下的文件回退。
此数据无法推断反向代理性能。

## 复现

在 Gatel 目录运行以下命令。对照程序需先从改造前版本单独构建并保存。
Gatel 和 Docker 构建由 Cargo 自动获取固定的远程 Salvo 版本。只有单独运行 Salvo 的
Criterion 基准时才需要把 [Salvo 源码](https://github.com/salvo-rs/salvo/commit/11d69a115d804bb9299ddc661facaffac133fccc)
检出到 `../salvo`。

```powershell
cargo run --release --locked -p gatel-http --example route_cost
cargo bench --manifest-path ../salvo/Cargo.toml -p salvo_core --bench router_detect -- decoded --sample-size 25 --warm-up-time 1 --measurement-time 2 --noplot
docker build -t gatel-http-bench-gatel:native-routes .
```

依照 [HTTP 基准说明](http-servers/README.md#large-route-table) 准备 bench 和 backend 镜像，
在 `route_table.py` 命令上指定 `--image gatel-http-bench-gatel:native-routes`，
分别添加和省略 `--native`。对每个生成的 Compose 覆盖文件执行以下命令。

```powershell
python benchmarks/http-servers/run.py --no-build --target gatel --scenario static-4k --rounds 3 --duration 5 --warmup 2
```
