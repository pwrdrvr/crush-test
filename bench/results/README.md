# Crush Test on the Unslow basket service

**Use the reserved pair for comparisons. Use Lambda for traffic shape and source diversity.**

**At 125,000 requests/s Unslow used less server CPU in all 32 matched blocks. At 50,000/s it used more in all 16.** These checks use the eight-task basket route, 128 persistent connections, steady queued arrivals, 10 or 30 s measured windows and the primary Tokio and Unslow arms. Across four independent guest pairs at 125k/s, the six setting medians ranged from 21.1% to 21.9% less CPU per correct reply. At 50k/s the three setting medians were 6.5% to 7.6% higher. All 180 million scheduled requests in these contrasts validated. Repeats, five-second screens and bounded admission are reported separately.

Unslow cost more CPU on the inline control at both rates. At 10,000/s, grouping requests in bursts of 32 reversed the CPU ordering on both pairs tested.

**Start with the 32-window CPU screen.** It took 7m52s of trial time against 22m59s for the long version. At 125k/s two identical Unslow runs could differ substantially at p99.9 even in the long version. Keep same-binary controls for tail work.

The EC2 comparison tables cover 450 windows on five guest pairs. Of 870,996,647 arrivals, 869,977,141 validated, 1,019,500 were rejected on busy lanes and six expired at the producer. Every sent request validated. This includes deliberate overload. The stopped nine-window prefix and the Lambda simulations are separate. See [the closure and replay record](evidence.json).

[Open the interactive report](explore.html) locally. Select a guest pair and experiment, then choose a comparison. Expand the settings table for all arms or rates. Select a metric and expand **Individual measurements**. A delivery warning shows when keeping only qualifying blocks changes the direction. The chart below the tables shows validated completions in each measured second.

| File | Unit of observation |
| --- | --- |
| [trials.csv](trials.csv) | One window, including validated bytes, deadline and drain counts, second-by-second goodput, process and NIC counters, hashes and timing decomposition |
| [pairs.csv](pairs.csv) | One same-block contrast with matched binaries and client plans |
| [summary.csv](summary.csv) | Median, range, direction count and clean subset for each contrast on a specific guest pair |
| [deadlines.csv](deadlines.csv) | Where late replies crossed the deadline in scheduled windows and how tightly they clustered |
| [backlog.csv](backlog.csv) | Queue depth around the largest millisecond sample in each 250k/s window |
| [repeatability.md](repeatability.md) | Same-binary changes, timing and fixed-rate screen checks |
| [historical.csv](historical.csv) | The two archived Intel orders and new runs summarized with the same paired estimator |
| [capacity.md](capacity.md) | Stability, margin and the reason for any failed capacity checks by setting |
| [lambda.csv](lambda.csv) | An independently verified fanout, with observed address and port counts |
| [transport.csv](transport.csv) | One transfer of a fixed, hash-verified checkpoint |

From `bench/`, use `python3 verify_results.py results` to reconstruct trial accounting, profile hashes, paired effects and the HTML viewer from the published tables. Read the [operator guide](../README.md) for full raw replay, provisioning and cleanup. Private checkpoints contain machine and network identifiers and remain outside this export.

## The high-load result

On the pinned basket application, moving from stock Tokio to Unslow reduced server CPU per correct `/fork` reply in **all eight** matched blocks. The median paired change was **−21.4%**, with the individual changes ranging from −21.8% to −20.3%. Scheduled-arrival p99 fell **83.2%** and p99.9 fell **78.3%**. The effect depends on the workload. Unslow used **17.4% more CPU** on the inline control.

| 125,000/s, 128 persistent lanes | Tokio fork | Unslow fork | Tokio inline | Unslow inline |
| --- | ---: | ---: | ---: | ---: |
| Server CPU, µs per correct reply | 48.67 | 38.35 | 28.18 | 33.06 |
| User / system, µs | 28.20 / 20.53 | 17.25 / 21.22 | 10.71 / 17.50 | 12.24 / 20.79 |
| Context switches per correct reply | 0.76 | 1.80 | 1.04 | 1.76 |
| p50 / p95, µs | 341 / 1,644 | 299 / 364 | 287 / 950 | 292 / 382 |
| p99 / p99.9, µs | 2,632 / 3,484 | 437 / 760 | 2,335 / 3,626 | 487 / 874 |
| Replies later than 5 ms, of 30 million | 1,039 | 3 | 2,361 | 1 |

Table entries are medians of trial-level measurements except the late reply counts. Percentages are medians of paired changes. The 32 trials scheduled **120 million requests**, each validated byte for byte, with zero drops or errors. 1,451 completed during drain. All traces replayed exactly. Aggregate generator process use reached 24.1% of its 12 CPUs, price service 38.6% of four, and the busiest NIC direction 9.2% of the documented baseline. No ENA allowance counters increased.

**What changed?** The fork CPU saving appeared in user time. System time and total voluntary switches rose. This rules out a simple explanation based on fewer context switches. The difference in CPU between the fork and inline handlers was about 20.5 µs on Tokio and 5.3 µs on Unslow. This includes interactions with queueing and cannot be treated as the cost of a single spawn.

