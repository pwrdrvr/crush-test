# Off-host HTTP benchmarks

Crush Test measures how a server handles the **same intended demand** under different schedulers. The reference workload is the Unslow basket service. Use a dedicated driver for comparisons. Use private Lambda workers to exercise an endpoint from several source addresses. [Pilot results](results/README.md) cover both.

| Question | Interface | Evidence |
| --- | --- | --- |
| Does a change save server CPU at fixed demand? | `experiment.py run STATE busy` | Shuffled, paired windows, identical due times, exact replies |
| Can I screen two rates before a longer run? | `quick`, `duration` | Matched 50k and 125k, same-binary repeats, CPU effects and time per protocol |
| What happens when a connection is occupied? | `bounded`, `lanes` | Missed admissions, accumulated waiting and validation time |
| Where does throughput flatten? | `pressure`, `headroom`, `upstream`, `width`, `sustained` | In-window correct replies per second, stability and independent tests of the driver, upstream and link |
| Can ephemeral sources send coordinated bursts? | `elastic.py run STATE --sources 4 --count 4 --burst 8` | Observed peer addresses, ports, barrier lag and every worker trace |
| Can I inspect a saved run without AWS? | `report.py EXPORT STATE --audit` | Raw replay, per-trial metrics, paired changes and an offline viewer |
| How did individual requests miss the deadline? | `crush-driver csv PLAN TRACE exceptions` | Timestamps, route, lane, previous-reply wait and terminal status |

