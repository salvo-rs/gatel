# HTTP server benchmark

Compares `gatel` with `nginx` and `caddy` under two workloads they can all do
identically: serving a file from disk, and proxying to a shared origin.

Everything runs in containers, including the load generator, so the same
topology can be repeated on another machine without host-specific setup — and
so that `wrk` competes with every server for CPU in the same way.

## What it measures, and what it does not

It measures three servers against each other, on one machine, at one moment.
That is the only kind of performance number worth writing down, and it is still
weaker than it looks: a container on a laptop is not a server under production
traffic, and the ordering here can change with the host, the kernel, the file
system and how many other things are running.

So the report is for deciding whether a change made this project faster or
slower than it was, and for noticing when it is wildly out of line with the
other two. It is not a claim about anybody else's deployment. The diagnostic
measurements below retain their host and workload context.

Performance comparisons and throughput thresholds are deliberately not CI
gates. A shared runner's throughput moves by tens of
percent between runs for reasons that have nothing to do with the commit, so a
threshold there would either never fire or fire constantly — and both teach
people to ignore it. Run this on a machine that is otherwise idle, twice, and
believe it only if the two runs agree. CI runs only harness regressions and a
short nginx/Caddy smoke check of payloads, range controls and result parsing;
it does not compare performance numbers against a threshold.

The gateway is built from the repository's own `Dockerfile` — the image that
would actually be published — rather than from a benchmark-only build. Measuring
something compiled differently from what people run would say more about the
build than about the gateway.

## Proxy benchmark with a Docker volume

See the [clock investigation and CPU measurements](proxy-volume.md) for the
2026-12-26 comparison with nginx and the individual proxy experiments. The
[28-window repeat run](proxy-recheck.md) includes the Caddy connection pool
control and a comparison with equal Tokio worker counts.

Use this profile to isolate shared-directory overhead on Docker Desktop. The
origin copies the generated fixtures into an anonymous volume before starting
nginx. Only the proxy workloads use this volume. The harness removes it on exit.
On PowerShell run from the repository root:

~~~powershell
$previousFile = $env:COMPOSE_FILE
$previousSeparator = $env:COMPOSE_PATH_SEPARATOR
try {
    $env:COMPOSE_PATH_SEPARATOR = ";"
    $env:COMPOSE_FILE = "compose.yml;profiles/backend-volume.yml"
    python benchmarks/http-servers/run.py --scenario proxy --target gatel --target nginx --rounds 3 --duration 10
} finally {
    $env:COMPOSE_FILE = $previousFile
    $env:COMPOSE_PATH_SEPARATOR = $previousSeparator
}
~~~

To test dedicated HTTP workers, append `;profiles/proxy-workers.yml` to
the Compose file list on Windows or `:profiles/proxy-workers.yml` on Unix.
This assigns connections to eight independent single-threaded I/O runtimes
and sets the primary runtime to one worker. Compare against the same binary
with only `profiles/backend-volume.yml`. To compare seven workers, replace
`profiles/proxy-workers.yml` with `profiles/proxy-workers-7.yml`. Keep the same
client concurrency and CPU allocation. Append `profiles/proxy-local-reuse.yml`
after either worker file to prefer HTTP/1 upstream connections driven by the
same runtime. This is off by default. See the [HTTP/1 pool and tail latency
measurements](proxy-tail.md) for the trade-off on a shared 16-CPU host.

For a separate scheduling diagnostic on a host with CPUs 0–15 available,
append `profiles/proxy-cpus-7.yml` to the same list. This gives each proxy CPUs
0–6 and assigns the client and origin CPUs 7–15. Run only the proxy scenario.
Keep these results separate from measurements with unrestricted CPU placement.

On Unix prefix the same Python command with
`COMPOSE_FILE=compose.yml:profiles/backend-volume.yml`.

Rebuild the bench image before using `--no-build` with an older setup.
The runner wraps Alpine's dynamically linked wrk 4.2.0. Its `gettimeofday`
calls use `CLOCK_MONOTONIC` for elapsed time so a backwards wall-clock
step cannot wrap an unsigned latency into a spurious timeout. The same
histogram limit applies. For diagnostics `/usr/bin/wrk` runs the original
binary without the wrapper.