**Where did slow requests wait?** For each trial take the replies at or above p99 and inspect those same arrivals. In the typical Tokio fork window, 55% had to wait for the previous reply on their lane, versus 4% on Unslow. Across those tails, prior replies accounted for 36.8% and 11.2% of elapsed time respectively. The median p99 delay before producer release was about 6 µs for both. Delay between release and first write was 1,611 µs versus 37 µs at p99. The rest includes the HTTP exchange, network, service and price call. The traces distinguish queueing from producer wakeup without assigning all delay to the scheduler.

## At 50,000/s the CPU result reverses

On fresh guests, Unslow used **7.57% more CPU** on `/fork` in the median of eight 30 s paired measurements. The individual increases were 6.73% to 8.81%. The inline CPU penalty was 23.5%. The two runtimes each served the same schedule, validated every reply and had no missed 5 ms deadlines.

| 50,000/s, 128 persistent lanes | Tokio fork | Unslow fork | Tokio inline | Unslow inline |
| --- | ---: | ---: | ---: | ---: |
| Server CPU, µs per correct reply | 39.98 | 43.10 | 31.13 | 38.42 |
| Context switches per correct reply | 2.61 | 2.88 | 2.16 | 2.82 |
| p50 / p95, µs | 216 / 281 | 225 / 289 | 211 / 275 | 222 / 284 |
| p99 / p99.9, µs | 331 / 541 | 341 / 534 | 315 / 518 | 331 / 530 |

The median paired p99 change for fork was +3.48%, spanning −16.1% to +33.2%. Neither direction was consistent. In the median window, no p99-tail event waited for a previous reply on its lane. This makes the larger queueing penalty at 125k an important part of the explanation.

The 32 measured windows took 22 min 21 s, 48 million replies validated, and 338 finished in drain. Peak trial-average client CPU was 16.73% of the assigned 12 vCPUs. The price process peaked at 16.34% of its four. The busiest NIC direction stayed below 3.68% of baseline, and ENA allowance counters stayed clear.

## The latency benefit starts before the CPU saving

![Paired changes in CPU and p99 by offered rate with observed ranges](crossover.svg)

On a third guest pair, four matched 10 s blocks at each rate reproduced the direction of both longer studies. The generator offered 45 million arrivals across 48 windows. Every request validated, including 1,183 during drain. Of those 45 million, 148 missed the 5 ms deadline, all on stock Tokio. These are paired median changes for Unslow relative to Tokio on `/fork` with 128 lanes.

| Offered/s | Server CPU | p99 | p99.9 | Blocks using less CPU |
| ---: | ---: | ---: | ---: | ---: |
| 62,500 | +7.1% | −3.7% | −35.2% | 0/4 |
| 75,000 | +5.2% | −12.2% | −58.5% | 0/4 |
| 87,500 | +2.7% | −62.2% | −76.0% | 0/4 |
| 100,000 | −6.7% | −78.8% | −78.8% | 4/4 |
| 112,500 | −15.7% | −80.2% | −77.9% | 4/4 |
| 125,000 | −21.1% | −76.1% | −48.9% | 4/4 |

The first tested rate with a median CPU saving above 5% was 100,000/s. One block at that rate saved only 3.4%. The gap in CPU cost had reversed between 87,500/s and 100,000/s. This brackets the crossover for these guests, lane count, workload and client. It does not identify an exact threshold or a routing policy.

Tail magnitude moved across machines. At 125k the high-load CPU result stayed close to the first two pairs, but the p99.9 reduction was smaller on the third. Treat the favorable direction as more repeatable than a precise tail percentage.

## Replication and noise

The second pair used identical executable hashes, the same subnet and new guests. With eight balanced blocks at 125,000/s and a 3 s warmup followed by 10 s of measurement, the median changes on `/fork` were **−21.8% CPU** (range −22.7% to −20.8%), −79.7% p99 and −77.3% p99.9. All eight blocks favored Unslow on all three metrics. All 40 million replies validated across the four arms, which included stock and Unslow repeats. The panel took 7 min 58 s, including checkpoints. A short panel is a useful first screen when the effect is large.

| Same binary run twice | Median absolute CPU change | p99 | p99.9 |
| --- | ---: | ---: | ---: |
| Stock Tokio | 0.38% | 5.82% | 7.65% |
| Unslow | 0.44% | 7.26% | 22.53% |

At this duration the Unslow p99.9 noise exceeds the planned 10% regression tolerance. Check the longer protocol and additional blocks before interpreting a small tail change. The historical loopback archive used different machines, CPU boundaries and trial lengths, so it cannot establish how much off-host operation alone changed either variance or speed.

## Arrival shape changes the result

At 10,000/s, each of the four settings below used four paired blocks per guest pair. Median percentage changes are Unslow relative to Tokio. The burst sends 32 scheduled requests every 3.2 ms, keeping mean demand fixed.

| Arrival spacing | Pair 1 CPU | Pair 2 CPU | Pair 1 p99 | Pair 2 p99 |
| --- | ---: | ---: | ---: | ---: |
| One every 100 µs | +10.5% | +24.4% | +10.2% | +13.9% |
| Groups of 32 | −6.3% | −8.2% | −8.4% | −8.3% |