**For the next Unslow comparison**, run `quick` to screen server CPU and keep the repeats. The [matched timing experiment](results/README.md#a-faster-way-to-screen-cpu-changes) used 7m52s of trial time for the short protocol and 22m59s for the long one. Measure tails separately. Even identical executables varied substantially at p99.9. For echo use `transfer8`. For short private simulations on a ready fixture use the configured source groups with `--sdk`.

## Why use a dedicated driver?

Artillery can run [private VPC Lambda workers](https://www.artillery.io/docs/reference/cli/run-lambda) and [HTTP scenarios with response hooks](https://www.artillery.io/docs/reference/engines/http). This is enough to exercise the service remotely. Its [arrival phases](https://www.artillery.io/docs/reference/test-script) create virtual users. A one-request scenario can approximate a target average request rate. Repeated requests inside a scenario depend on earlier steps. Neither approach preserves an exact per-request schedule on assigned reusable lanes.

The [HTTP response histogram](https://www.artillery.io/docs/reference/engines/http) measures time to first byte. Its extended total starts at request initiation. We also need the time a specific request waited for producer wakeup and lane availability, or a recorded decision to drop at its intended due time. Adding that behavior would require a custom scheduler and instrumentation. The original Crush Test package deploys regional oha and k6 callers. It has no matched arrival ledger or placement contract.

The reference adapter here accepts one static POST fixture per server process with a dynamic sequence echo. To integrate a different application, keep its independent response oracle and lifecycle counters. The Tokio lease workload needs per-lane generated responses. The Rayon search workload needs its own route and byte checks. Keep the common plan, evidence and placement checks.

## Start offline

For the installed CLI and the one-time optional worker deployment, see the [operator guide](GUIDE.md) or run `crush-test docs`.

Run these commands from `bench/`. Use Python 3.11+ on the controller and a Rust toolchain supporting edition 2024. The pilot used rustc 1.100.1 on Linux. Cargo.lock pins dependencies. No credentials or live service are needed here. If Node.js is installed, the tests also execute the viewer calculations on the published tables and compare them with the Python summaries.

```sh
cargo fetch --locked
cargo test --offline --locked
cargo clippy --offline --locked --all-targets -- -D warnings
cargo build --release --locked --offline
python3 -m unittest discover -s tests
target/release/crush-driver check profiles/steady.json
python3 experiment.py plan unused smoke
python3 suite.py unused smoke screen --plan --s3
python3 verify_results.py results
```

`suite.py --plan` prints plan hashes, a duration estimate, a trace space allowance and a cost reserve. It performs no cloud calls. The estimates use the pilot machine type and the selected checkpoint path. Refresh the rates if those change. The controller's remaining-budget input is a guard per launch. The operator tracks cumulative spend across launches and failures.

## Run a study

The [operator guide](GUIDE.md#dedicated-ec2-study) describes the launcher, private configuration, whole-guest reservations and checkpoints. The AWS adapter uses an existing network, base security group and external expiry guard. Two fresh On-Demand c7a.4xlarge guests use different client tokens, instance IDs, disks, private IPs and boot IDs in the same subnet and AZ. This establishes distinct guests. EC2 does not attest that they occupy different physical chassis.

```text
controller ── SSM ──► driver guest                 server guest
                      CPUs 0–11 ── POST /fork ──► CPUs 0–15
                      CPUs 12–15 ◄─ price RPC ─── web process
controller ◄── SHA-256 checked checkpoint after the window
```

Use a fresh private state directory `CT` containing a verified two-unit `grant.json`. Set `UNSLOW` to a clone containing the pinned source, and `REMAINING` to the uncommitted dollar balance. Use the same private config for all steps.

```sh
umask 077
crush-test --config study plan smoke screen --s3
crush-test --config study suite "$CT" smoke screen --source "$UNSLOW" --s3 --remaining "$REMAINING"
```

The command journals tokens before launching, prepares fixed inputs, executes the chosen panels and runs `down` in a `finally` block. It leaves a margin ahead of the one-hour guest expiry. A failed or incomplete panel must stay labeled incomplete. After checking `fleet.json` for cleanup, termination and disk-deletion witnesses, and each `storage.json` for closure, return the reservation through its authority. Reading the evidence requires no reservation.

Use `--reuse "$PREVIOUS_STATE"` in place of `--source` for an independent replication. This requires a trusted local archive with `frozen.json`. It rechecks all seven input files and the installed program hashes. Do not combine trials from different pairs into one block.

### Panel catalog

Each window starts new processes and warms the same persistent sockets it will measure. Rates are requests per second. `T` and `U` select stock Tokio and Unslow with 16 workers executing `/fork`. `TI` and `UI` execute the inline `/quote` control. `AA` and `UU` are independent repeats of the respective fork arms. `T1` is a one-worker Tokio control. The price service uses four Tokio workers by default. The generator uses eight Tokio I/O workers and a separate pacing thread for scheduled arrivals, except when explicitly varied.

| Panel | Workload | Blocks per setting | Warm + measured seconds |
| --- | --- | ---: | ---: |
| smoke | T/U, 1k | 1 | 1 + 3 |
| screen | T/U/TI/UI, 10k, 50k and 125k | 1 | 2 + 5 |
| light, medium, busy | T/U/TI/UI, 10k, 50k or 125k respectively | 8 | 10 + 30 |
| confirm | T/U and both repeats, 125k | 8 | 3 + 10 |
| quick | T/U and both repeats, 50k and 125k | 4 | 3 + 10 |
| duration | All quick trials interleaved with longer counterparts | 4 per protocol | 3 + 10 and 10 + 30 |
| control | T/AA/T1/U, 10k | 4 | 3 + 10 |
| pulse | T/U, 10k in groups of 1 or 32 | 4 | 3 + 10 |
| knee | T/U, 62.5k through 125k in steps of 12.5k | 4 | 3 + 10 |
| lanes, bounded | T/U, 125k, 64/128/256 lanes, queue or reject | 4 | 3 + 10 |
| pressure | T/U, 16/32/64/128/256 closed-loop lanes | 2 | 3 + 12 |
| headroom | T/U, 256 closed-loop lanes, 4/8/11 generator workers | 4 | 5 + 15 |
| upstream | 256 lanes, T/U with 8 price workers and TP4/UP4 with 4 price workers | 4 | 8 + 12 |
| width | T/U, 384 and 512 lanes, 8 generator workers plus a 6-worker check at 512 | 4 | 8 + 12 |
| sustained | T/U, 512 lanes, 6 generator workers, fixed 160k, 200k, 225k and 250k | 4 | 8 + 18 |
| transfer8, transfer | T/U, streaming 8 and 64 KiB POST /echo, 1,500/s with 8 or 128 lanes respectively | 4 | 2.5 + 8 |

Arm order is reproducible and balances positions and preceding arms over complete Williams designs. Settings run in listed order. The two-arm smoke and short rate screens are exploratory. Use the block as the paired observation. Do not treat millions of individual requests as independent replications.

For a short CPU screen, run `quick` on a fresh verified pair with a frozen build. It contains 32 windows. To assess the shortcut use `duration` alone. This panel balances the four rate and duration combinations across blocks. It keeps the same treatment order for the two protocols at a given rate and block. Dropping the long windows from it yields the exact `quick` schedule. The combined panel controls for guest differences and varies both warmup and measurement length.

Read `repeatability.md` in the export. The pilot chose a two-percentage-point tolerance for the short versus long CPU effect at each rate, with a matching sign and healthy delivery and load sources. This is a screen for a large change. Compare the absolute differences between same-binary repeats with the acceptable regression size before using p99 or p99.9 to make a decision.

Before either echo panel, the two hosts open a TCP stream on the same private service port. Each direction warms up with 4 MiB and then sends three 128 MiB samples. The receiver compares every byte and acknowledges each sample. Both observers must measure over twice the planned rate in **each** direction. The calculation includes an allowance of 512 bytes per message. The test also requires that the planned rate and observed directional averages stay under half of the 6.25 Gbit/s NIC baseline and that five ENA allowance counters remain clear. These are sequential bandwidth checks. They do not prove full-duplex capacity. Echo bypasses the price service. The frozen basket executable already implements this route. The controller stages the matching transfer commands separately and records the helper hash.

In the three capacity follow-ups (`upstream`, `width` and `sustained`) the generator keeps CPUs 0–7. The price service gets 8–15, except the four-worker controls on 12–15. The controller checks every child thread’s actual CPU affinity before measurement. The server may hold 512 client sockets and 512 mock connections. Its helper raises only its own inherited soft descriptor limit to 2,048 when needed and fails if the existing hard limit is too low. These settings retain the same server and client binaries. Each panel records a fresh private link calibration. For small responses, compare that result with the observed NIC rates after the run.

`capacity.md` reports stability and headroom by setting. Its descriptive thresholds are the pilot’s choices. A clean window needs no drops or errors, at least 99% in-window delivery for scheduled demand, at most 3% goodput CV across one-second bins, under 80% CPU for each auxiliary process, under 50% directional NIC use, complete and clear ENA counters and over 2× independent link margin. Review the response to increases in generator workers and connections separately. An additional gain over 5% at the last step calls a plateau into question.

### Replay and report

```sh
python3 inspect_run.py "$CT"
python3 report.py "$CT/export" "$CT" --audit --closed
python3 verify_results.py "$CT/export"
python3 verify_results.py "$CT/export" --archive "$CT/portable-results.zip"
```

The optional archive contains the named result tables, offline viewer, public evidence record and any included pilot figures, with a SHA-256 manifest. It requires a closed export and a new output path. It ignores all other files and rejects common machine and network identifiers. Review the contents before sharing. The report and viewer work locally without AWS credentials or network access.

Prefer `transfer8` when validating large bodies. The original 128-lane `transfer` profile synchronized a large warmup wave and encountered bandwidth allowance events on the first pilot. Both profiles use the same offered rate and preflight. New runs save separate ENA deltas for setup through warmup and the measurement through drain. Both intervals must be clear.

The default export refuses incomplete panels. For a suite stopped by a bandwidth allowance, `--closed --record-stops` allows a narrow exception for the two echo panels. The exporter replays the entire attempted prefix, verifies the planned order and requires the first ENA increase on the very last trial. It excludes the **whole panel** from comparisons, records its trial hashes and counters in `evidence.json`, and marks the viewer. Missing counters, other failures or gaps still stop the export. This is an account of completed experiments and the interruption. It cannot establish a full-suite verdict.

For closed-loop panels, run `python3 lane_spread.py EXPORT/lane-spread.csv STATE [STATE ...]` with the same order of audited guest pairs as the export. For each trial the analyzer picks the fastest and slowest seconds on even-numbered lanes, compares those seconds on the odd lanes and counts how many odd lanes slowed. The one-second completion bins exclude drain. The two halves share infrastructure and are correlated. This helps distinguish a widespread slowdown from a few unlucky sockets. In the pilot, `python3 plot_lanes.py results` draws the eight-price-worker example on guest pair 4.

For scheduled traffic use `python3 deadlines.py EXPORT/deadlines.csv STATE [STATE ...]` in the same pair order. This optional table has one row per scheduled trial with a late validated reply. It reports which phase first crossed the deadline, the total time in each phase for these replies in milliseconds (six decimal places), the count that would still be late with a write-based clock and the shortest inclusive range of intended times covering at least 99% of that trial’s misses. The earliest interval wins a tie. The lane count includes every affected lane within its endpoints. Drops appear separately in `trials.csv`.

In this table a **slow exchange** spent more than the entire deadline between first write and validation. `slow_send_span_ns` and `slow_end_span_ns` give the range of those write and validation times across the window. `linked_misses` counts later misses with shorter exchanges that were continuously blocked behind a slow exchange on the same lane. Each step requires positive waiting and a prior completion exactly equal to release plus prior-reply wait. A break in the chain ends the count. A new slow exchange starts its own chain. `linked_late_starts` counts the linked misses already late at first write. `longest_chain` includes the initial slow exchange. These counts describe observed dependencies and cannot identify why the initial exchange stalled.

To reconstruct queue depth at one-millisecond boundaries on an audited run, use `python3 backlog.py STATE sustained EXPORT/backlog.csv --rate 250000 --pair 4`. Each excerpt spans the first sampled peak of unfinished requests and up to 60 ms on either side. The release, first write and validation events are counted in half-open milliseconds. The queue is sampled immediately before each right edge. Late replies count against their intended millisecond. Drain is checked separately. For the pilot, `python3 plot_queue.py results` reproduces the [two busiest Unslow queues](results/backlog.svg) from those excerpts.

Use `--audit` to replay every panel, or run `experiment.py audit STATE PANEL` on individual panels and export from the resulting audit records. Replay checks placement, hashes, grant timing, order, complete trial IDs, exact plans, HTTP counts, persistent peer ports and trace checksums, then regenerates the summaries from the raw arrivals. `report.py OUT STATE [STATE ...]` refuses missing audits, incomplete planned suites, partial panels, stale rows, repeated hosts and unmatched binary or plan identities.

Open `explore.html` directly in a browser. Change the panel, treatment or metric to see individual paired changes. Expand **Individual measurements** to inspect each arm and its late replies. If a fixed-rate block misses delivery, the viewer shows both the full comparison and any eligible subset. The cards retain every block. Same-binary comparisons also show the median absolute change. The time series shows correct in-window completions for each second. The export also includes `trials.csv` (one row per trial, including the per-second counts as a JSON array), `pairs.csv` (paired percentage changes) and `summary.csv` (all-block and clean-block statistics). Positive changes mean a larger value in the candidate. `verify_results.py` checks the table accounting and regenerates the paired tables and viewer from the export without access to AWS, raw traces or Rust. Raw evidence, addresses and launch ledgers stay in private state directories.

Use `--closed` after teardown to require a recorded close within the allocation, stable and distinct guest boot identities across the suite, matching build artifacts, removed disks and closed temporary buckets. It writes `evidence.json` with a redacted summary, transfer preflight data when applicable and checksums for the EC2 tables and viewer. This summarizes local verification. The original private records are needed to audit guest identity independently.

Closed reports also replay completed Lambda trials and include `lambda.csv` when present. Every row carries a digest of its ordered worker trace hashes. The evidence record binds those digests to the guest pair and includes the table's file digest. For older archives only, pass `--legacy-memory` when the original worker allocation is independently recorded. An unbound worker table cannot be verified or packaged with a different study.

The controller checks all recorded trial and checkpoint intervals on a pair, including stopped transfer panels. New Lambda trials retain controller start and finish timestamps as well as each worker's barrier lag and drain duration. Older worker records use the scheduled barrier, lead time and measured drain to bound the workload. The latter check cannot recover controller setup and teardown timestamps that were never recorded.

For an audited long panel, `python3 stability.py "$CT" busy portions.csv --seconds 10` splits each trace into disjoint portions. It groups by **due time** and keeps all resulting completions, including drain. This checks how tails move during a run. Keep the original trial as the unit of replication. No sub-window CPU is inferred.

A panel's `plan.json` is materialized before traffic. Each trial has `profile.json`, `events.gz` and `result.json`. By default the driver transfers the gzip file over the existing authenticated SSM connection. `--s3` uses a new blocked-public-access bucket in the trial region, a short-lived signed PUT for one object, verified local copy, conditional object deletion and bucket deletion. A one-day object expiry is a fallback. Never delete an unverified checkpoint to make cleanup look successful.

## Measurement contract

The Rust binary accepts strict JSON [examples](profiles/). Each fixture describes one POST path, exact UTF-8 body and expected response. The reference uses a 290-byte JSON order, an independently generated 68-byte oracle, HTTP/1.1 200, exact Content-Length and matching X-Sequence. Redirects, chunking, compression, malformed or ambiguous lengths, unexpected bodies and sequence errors fail validation. The staged [adapter](unslow/stage.py) changes the private listener, price address and peer checks, leaving the application work intact. The control protocol opens and warms every connection before starting counters. It stops counters after drain, before closing sockets and compressing data. Server and price process windows include the short control barriers. Costs come from process user/system time and voluntary/involuntary switches per validated reply. Whole-guest ticks are diagnostic.

- For scheduled traffic, zero-based index `i` is due at `floor(floor(i / burst) × burst × 10^9 / rate)` ns. It uses lane `i mod lanes` and fixture `(i + seed) mod number_of_fixtures` with unsigned 64-bit addition. The full schedule is independent of network completions. Every arm uses the same workload except for the designated handler change. The current Unslow adapter serves one path per trial. The native driver supports several paths on a compatible server.
- **Queued** arrivals wait behind previous work on the same lane. An arrival released after the window expires is counted as dropped. **Bounded** additionally drops an arrival when that lane had unfinished work at the intended due time, even if the producer wakes late. After a socket fails, subsequent scheduled arrivals on that lane are counted as broken. A request has a 3 s I/O timeout and the trial has an 8 s drain guard. Incomplete evidence fails the audit.
- **Capacity** issues the next request as soon as that lane is available, stopping new work at the boundary. It has no fixed offered schedule. Compare validated replies completed inside the measured window. Also inspect per-second stability, drain, driver and price CPU, independent worker-count sensitivity, directional NIC use and ENA allowance counters before claiming a peak.
- All four timestamps use one generator monotonic clock. Release is the producer timestamp just before enqueue. Send is just before the first application write, not a wire timestamp. Completion follows byte and identity validation. Report due-to-release, release-to-send, send-to-validated and due-to-validated nearest-rank percentiles in µs. The pilot's 5 ms deadline is diagnostic. A late correct response still counts as correct. `late_starts` counts starts after that same deadline. Goodput excludes replies completed in drain. The on-time fraction divides all correct replies within the deadline, including qualifying drain, by all offered requests. A drop reduces this fraction even when the p99 of successful requests improves.
- `offered = admitted + dropped`, `admitted = sent + write_errors`, `sent = correct + reply_errors` and `correct = in_window + drained`. Drops and errors have separate denominators from latency. Reconcile per route, warmup, sockets and downstream calls. Compare total replies for CPU costs and in-window replies for throughput.
- `diagnose` selects correct events at or above that trial's p99, including ties. It splits each into producer delay, the residual wait for the preceding lane response, dispatch after the lane is free, and send through validation. The last interval includes the network and price service. This decomposition never adds percentiles from different events.

### Trace format and portable interface

```sh
target/release/crush-driver check PLAN.json
target/release/crush-driver measure PLAN.json events.gz DRIVER_PRIVATE_IP SERVER_PRIVATE_IP:17831
target/release/crush-driver replay PLAN.json events.gz
target/release/crush-driver diagnose PLAN.json events.gz
target/release/crush-driver csv PLAN.json events.gz exceptions > exceptions.csv
```

For an external fixture, run `measure` on a reserved generator only after the controller confirms separate host identities. Read the `warm` JSON line, start counters, send `start` on stdin, read `drained`, stop counters and send `close`. Read the final summary and check exit status. Bare private addresses alone cannot prove guest isolation. The AWS runner supplies placement and observed-peer checks.

The offline `csv` command verifies the entire trace before writing. Omit the filter to export all arrivals. Choose `drops`, `deadlines`, `tail` (at or above p99, including ties) or `exceptions` (drops, errors, late replies and drain). Rows are in lane order. Sort by `index` for the original scheduled order. Absent timestamps on dropped requests are blank. For each correct response the last four columns add up to scheduled arrival through validation. For pressure runs the starting point is lane availability.

Each single gzip member starts with `CT01` and the 32-byte SHA-256 of the Rust-serialized plan. For each lane in order, read a little-endian u64 count, then that many `<QQQQB` records (33 bytes). Fields are due, release, send and end in ns, then status (0 correct, 1 busy, 2 expired, 3 broken, 4 write error, 5 reply error). Dropped rows have zero send and end. Reconstruct the request index from `ordinal × lanes + lane`. Replay validates each admission decision. Windows are capped at 8 million records, 120 s, 512 lanes and 250k/s scheduled. The bounds protect memory. They do not guarantee achievable throughput.

## Reuse an existing scheduler fixture

**Tokio.** Keep the original scheduler-specific driver, stock client build and server. Its split fixture rotates the lanes, performs a handshake, warms each connection and checks each dynamic lease reply against the next successful sequence. The generic basket fixture cannot reproduce that protocol. For an offline report use a trusted matching checkout of Tokio containing `benches/scheduler/split_service.py`. The companion [lease report](lease_report.py) first runs the fixture’s `reservations(..., released=True)` and `audit` checks. It then reads the same verified bytes to separate producer delay from release-to-write delay, recomputes p50/p95/p99/p99.9 per route, and counts deadline misses, drops, admissions and drain. A dropped row's `decision_ns` is not a write.

```sh
PYTHONPATH="$TOKIO/benches/scheduler" crush-test lease-report \
  "$STATE/window.json" "$STATE/arrivals.csv" --deadline-us 5000
```

Use the original `PROBE_ARRIVALS` CSV. The private `window.json` contains the original `job`, expected run `id`, `reports` keyed by role, `hosts` reservation records, `start` and `end` in the same timebase as those records, and the archived `trace_sha256`. The controller can instead call `read_window(split_service, window, raw_bytes, deadline_us)`. Preserve its original binary hashes, placement witnesses and server-side counters. The reader supplements that controller. It never launches or attests live machines. This path has been exercised against the split fixture’s synthetic bounded-admission test.

**Rayon.** Keep the split runner’s pinned corpus, three search routes, expected response files, worker counts, offered schedule and checkpoint confirmations. The existing `ci/scheduler/service/src/load.rs` aggregates delay and latency. Retain due, producer release, first write attempt and validated completion per arrival before aggregating to make the full timing comparison possible. Aggregate percentiles alone cannot recover the missing intervals. The basket runner has no search-service adapter.

## Private Lambda traffic

[Deploy the pool once](GUIDE.md#optional-lambda-pool). Check it with `crush-test --config study pool status` before a run. If the pool is idle but has inactive workers, explicitly reactivate them with `crush-test --config study pool wake` and recheck readiness. Keep these trials outside the measured scheduler panels. A source group is a distinct function and security group in the configured subnet. [Lambda can share a Hyperplane ENI](https://docs.aws.amazon.com/lambda/latest/dg/configuration-vpc.html) across invocations. Count observed addresses at the service and reconcile them with ENIs. Multiple invocations alone cannot establish source diversity. These workers do not have independently reserved CPU.

For a brief, managed comparison use `suite` with `--compare-lambda`. For custom trial timing, use the lower-level commands below with a fresh reservation and four idle sources. Always reconcile and close the pair even if an earlier command fails. See the recovery steps below if an interruption left a trial active.

```sh
crush-test --config study fleet up "$CT" --remaining "$REMAINING"
crush-test --config study experiment prepare "$CT" --source "$UNSLOW"
crush-test --config study elastic run "$CT" --sources 4 --count 4 --rate 1000 --burst 8 --seconds 5 --sdk
crush-test --config study elastic run "$CT" --sources 4 --count 4 --rate 1000 --burst 1 --seconds 5 --sdk
crush-test --config study pool status
crush-test --config study fleet down "$CT"
crush-test worker-report "$CT" "$CT/workers.csv"
```

`--rate` and `--burst` apply **per invocation**. Each opens 16 persistent lanes. The controller schedules a future barrier, rejects late warmups, disables invocation retries and validates each returned trace. Worker signal lag measures when the handler signaled the child relative to the requested start. It excludes subsequent process scheduling and cross-host clock uncertainty. Merge only durations from individual requests, never worker percentiles. Keep these observations separate from scheduler comparisons.

Use `--lead-ms` to change the barrier lead time from 12.5 seconds after provisioning the test. Too short a lead aborts the run. The default worker size is 4096 MB. To change the memory allocation, adjust `memory_mb` and deploy the original ZIP again. Lambda may originate traffic on a link-local adapter inside the sandbox. The driver only accepts that source for a Lambda process with a matching private target on port 17831. The server must observe the permitted VPC interfaces.

Add `--sdk` to `run`, `idle` or `recover` to share boto3 connections across control operations. Both paths disable invocation retries. To compare end-to-end times with an existing four-source pool, pass `--compare-lambda` to both the planning and live `suite.py` commands. After the EC2 studies, it requests four separate bursts in CLI, SDK, SDK, CLI order with a 4.5 s lead and 5 s of traffic each. This uses a live guest pair, includes setup, cleanup and replay, and records the timings next to the trial evidence. Never run the comparison concurrently with a scheduler window. `worker_report.py` exports these timings with the checked Lambda metrics.

The native layer is built on Linux for x86-64 musl. [CloudFormation](cloud/elastic.yaml) creates a private, triggerless worker with no provisioned concurrency, seven-day log retention and no usable service egress at rest. The controller opens TCP 17831 solely between worker and trial groups, sets the private target and trial ID, then clears both and revokes the rules. A deployment stays installed between trials. Do not remove a shared deployment during routine EC2 cleanup.

## Recover an interruption

- Inspect the state journal. After a hard interruption of a Lambda test use `crush-test --config study elastic recover "$CT" --trial elastic-…` with its exact directory name, then verify `idle`. Recovery checks stack identity and the complete set of trial-specific peer rules, including multiple workers sharing a server group.
- Run `crush-test --config study fleet down "$CT"` for this pair only. It reconciles launch tokens, verifies termination, requires deletion evidence for both guest disks, removes owned temporary groups and checks shared ingress. A missing token or ambiguous identity requires reconciling the ledger. Do not issue a pool-wide shutdown. Release the reservation only after verified cleanup.
- Inspect any open `storage.json`. Run `crush-test --config study experiment recover "$CT" PANEL` for a journaled transfer. Use `transport` for an interrupted transport probe. Recovery checks the original account, region, pool and allocation even after expiry. It verifies outstanding objects against the recorded keys, sizes and digests before removing them and the bucket. Keep prior verified trials. An abandoned panel never earns a full-series verdict.
- Use a fresh state and grant for new measurements. The same binary archive is reusable. Sensitive state belongs outside Git.