## Requirements

- Docker with Compose
- Python 3.11 or newer

## Running it

```bash
python benchmarks/http-servers/run.py
```

The first run builds three images and generates the files under test, so it
takes a while. Later runs reuse both.

Useful arguments:

```text
--rounds 3            rounds per target
--duration 10         seconds per round
--threads 4           wrk threads
--connections 128     concurrent connections
--warmup 3            seconds of warmup per target
--scenario proxy      run only this scenario (repeatable)
--target gatel        measure only this target (repeatable)
--no-build            reuse prebuilt images; never implicitly build missing images
--output-dir PATH     write results somewhere other than the default
```

Results land in `target/benchmarks/http-servers/<timestamp>/`:

- `report.md` — the comparison, per scenario
- `summary.json` — every round, machine-readable
- `raw/*.txt` — what `wrk` actually printed
- `payload-checks.json` — status, exact bytes and range headers checked before load
- `network-settings.json` — actual client TCP receive settings, captured before warmup
- `containers.log` — service logs, captured before cleanup even on failure

Container cleanup still runs if collecting or saving the service logs fails.

The unchanged wrk limit is 5 seconds. wrk counts a response completed beyond
that limit as a timeout, but excludes it from its latency histogram. Its
reported p99 and maximum can therefore remain below 5 seconds even when slower
responses occurred. Requests still in flight when wrk stops are also absent:
zero timeout counts do not prove that every request completed within the limit.
Check the over-limit completion count before interpreting tail latency. JSON keeps `timeout_errors` separately; `socket_errors` remains
the aggregate of wrk's connect, read, write and timeout counters. The report's
Errors column already includes timeouts; the separate column does not add them
again. See wrk's [completion accounting](https://github.com/wg/wrk/blob/4.2.0/src/wrk.c#L301-L325)
and [histogram bounds](https://github.com/wg/wrk/blob/4.2.0/src/stats.c#L19-L27).

Each completed round is saved immediately. Reported p90/p99 values are means
of the individual rounds' percentiles, not percentiles of pooled requests.
Warmup uses the measured concurrency and Range script, including nonzero offsets.
Ratios are `N/A` when Gatel is not among the measured targets. These small
fixtures fit in memory, and preflight checks read them before load, so the
comparison exercises warm files rather than cold-storage latency.

## Scenarios

| | What it exercises |
|---|---|
| `static-4k` | the per-request path: parse, route, open, send, keep alive |
| `static-1m` | streaming a body larger than any buffer |
| `static-10m` | sustained throughput, where the file system starts to matter |
| `range-10m` | a `Range` request for the first 64 KiB; its zero offset does not exercise seeking |
| `proxy` | the proxy path: connection reuse, header rewriting, and the pool |

Four additional controls are opt-in with `--scenario`: `static-64k`,
`static-65k`, `range-offset-10m` (64 KiB starting at 1 MiB), and `range-65k`.
They separate response size, file positioning, and Gatel's inline/streamed
boundary. The original five scenarios remain the default.

For performance changes, use the same harness/configuration to alternate a base
and candidate image on one host. Override the Gatel image with `COMPOSE_FILE`
and use `--target gatel --no-build`. Record both source revisions and actual
image IDs separately: the report's checkout revision alone does not identify
an externally supplied image. Prefer longer windows and several alternating
pairs over comparing a new runner against an old report.

## Fairness

Every server is configured to do the same work and no more: no access log, no
compression, no cache, `Accept-Encoding: identity` on every request. A server
asked to do less would look faster for a reason that has nothing to do with how
fast it is.

The proxy scenario points all three at the same nginx origin, so what is being
compared is the proxying rather than the backend.

Gatel now defaults to 128 active and 128 idle HTTP/1 connections per endpoint.
nginx here allows 128 idle connections per worker, and Caddy 2.9
defaults to 32 idle connections per host with no active limit. Idle capacity
is not an active limit. Preserve this default-profile comparison and use a
separate, explicitly budgeted profile before attributing differences to pool
implementation. Capture connection reuse, errors and resource use as well as
throughput. Gatel's image healthchecks are disabled only in this Compose setup;
the harness checks readiness without injecting periodic traffic into the load.

Harness regression tests (without Docker):

```bash
python -B -m unittest discover -s benchmarks/http-servers -p 'test_*.py'
```

## Large route table

To measure a fallback request behind 9,999 unrelated exact and prefix paths,
build the regular images first and run this from the repository root in PowerShell.
The preflight checks the same 4 KiB file as the single-route workload. The
measurements include file I/O, HTTP parsing and response delivery. They do
not measure configuration reload time.

```powershell
$previousFile = $env:COMPOSE_FILE
$previousSeparator = $env:COMPOSE_PATH_SEPARATOR
try {
    $profile = python benchmarks/http-servers/route_table.py --output-dir target/benchmarks/routes
    $env:COMPOSE_PATH_SEPARATOR = ";"
    $env:COMPOSE_FILE = "compose.yml;$profile"
    python benchmarks/http-servers/run.py --no-build --target gatel --scenario static-4k --rounds 3 --duration 8 --warmup 3
} finally {
    $env:COMPOSE_FILE = $previousFile
    $env:COMPOSE_PATH_SEPARATOR = $previousSeparator
}
```

On Unix use `profile=$(python benchmarks/http-servers/route_table.py --output-dir target/benchmarks/routes)`
and prefix the run command with `COMPOSE_FILE="compose.yml:$profile"`.
Pass `--mixed` to the generator to use the exact host `gatel-static` and a single
conditional exact route without a same-path fallback. This exercises Salvo's
partial plan and uses the same 4 KiB payload.
Pass `--native` to alternate single-segment and nonempty descendant templates
and serve the measured file through `/{**rest}`. Cargo fetches the pinned Salvo revision during the Compose build.
Use `--image` on the generator to select a locally tagged Gatel image and
`--routes 1` to remove the competing paths. Only compare Gatel runs under
this override. The other servers still have their usual configurations.

## Upstream connection budget controls

See [the 32/64/128 connection comparison](proxy-2026-12-26.md) for the workload,
per-phase timings and the cost of changing the default.

The [local comparison](performance-2026-12-26.md) includes matched named
upstreams. Both profiles use the same binary and backend. Only the maximum
active and idle connection counts change. The default scenario still uses its
original inline upstream. Build the benchmark images once before using these
commands. On Windows, run each command inside its own PowerShell scope and
restore the existing Compose settings after the test.

```powershell
$previousFile = $env:COMPOSE_FILE
$previousSeparator = $env:COMPOSE_PATH_SEPARATOR
try {
    $env:COMPOSE_PATH_SEPARATOR = ';'
    foreach ($size in 128, 32) {
        $env:COMPOSE_FILE = "compose.yml;profiles/proxy-$size.yml"
        python benchmarks/http-servers/run.py --no-build --target gatel --scenario proxy --rounds 3 --warmup 2 --duration 5 --output-dir "target/benchmarks/pool-$size"
        if ($LASTEXITCODE) { throw "Benchmark failed for pool $size" }
    }
} finally {
    $env:COMPOSE_FILE = $previousFile
    $env:COMPOSE_PATH_SEPARATOR = $previousSeparator
}
```

On Unix, prefix each Python command with
`COMPOSE_FILE=compose.yml:profiles/proxy-128.yml` or the corresponding
`proxy-32.yml` setting. Keep the client concurrency fixed at 128.

## Diagnosing receive-queue pressure

A 128-connection large-file run can consume much more kernel socket memory than
the server's process RSS suggests. On one 4-vCPU runner, a 32 MiB receive-buffer
ceiling let client socket memory reach 758 MiB. The run recorded TCP memory
pressure, receive-queue drops, retransmission timeouts and two responses completed
beyond wrk's 5-second histogram limit. This is a reproducible trigger in that
environment, not proof that every slow request has the same cause. The kernel's
[TCP memory controls](https://docs.kernel.org/networking/ip-sysctl.html) distinguish
per-socket receive auto-tuning limits from the global TCP page budget.

An optional Compose override bounds the shared client's receive buffers for a
separate diagnostic comparison:

```bash
COMPOSE_FILE=compose.yml:profiles/bounded-client.yml python benchmarks/http-servers/run.py --no-build
```

On Windows, separate the two Compose paths with a semicolon. The harness runs
Compose from this directory. Build the images first with the regular command,
or omit `--no-build`. Check `network-settings.json` and the report: this
profile should record `4096 131072 524288` bytes.

Apply the same profile to every baseline, candidate and reference server in a
comparison. Keep its results separate from the default profile: reducing the
receive window changes flow control and may affect throughput over higher-RTT
links. It is a benchmark control, not a production socket setting. In the paired
reproduction, the override reduced client socket memory to 57 MiB and removed
the recorded pressure/drops/retransmission-timeout counters, while throughput
changed by -1.4%; one pair does not establish a universal tail-latency guarantee.
See the [diagnostic run](https://github.com/salvo-rs/gatel/actions/runs/40814116374)
for both measurements of the archived `95642ddb` experiment binary and raw data.

A subsequent [extended-quantile run](https://github.com/salvo-rs/gatel/actions/runs/40820807989)
also exposed the control's limits: one baseline window with the 512 KiB ceiling
recorded 17 over-limit completions despite zero memory-pressure/drop counters;
zero-window transitions and probes were frequent. A lower ceiling can add flow
control stalls even on a colocated runner. Use the override to distinguish
pressure and flow control, not as a general latency remedy.

## 2026-10-29 inline-buffer validation

The [default-profile A/B](https://github.com/salvo-rs/gatel/actions/runs/40815218937)
alternated baseline `1bbdebfb` and runtime candidate `6568aad` on one
4-vCPU EPYC 9V45 runner. The production Dockerfile and dependency lock were
unchanged. It completed 84 exact-byte/status/Range preflights and 84 measurement
windows, about 39.9 million responses, with zero reported HTTP/socket/over-limit
errors on both sides. The 32/64 KiB response rates increased by 114%/129% and
mean round p99 decreased by 45%/40%. Sampled 64 KiB process RSS increased from
15.6 to 22.0 MiB; idle retention, active leases and allocator overhead are the
documented tradeoff.

[Higher-quantile checks](https://github.com/salvo-rs/gatel/actions/runs/40820807989)
used the same verified binaries and a done-only wrk callback, with no per-request
script callbacks. The 32/64 KiB p99.9 and p99.99 improved in those alternating
windows. [Fresh-process 10 MiB checks](https://github.com/salvo-rs/gatel/actions/runs/40821803810)
used four 120-second windows: throughput remained close; p99/p99.9 ranges
overlapped and candidate p99.99 was lower in both windows. Candidate maxima ranged from 1.92 to 2.88 seconds, versus
2.28 to 2.43 seconds for the baseline; the initial maximum difference did not
reproduce consistently. TCP pressure/retransmission events remained present.

These are scoped runner observations, not a production tail-latency guarantee.
Large-file delivery retains the baseline reader. Keep all original windows and
the separate controlled-profile failures when assessing this change; do not
merge measurements from different hosts or receive profiles.

## 2026-10-30 proxy reuse and bulk-file investigation

The [investigation report](proxy-range-tail-2026-10-30.md) records the HTTP/1
pool regressions, nonzero-offset Range changes and plaintext-only bulk output
policy. It includes production-binary identities, regression checks, the TLS
scope decision, retained failed experiments and latency/throughput tradeoffs.
Measurements from different hosts and source revisions remain separate.

## The files under test

Generated on first run into `fixtures/www/`, which is not tracked: eleven
megabytes of incompressible noise is not source, and a repository that carries
it pays for it on every clone. The bytes come from a fixed seed, so two
machines are reading the same thing — and the large files really are
incompressible, which keeps a server that decides to compress one from looking
fast.