The direction repeated. The magnitude varied, especially at light steady demand. Bursts also raised absolute p99 for both engines. The one-worker Tokio control at 10,000/s used 41.2% less web CPU than 16-worker Tokio. This makes the worker count a necessary control when interpreting a light-load regression.

The single expired arrival in the exploratory screen was due 8 µs before close and released 17.624 µs after its due time. The generator never wrote it to a socket. Starting the clock only after producer wakeup would hide that delay.

### Do the short tails move inside the same process?

As an exploratory check, split every long trial into three disjoint ten-second intervals by intended arrival. Keep a reply in its original interval even if it finishes later. At 125k the median absolute first-to-last p99.9 change was **4.61% for Tokio** and **22.56% for Unslow** on the fork route. The previous same-binary repeats on fresh guests showed a similar scale of noise even though the processes restarted. Process restart cannot explain all the variation. At 50k the corresponding figures were 0.92% and 2.23%.

In the high-load comparison every first, middle and final portion favored Unslow for both tail metrics across all eight blocks. The median paired p99.9 improvements by portion were 73.2%, 81.0% and 78.4%. Count these as sensitivity checks on eight blocks. The intervals are correlated and have no separate process CPU measurements. See the [125k portions](busy-intervals.csv) and [50k portions](medium-intervals.csv).

## Did the results become more consistent?

