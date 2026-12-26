# Salvo #2111 路由与反向代理复测

2026-12-27（本地时间），Windows 11 Pro，Core Ultra 9 285H，16 个逻辑处理器，Rust 1.100.0。
Gatel 基线为 `c0b88ab`。对照组使用 Salvo [11d69a11](https://github.com/salvo-rs/salvo/commit/11d69a115d804bb9299ddc661facaffac133fccc)，
升级组使用 [d7420f7e](https://github.com/salvo-rs/salvo/commit/d7420f7e3b52e82ff9da3f73f1edab45aa43ec28)。
两组使用相同的 `route_cost.rs`，包括新增的两个解码场景。两版镜像均从各自锁文件和项目 Dockerfile 构建。

## Gatel 路由分派

[逐轮数据](salvo-2111-routing.csv) 包含 34 项。两版 release 程序交替运行 10 轮，每轮交换先后顺序。
每项先取 5 批计时的中位数，再取 10 轮中位数。下表单位为 ns/请求，正值表示耗时增加。

| 场景 | 升级前 | 升级后 | 耗时变化 |
| --- | ---: | ---: | ---: |
| 精确主机及路径 | 1229.5 | 1201.0 | −2.3% |
| 兼容 `/api/*` | 1364.1 | 1375.8 | +0.9% |
| 原生 `/api/{**rest}` | 1362.2 | 1369.1 | +0.5% |
| 单段 `{id}` | 1267.5 | 1258.2 | −0.7% |
| 非空子孙路径 `{*+rest}` | 1329.9 | 1358.2 | +2.1% |
| 解码分隔符后匹配单段 | 2034.4 | 2033.5 | <0.1% |
| 解码后捕获多段、百分号、空格和中文 | 2463.6 | 2518.3 | +2.2% |
| 解码后捕获混合段尾部 | 2914.4 | 2860.4 | −1.9% |
| 1 万条精确路径末项 | 1017.4 | 1030.6 | +1.3% |
| 1 万条参数路径末项 | 1245.8 | 1240.6 | −0.4% |
| 单层文件探测 | 46595.7 | 47524.5 | +2.0% |
| 单层目录探测 | 46742.6 | 45519.9 | −2.6% |

两版的 1 万条参数路由均为 `Full { routes: 10002, hosts: 1 }`。
解码后捕获多段时，分配次数中位数保持 33，重新分配由 8 增至 9。
旧版本无法正确生成该场景的编码片段。混合段计时使用可在两版完成的较长尾部，
短尾部及 Unicode 的正确性由 HTTP 回归测试覆盖。

## Salvo 解码捕获

Criterion 单独测量预先创建的 `PathFilter::capture_decoded`。每版每项预热 1 秒，
采样 2 秒，25 个样本。表中为中心估计值，单位为 ns/次。

| 场景 | 升级前 | 升级后 |
| --- | ---: | ---: |
| segment | 229.71 | 232.90 |
| percent | 229.25 | 232.15 |
| descendants | 325.26 | 373.15 |
| optional | 217.59 | 218.28 |
| numeric | 233.69 | 236.76 |

`descendants` 匹配 `/files/css/site/main.css`，耗时增加 47.89 ns（14.7%）。
新版会对已解码的通配符逐段重新编码，保留片段边界。普通 URI 输入仍沿用原始转义拼写。
交换测量顺序，将样本数增至 35、采样时间增至 3 秒后，旧版为 324.37 ns，新版为 376.27 ns（+16.0%）。

## Docker HTTP

[逐窗口数据](http-servers/salvo-2111.csv) 来自 Docker Desktop 29.8.1，16 个逻辑处理器共享。
使用仓库 [run.py](http-servers/run.py) 的内容校验、预热、wrk 调用及解析函数。
先逐个检查 HTTP 200 和完整的 4,096 字节响应。每次只向一个目标发压，4 线程、128 连接，
单调时钟，超时上限 5 秒，每个窗口预热 2 秒。每轮将首个目标移到队尾。
下表各列分别取各窗口指标的中位数，P99 为窗口 P99 的中位数。

### 反向代理

每个目标 4 轮，每轮测量 8 秒。主测顺序为升级前、升级后、nginx、Caddy。
共用 [Docker 本地卷上的 nginx 上游](http-servers/profiles/backend-volume.yml)，
Gatel 两版均使用 [默认代理配置](http-servers/configs/gatel-proxy.kdl) 中的 `/*`。

| 目标 | 请求/秒 | P50 ms | P99 ms |
| --- | ---: | ---: | ---: |
| Gatel 共享，升级前 | 120,094 | 0.960 | 3.065 |
| Gatel 共享，升级后 | 120,831 | 0.960 | 2.790 |
| nginx 1.27.5 | 207,954 | 0.4855 | 2.700 |

共享模式的吞吐变化为 +0.6%，P99 变化为 −9.0%。两版吞吐范围重叠，短测不足以将变化归因于 #2111。
默认代理请求使用普通 URI，未触发已解码通配符分支。

Caddy 2.9.1 默认配置在 4 轮中共出现 9,333 个非 2xx/3xx 响应，日志记录到连接上游时出现
`cannot assign requested address` 并返回 502。保留原始记录，排除该配置的吞吐比较。
补测另建同配置网络和上游卷，使用[每主机 128、总计 256 个空闲连接](http-servers/configs/Caddyfile.proxy-pool)。
同组 Gatel 采用 7 个独立 HTTP 工作线程、1 个 Tokio 主运行时工作线程并开启本地优先复用。
补测顺序为升级后、升级前、调整连接池的 Caddy。

| 补测目标 | 请求/秒 | P50 ms | P99 ms |
| --- | ---: | ---: | ---: |
| Gatel 独立，升级前 | 171,912 | 0.665 | 2.815 |
| Gatel 独立，升级后 | 170,936 | 0.670 | 2.645 |
| Caddy 调整连接池 | 78,514 | 1.305 | 6.975 |

独立模式吞吐变化为 -0.6%，P99 变化为 -6.0%。补测使用独立的时间窗口，跨组比较仅供参考。
独立模式升级后的吞吐比主测 nginx 低 17.8%，共享模式低 41.9%。
两版 Gatel 在代理与文件测试中共完成 19,344,909 次请求，所有 Gatel、nginx 和调整连接池的 Caddy 窗口均未记录非 2xx/3xx 响应、套接字错误或超时。

### 1 万条路由下的文件请求

通过 [route_table.py](http-servers/route_table.py) 的 `configuration(10000, native=...)`
生成兼容组和原生组，末尾分别匹配 `/*` 和 `/{**rest}`。与[上轮测试](native-routing.md)相同，
4 KiB 文件通过绑定挂载读取。每组 3 轮，每轮 5 秒，含实际文件 I/O。

| 目标 | 请求/秒 | P50 ms | P99 ms |
| --- | ---: | ---: | ---: |
| 兼容组，升级前 | 9,052 | 13.14 | 23.33 |
| 兼容组，升级后 | 9,119 | 13.59 | 23.49 |
| 原生组，升级前 | 8,714 | 13.66 | 26.57 |
| 原生组，升级后 | 8,843 | 13.61 | 24.73 |

兼容组与原生组的吞吐变化分别为 +0.7% 和 +1.5%。三轮短测包含虚拟化和文件系统抖动。

## 复现单项测量

在同一份 Gatel 源码上分别锁定上述两个 Salvo 提交，主清单和锁文件中的 Git 版本需一致。
构建并保存两个 `route_cost` 可执行文件，交替运行。Salvo 基准单独在对应检出目录运行。

```powershell
cargo build --locked --release -p gatel-http --example route_cost
cargo bench --manifest-path ../salvo/Cargo.toml --locked -p salvo_core --bench router_detect -- decoded --sample-size 25 --warm-up-time 1 --measurement-time 2 --noplot
docker build -t gatel-http-bench-gatel:pr2111-after .
```

按 [HTTP 基准说明](http-servers/README.md) 准备镜像。逐个复测时在 Compose 覆盖文件中指定镜像，
代理组启用 `profiles/backend-volume.yml`，独立线程组再加 `profiles/proxy-workers-7.yml` 和
`profiles/proxy-local-reuse.yml`。Caddy 补测单独挂载上述连接池配置。
调用 `run.py --no-build --scenario proxy --rounds 1 --duration 8 --warmup 2 --threads 4 --connections 128`，
逐轮调整目标顺序。大路由表测试改用 `--scenario static-4k --target gatel --duration 5`，
并加载对应的路由表覆盖文件。