The off-host high-load p99 result varied less across blocks. **Unslow p99.9 still varied substantially.** We recalculated the published [Intel basket records](https://github.com/pwrdrvr/unslow/tree/3a7e332d26b342b9b99065d994093556e3572120/experiments/http/wide/results/intel-service) without running any more same-host traffic. The table covers eight matched blocks per row at 125,000/s on `/fork`. It uses the same median of paired percentage changes throughout. The original report used ratios of medians.

| Series | Measured s | Web CPU change | All three processes | Spread of p99 change, points | Stock p99 spread | Unslow p99 spread | Unslow p99.9 spread |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Intel, order 337 | 0.53 | −13.4% | −8.0% | 49.35 | 36.35% | 29.63% | 20.46% |
| Intel, order 338 | 0.53 | −13.6% | −7.8% | 118.56 | 45.84% | 36.24% | 14.68% |
| Pair 1 | 30 | −21.4% | −12.0% | 1.60 | 0.35% | 9.25% | 18.84% |
| Pair 2 | 10 | −21.8% | −12.0% | 2.35 | 1.67% | 10.10% | 16.25% |

Spread of the paired effect is the median absolute deviation from its median, in percentage points. Spread within one runtime is the median absolute deviation divided by that runtime’s median. That second check matters because the two medians differ greatly. These statistics describe block-to-block variability. The separate A/A test measures back-to-back repeat differences under the same protocol.

**CPU accounting matters.** On pair 1, the web process alone saved 21.4%. Adding the price process yielded a 16.9% saving. Adding the driver as well reduced it to 12.0%. At 50k, web CPU rose 7.6%, web plus price rose 5.8% and all three rose 3.3%. The combined figure mixes load generation with the cost of serving the request.

The archive used 65,536 requests per high-load window, no warmed sockets and a different client clock. The new 10 s replication measured 1.25 million requests per window, with warmup before it. The off-host windows took longer than the archived ones. Estimates of variability changed along with window length, client, processors and load placement. There is no isolated estimate of the benefit of moving off-host.

The [recalculated series](historical.csv) also include 50k and the inline controls. Use `python3 history.py "$UNSLOW" results` from `bench/` with a local clone containing the pinned archive. The script checks both source hashes and runs no services.

## A faster way to screen CPU changes

**Use `quick` for a first CPU screen at 50k and 125k/s.** On the fifth guest pair the short protocol took **7 min 52 s** of trial time, compared with **22 min 59 s** for the long protocol. That saved about 15 minutes, or 66%. The timing sums 32 trials per protocol from setup through each local checkpoint. It excludes machine startup, shared setup, gaps between trials and teardown. Both protocols ran as part of one interleaved experiment.

| Offered/s | Short CPU change | Long CPU change | Absolute gap, points | Unslow repeat p99.9 difference, short / long |
| ---: | ---: | ---: | ---: | ---: |
| 50,000 | +6.46% | +7.56% | 1.09 | 2.14% / 1.74% |
| 125,000 | −21.85% | −21.48% | 0.37 | 47.79% / 25.63% |

Each of four blocks used both runtimes and a second run of each binary, with 128 persistent lanes and balanced order across all four combinations of duration and rate. Warmup and measurement changed together, from 3 + 10 seconds to 10 + 30 seconds. Gaps use unrounded numbers. Both comparisons met the screen's prespecified requirements of healthy windows, the same CPU direction and a gap within two percentage points. All 112 million replies validated. Of those, 2,924 finished during drain and 12,019 were over 5 ms. No drops or errors occurred. The busiest generator and price windows used 25.6% and 45.0% of their CPU sets. The busiest NIC direction used 9.2% of baseline.

**Keep the repeat controls.** The last column gives the median absolute percentage change within same-binary pairs. At 125k/s even the longer protocol gave p99.9 differences above the 10% regression tolerance. The CPU result was repeatable. Four blocks at each setting cannot establish equivalence for small effects or precise tails.

### One stock repeat looked steady by the second

In the first long 125k/s stock repeat on pair 5, goodput was 124,998.8/s and the within-window coefficient of variation was only 0.07%. Yet p99.9 reached **77.27 ms**, with 5,962 replies later than 5 ms. Only 16 requests spent over 5 ms between write and validation. Their first writes spanned 179 µs across 16 connections. About 208 ms later, all 16 replies validated within 154 µs of each other.

The lane timestamps link **5,799 additional misses** to those exchanges. For each link, the later request was already released when its predecessor completed, and its wait ended at that exact completion. The longest sequence included 374 replies. The trace identifies the affected connections and the subsequent queueing. It cannot distinguish a transport event from a pause elsewhere on the request path. The stock repeat stays in the results.

## Occupied lanes explain part of the long tail

The third pair ran the same nominal 125,000/s with two admission policies. Queued traffic waits behind earlier work. Bounded traffic drops a request if its assigned connection was still busy at the intended arrival. The generator decides from the recorded completion time, even when it wakes late. These are client policy drops. No server returned an HTTP error.

Each cell covers four trials with **five million offered requests per arm**. The p99 columns are medians over trials, in milliseconds, among correct replies. On-time percentages and drop percentages use all offered requests.

| Lanes | Engine | Queued p99 | Queued within 5 ms | Bounded p99 | Bounded drops | Bounded within 5 ms |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 64 | Tokio | 3.208 | 99.8445% | 1.278 | 11.5868% | 88.4132% |
| 64 | Unslow | 0.571 | 100% | 0.501 | 1.0263% | 98.9737% |
| 128 | Tokio | 2.443 | 99.9962% | 1.996 | 5.5576% | 94.4424% |
| 128 | Unslow | 0.619 | 100% | 0.555 | 0.0547% | 99.9453% |
| 256 | Tokio | 2.784 | 99.9992% | 2.514 | 2.1387% | 97.8613% |
| 256 | Unslow | 0.609 | 100% | 0.620 | 0.0259% | 99.9741% |

**The faster-looking bounded result delivered less work.** With 64 lanes, Tokio had no late bounded replies, yet the client rejected 579,342 of five million arrivals. Across all bounded windows 1,019,500 arrivals found busy lanes and three more expired at the end of the window. The remaining 28,980,497 replies validated, one later than 5 ms. No paired block in this panel cleared the clean fixed-demand requirement.

With queuing, Tokio's median share of p99-tail replies waiting for a previous response fell from 98.5% at 64 lanes to 49.8% at 128 and 11.0% at 256. The latency gap persisted at 256. At 64, one last arrival expired at the producer and 7,775 replies exceeded 5 ms. Of the latter, 5,528 had due times in the same one-second interval of a single trial. In that trial, 92.7% of the elapsed time across late replies was waiting for prior replies. This identifies where delay accumulated, without attributing its initial cause to a specific scheduler operation.

## Concurrency and auxiliary limits

The first pressure sweep used two matched blocks per setting, 3 s warm and 12 s measured, with no fixed arrival rate. Each entry is the median rate of correct replies completed inside the measured window. Latency in this mode starts at lane availability.

| Lanes | Tokio correct/s | Unslow correct/s | Tokio max CV | Unslow max CV |
| ---: | ---: | ---: | ---: | ---: |
| 16 | 79,162 | 80,926 | 1.74% | 2.25% |
| 32 | 106,740 | 135,102 | 2.23% | 1.64% |
| 64 | 163,174 | 207,449 | 2.06% | 4.01% |
| 128 | 261,487 | 269,760 | 4.00% | 8.32% |
| 256 | 294,051 | 344,236 | 5.70% | 11.95% |

Those last two rates are observations at 256 lanes. Both rose substantially from 128. The 256-lane samples exceeded the chosen 3% within-window CV limit, and the mock service consumed up to 84.1% of four CPUs. The client peaked at 32.7% of twelve, NIC utilization at 25.2% of baseline, and no ENA allowance exceeded its limit. The mock was a possible bottleneck. This first pressure sweep lacked an independent bandwidth probe. See [all the window checks](capacity.md).

### More client workers did not increase goodput

The third pair held 256 persistent lanes constant and varied the number of generator I/O workers. Each setting had four blocks, 5 s warm and 15 s measured. All 111,513,800 responses validated. The two runtimes alternated within each setting. Worker settings ran in sequence.

| Driver workers | Tokio correct/s | Unslow correct/s | Tokio max CV | Unslow max CV |
| ---: | ---: | ---: | ---: | ---: |
| 4 | 307,436 | 338,311 | 1.09% | 12.54% |
| 8 | 297,035 | 332,568 | 5.91% | 12.24% |
| 11 | 272,301 | 306,408 | 1.95% | 11.69% |

The 8-to-11 step coincided with 8.3% less median throughput for Tokio and 7.9% less for Unslow. Four workers delivered 3.5% and 1.7% more than eight. These are differences between setting medians, vulnerable to time trends. The generator used at most 33.7% of its 12 CPUs in a window. The mock price service reached 86.6% of its four. Per-worker saturation is still possible. The private link calibration happened **after** this sweep, so the report marks the sweep's independent preflight as missing.

### Extra upstream workers did not remove the variation

The fourth pair used 8 s of warmup and 12 s of measured demand. A four-arm block held 256 connections and eight driver workers on CPUs 0–7. Both the price CPU set and worker count changed, from four to eight. The web process retained its separate 16-vCPU guest. All 61,771,574 measured replies validated. The two hosts observed at least 4.98 Gbit/s in the sequential calibration, more than triple the highest trial-average traffic in any direction.

| Price CPUs | Runtime | Median correct/s | Maximum price CPU | Maximum goodput CV | Windows passing checks |
| ---: | --- | ---: | ---: | ---: | ---: |
| 4 | Tokio | 309,816 | 82.2% | 0.74% | 0/4 |
| 4 | Unslow | 339,187 | 89.1% | 9.70% | 0/4 |
| 8 | Tokio | 306,889 | 48.5% | 1.16% | 4/4 |
| 8 | Unslow | 328,871 | 54.2% | 10.31% | 0/4 |

Changing the upstream allocation coincided with a paired median goodput change of −1.05% on Tokio and −2.98% on Unslow. The four Unslow changes ranged from −11.16% to +8.72%. This rules out an easy fix by doubling upstream workers under these conditions. The experiment cannot rule out all upstream effects.

### Do a few connections explain the uneven throughput?

In each 12-second window with eight price workers, select the fastest and slowest seconds by the total goodput of **even-numbered lanes only**. Compare the odd lanes in those same two seconds. The median decline on the odd half was **25.33% for Unslow** and **2.82% for Tokio**. All 128 odd connections slowed in each of the four Unslow windows. The corresponding counts for Tokio ranged from 120 to 128, with a much smaller decrease in rate.

The large dips affected many connections together. This is an exploratory diagnostic. The halves share two kernels, the driver, both services and the same network. It does not isolate the scheduler as the cause. A useful next trace would correlate per-second service CPU, runnable tasks and upstream wait with these same windows.

![Correct replies per second on odd lanes, comparing seconds selected on even lanes](lane-spread.svg)

The [lane checks](lane-spread.csv) include the half-lane rates for every closed-loop trial. Every bin reconciles to the original validated count and excludes drain.

### The 512-connection result

Increasing connections raised median goodput. With eight price workers, the last step from 384 to 512 connections added 2.4% for stock and 3.6% for Unslow. At 512 connections, eight client workers instead of six added 0.35% and 0.55% respectively to the setting medians. Each increase was below the 5% threshold for a material further gain. The settings ran sequentially. These percentages compare medians across settings.

| Lanes | Client workers | Runtime | Correct/s | Server CPU | Slowest to fastest second | Maximum CV | Passed |
| ---: | ---: | --- | ---: | ---: | --- | ---: | ---: |
| 384 | 8 | Tokio | 318,423 | 94.8% | 313,003–325,521 | 0.91% | 4/4 |
| 384 | 8 | Unslow | 343,526 | 74.7% | 312,264–393,854 | 6.57% | 0/4 |
| 512 | 8 | Tokio | 325,925 | 94.8% | 318,276–329,451 | 0.96% | 4/4 |
| 512 | 8 | Unslow | 355,906 | 76.6% | 322,040–399,679 | 5.42% | 0/4 |
| 512 | 6 | Tokio | 324,795 | 95.2% | 318,155–328,542 | 0.71% | 4/4 |
| 512 | 6 | Unslow | 353,952 | 77.0% | 330,304–382,609 | 4.09% | 2/4 |

At 512 lanes and eight generator workers, **Tokio sustained about 326k/s** over these four 12 s windows. The process averaged about 95% of the web guest. **Unslow's 356k/s is a median observation.** Every window exceeded the 3% variation limit. Only two of four passed after reducing the driver to six workers. The median decline on the held-out odd lanes fell to 10.05% in the six-worker setting. Longer runs and a broader sweep would be needed to estimate a maximum.

Across all 24 extended windows the client and mock stayed below 50% and 56% of their assigned CPUs respectively. The independent directional calibration exceeded three times the largest observed trial-average direction. All 97,161,196 replies validated, with 11,263 in drain and 30,954 later than 5 ms. Closed-loop latency measures from connection availability. It cannot substitute for a scheduled-arrival measurement.

### Matched demand up to 250k/s

**225k/s was the highest tested rate at which both runtimes passed every delivery, stability and headroom check.** At that setting the Unslow server used 27.36% less CPU per correct reply, with savings from 27.12% to 27.77% across four blocks. Scheduled-arrival p99 improved by 79.14% and p99.9 by 71.93%. Just one of 16.2 million Unslow replies exceeded 5 ms, versus 6,189 for Tokio.

Using 512 connections, six I/O workers plus an independent pacer and eight price workers, the fourth pair ran four matched blocks per rate. Each trial had 8 s warmup and 18 s of measured demand. Latencies below are medians of trial percentiles. The CPU change is the median of all four paired changes. Misses count validated replies later than 5 ms.

| Offered/s | Clean blocks | Web CPU | Tokio p99 / p99.9, µs | Unslow p99 / p99.9, µs | Tokio / Unslow misses |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 160,000 | 4/4 | −21.73% | 3,030 / 4,085 | 428 / 488 | 1,044 / 0 |
| 200,000 | 4/4 | −24.17% | 3,027 / 4,328 | 610 / 995 | 3,105 / 61 |
| 225,000 | 4/4 | −27.36% | 2,848 / 4,380 | 576 / 1,240 | 6,189 / 1 |
| 250,000 | 3/4 | −28.76% | 2,804 / 4,601 | 827 / 3,589 | 10,583 / 11,112 |

At 250k/s the final arrival of the first Tokio trial was due 4 µs before close. The producer released it 4.576 µs late, so no write took place. The loss belongs to the load generator. All four Unslow windows passed the delivery and headroom checks. The 250k/s level remains inconclusive for paired comparison. The generator's boundary behavior does not establish a server limit.

**One lost arrival changes which trials qualify.** Across all four pairs at 250k/s the median p99.9 change was −21.54%. Restricting the analysis to the three clean pairs changed it to **+16.44%**, above the 10% tolerance. Retain both views. Unslow's four p99.9 values were 1.436, 5.662, 5.359 and 1.819 ms. A favorable p99 masked this variation.

All 11,112 late Unslow replies at 250k/s had waited for a prior reply. That wait accounted for 66.9% of their elapsed time in total. Of the misses, 2,516 had already exceeded 5 ms before the first write and 5,746 shared one due-time second. In the two windows with p99.9 over 5 ms, the shortest due-time spans containing 99% of the misses within each trial were **29.400 ms** and **27.456 ms**. Each involved all 512 lanes. The worst write-to-validation interval for any Unslow request at that setting was under 4.77 ms. This is why the clock origin matters.

Of 120,240,000 arrivals in this sweep, 120,239,999 validated and 3,077 finished during drain. No errors occurred. Maximum client CPU was 51.4%, price CPU 39.9%, and the busiest NIC direction 18.3% of baseline. The slowest directional calibration was 4.99 Gbit/s, over four times the largest trial-average requirement. No ENA allowance events occurred.

### Two short queues explain almost all the late replies

In two Unslow trials, the 121 ms excerpts centered on the largest sampled backlog contained the due times of **11,095 of 11,112** late replies across the four 250k/s trials. At 17.609 s in block 2, 1,983 requests were due and unfinished. All 512 connections had an outstanding write and 1,471 additional requests were waiting for a first write. At 15.309 s in block 3, the corresponding counts were 512 and 1,290. At both peaks the producer had released every arrival due by the sample.

The other two Unslow peaks were 595 and 754 outstanding. Tokio peaked between 1,019 and 1,096 in all four trials. Each sample counts events up to, but excluding, the millisecond boundary. The traces show where the waiting accumulated. Locating the initiating stall would require time-aligned runtime, kernel and network observations.

![Two short increases in outstanding work and their corresponding valid replies per millisecond](backlog.svg)

[Millisecond samples for all eight windows](backlog.csv)

## The first large transfer hit a network allowance

The third pair measured 9.61 Gbit/s or more in both directions on sequential byte-checked streams. Planned demand for 64 KiB responses at 1,500/s was 0.793 Gbit/s in each direction, including a small framing allowance. The 8 KiB windows ran. The first 64 KiB window validated all 12,000 responses, but both guests reported increases in the ENA bandwidth allowance counters. The trial-average measured traffic was below 0.8 Gbit/s per direction. A fast sequential link and low average utilization did not rule out burst limits.

Those counters covered startup and warmup as well as measurement. The 128 lanes warmed in parallel, so each wave could offer 8 MiB at once. The old counters cannot localize the event. The runner stopped and excluded **all nine attempted windows** from the 16-window plan, including the eight 8 KiB windows. All nine traces remain replayable. The four timed Lambda trials planned afterward did not start on this pair.

### Eight lanes kept both network intervals clear

The retry on pair 5 kept the body sizes and 1,500 requests/s but reduced the maximum simultaneous 64 KiB warmup payload from 8 MiB to 512 KiB. The slowest measured link direction was 4.98 Gbit/s, over six times the planned load. The busiest observed direction averaged 0.790 Gbit/s. ENA allowance counters stayed clear on both hosts during setup and warmup and again during measurement. The retry changed both the guests and the lane count, so the original allowance event remains unexplained.

All **192,000** streaming echo replies validated across four paired blocks per size. Unslow used more web CPU per validated reply in every block. Median paired increases were **58.45% at 8 KiB** and **19.77% at 64 KiB**. This service mirrors bytes and makes no price call. The basket result does not generalize to it.

In the last 64 KiB Tokio window, eight slow exchanges across all eight connections finished within 157 µs of each other. Another 91 requests queued behind them. All 99 were over 5 ms and finished during drain. Delivery inside the window was still 99.175%. The p99.9 was 203.8 ms measured from the due time and 0.71 ms measured from first write. The trial remains included. This and the long stock repeat illustrate why a goodput percentage and an average link check alone cannot rule out stalls.

## Startup and checkpoint cost

A fresh pair took several minutes to launch. Installing and verifying a frozen build on pair 2 took 15.25 s after the machines became available. Pairs 3, 4 and 5 took 12.35, 13.94 and 15.45 s respectively. Between windows, a second optimization changed checkpoint delivery. For each size below we transferred the identical gzip file three times per path, alternated order and verified the digest after each copy.

| Compressed checkpoint | Median SSM | Median temporary S3 | Transfer speedup |
| ---: | ---: | ---: | ---: |
| 0.79 MB | 1.041 s | 0.444 s | 2.34× |
| 3.58 MB | 4.452 s | 0.640 s | 6.95× |
| 8.71 MB | 10.667 s | 1.114 s | 9.58× |

The service and generator were idle during this transport comparison. The timing includes copying and verifying an object but excludes one-time bucket setup and teardown. Use one private bucket per panel, remove the checked objects and delete the bucket. The controller retains local raw checkpoints before starting the next window.

## Private Lambda simulations

Four private VPC source groups each supplied one distinct source address observed by the service. With four invocations we saw 64 persistent sockets, with either 63 or 64 distinct numeric ports. Ports may be reused on different addresses. Eight invocations yielded 128 connections on the same four addresses. [Lambda can share a network interface](https://docs.aws.amazon.com/lambda/latest/dg/configuration-vpc.html), so changing invocation count is a connection control, without a guarantee of additional addresses.

The first worker attempt failed before measured traffic. Lambda exposed a link-local source inside its sandbox. Layer v2 accepts that internal source only for a configured private target on the trial port in Lambda. The service still checks observed peers against the VPC interfaces. The five completed first-pair simulations validated 120,000 of 120,000 replies. Of these, 562 exceeded 5 ms. The first two trials used 2,048 MB as recorded by the original deployment. Later trials record this field directly.

| MiB | Invocations | Burst per source worker | Requests/s | p99, µs | p99.9, µs | Over 5 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,048 | 4 | 1 | 4,000 | 2,300 | 11,074 | 118 |
| 2,048 | 4 | 8 | 4,000 | 1,152 | 9,238 | 56 |
| 4,096 | 4 | 1 | 4,000 | 1,714 | 8,946 | 66 |
| 4,096 | 4 | 8 | 4,000 | 3,535 | 21,823 | 142 |
| 4,096 | 8 | 4 | 8,000 | 2,826 | 11,959 | 180 |

Each row is a single 5-second run. We did not establish a reliable tail benefit from more memory. Workers warm separately before a common future start and merge request durations from their local monotonic clocks. Barrier lag only measures the handler's signal time. It cannot bound the skew between remote clocks, or the complete delay before the child writes. These measurements describe the load sources. They cannot substitute for exclusive generator CPU and matched scheduling.

### Four private sources in about 26 seconds

On pair 5, with the pool already installed and the EC2 guests ready, four workers each sent bursts of eight requests at an average of 1,000/s for five seconds. Every trial used a 4.5 s start lead. Each had four observed source addresses and 64 distinct ports. All 80,000 replies validated. The shortest remaining time after worker warmup was 3.04 s. Each trial included temporary access, startup, warmup, traffic, verification, checkpointing and removal of access.

| Order | Controller | Elapsed s | p99, µs | p99.9, µs | Over 5 ms |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | CLI | 34.94 | 3,680 | 12,436 | 124 |
| 2 | SDK | 26.10 | 1,616 | 8,341 | 45 |
| 3 | SDK | 25.70 | 1,195 | 4,782 | 11 |
| 4 | CLI | 34.35 | 3,805 | 19,896 | 127 |

Reusing SDK connections cut the median time from **34.65 s to 25.90 s** in these two observations per path. Use `--sdk` for the short turnaround. Two repetitions cannot establish a change in request latency. The 16 new Lambda billing records totaled 577.4 GB-s, or about **$0.0024 per four-worker burst** for the Lambda portion alone. The server and off-server price fixture ran on the EC2 pair. Their cost is separate.

Across the nine successful Lambda trials, 200,000 replies validated and 869 exceeded 5 ms. The deployed native Lambda executable is an x86-64 musl build, with SHA-256 `53fd67a02a018dd43f335e9266c86ac817c9583b0bdc191fffe2fcde3b1b12b4`. The EC2 benchmark uses a different Linux build.

## AWS use and cleanup

**Estimated $6.93 for the entire pilot, including setup and the stopped panel.** Adding 30% to outbound data and $0.50 for incidental operations gives $7.73 including this margin. This planning estimate uses list rates, before any free tier, credits or taxes. The AWS invoice may differ.

| Guest pair | Launch to cleanup | Two guests, compute | Compressed files, GB |
| --- | ---: | ---: | ---: |
| 1 | 48m 03s | $1.32 | 1.769 |
| 2 | 45m 07s | $1.23 | 1.742 |
| 3 | 40m 23s | $1.11 | 2.621 |
| 4 | 37m 06s | $1.02 | 3.348 |
| 5 | 40m 44s | $1.11 | 1.582 |

Using the Ohio rate for two Linux c7a.4xlarge instances at $0.82112 per guest-hour, [EC2 compute](https://aws.amazon.com/ec2/pricing/on-demand/) accounts for $5.79. The full pair interval includes launch and cleanup. [100 GB gp3](https://aws.amazon.com/ebs/pricing/) and [one IPv4 address](https://aws.amazon.com/vpc/pricing/) per guest add about $0.11. For [Lambda](https://aws.amazon.com/lambda/pricing/), the 45 billed invocations in the worker logs total 1674.1 GB-s, about $0.03 including the failed attempt.

For outbound transfers the estimate prices 11.140 GB of compressed archives and extra transport trials at $0.09 per GB, about $1.00. The test traffic used private addresses within one availability zone. The allowance estimates small items such as S3 requests, control traffic and logs.

All ten EC2 guests terminated. The controller checked disk removal, temporary group removal, unchanged shared ingress and closure of each temporary checkpoint bucket. After the trials the controller verified empty worker targets and no service access. The raw records are excluded from this export.

## What was held fixed

The Unslow team proposed the [basket application](https://github.com/pwrdrvr/unslow/blob/09947706ae83c5ac2abce1e4ee9b9361e810a680/experiments/http/src/application.rs). The test changes private addressing and verifies observed peers. The application parses a 290-byte order, makes a downstream price call, and computes the invoice. `/fork` runs eight tasks. `/quote` performs the work inline. Every successful reply must have HTTP status 200, the expected sequence and length, and exactly the 68 expected bytes. Both schedulers run the same executable with runtime selection by argument.

Each pair consists of two independently reserved c7a.4xlarge guests in a common subnet in the Ohio region. One guest runs the service on all 16 vCPUs. By default the other guest confines the driver to CPUs 0–11 and the stock four-worker price service to 12–15. On pair 4 the driver uses CPUs 0–7 and the price process uses either 12–15 or 8–15. That pair checks each process’s thread affinity before measurement. Their CPU sets are disjoint, though the price service and generator still share a kernel and NIC. The runner checks placement against the AWS ledger and both guests, rejects identical instance IDs, boot IDs and addresses, and reconciles source sockets. Guest identity cannot establish physical chassis placement.

Unless varied, the client has eight I/O workers, an independent producer and 128 persistent HTTP/1.1 lanes. The same intended schedule, lane assignment and route are replayed within each contrast. A block runs each treatment in a balanced shuffled order. Most settings run sequentially. The window-duration comparison also balances the setting order. Reported effects use the **median of within-block percentage changes**. Timing and CPU levels in tables are medians of individual windows. Percentiles are nearest-rank within a trial on one monotonic generator clock, from intended arrival through byte validation. The experimental unit is a block. Millions of requests do not constitute millions of independent replications.

Each window opens and warms its own sockets. Warmup is excluded and uses per-lane pacing that can differ from measured demand. The measurement preserves separate producer release, first application write attempt and completion times. CPU is process user plus system time per correct reply, through drain, with small control barriers. Aggregate guest ticks are diagnostic. Goodput counts correct completions strictly inside the window. A reply later than 5 ms remains correct and is counted separately. Latency summaries exclude drops.

The first five-second screen sampled 10k, 50k and 125k. It led to the 125k comparison. Before the long run, the decision rule was at least 5% less server CPU, p99 no more than 5% worse and p99.9 no more than 10% worse. A clean fixed-rate pair needs zero drops and errors in both arms and at least 99% in-window delivery. Inspect headroom and repeatability in addition to the clean count. Both all-block and clean-only statistics are retained. A very short smoke or screen cannot settle the result.

* The long study used 10 s warm and 30 s measured windows. Short replication, pulse, lane and rate experiments used 3 s warm and 10 s measured. See the [panel definitions](../README.md#panel-catalog) for controls and the separate closed-loop procedure.
* Unslow `09947706ae83c5ac2abce1e4ee9b9361e810a680`, locked Tokio 1.55.0, Linux Rust 1.100.1. The controller saved and checked the source archive, adapter patch, two Linux programs and build records. New guest pairs reuse those exact programs. The offline CSV extension is separate from the measured execution.
* Linux EC2 generator SHA-256 `e2d3e55858f44c42791df069ea33a9c87f5c2c2418d1de35e755972c37fefbb6`.
* Service SHA-256 `a204cebe3515facc612ab3d13d15dd39a18b53841de3e0fdca2e21c20e58e166`.

The [earlier Intel service archive](https://github.com/pwrdrvr/unslow/blob/3a7e332/experiments/http/wide/results/intel-service/README.md) used loopback and different accounting. CPU model, topology, client, server and price CPU boundaries, window length and instrumentation changed. That archive cannot establish how much of a difference comes from externalizing the driver.
