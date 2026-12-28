# Repeated controls and time per comparison

Use the median change within matched blocks for the CPU effect. A/A columns give the median **absolute** percentage change between two runs of the same executable and schedule in that block, for server CPU, arrival p99 and p99.9 respectively. Do not pool requests across blocks.

A healthy window has zero drops and errors, at least 99% of offered work completed in the window, clear ENA counters, under 80% of assigned CPUs for the driver and price processes and under 50% of baseline bandwidth. These checks qualify a fixed-rate screen. Capacity requires additional tests.

| Pair / experiment | Offered/s | Warm + measured s | Valid windows | Wall s | Unslow CPU | Lower CPU | p99 / p99.9 | Tokio A/A % | Unslow A/A % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 / control | 10,000 | 3 + 10 | 16/16 | 221.9 | +8.36% | 0/4 | +6.74% / +4.61% | 0.78 / 0.44 / 1.21 | — |
| 2 / confirm | 125,000 | 3 + 10 | 32/32 | 478.2 | -21.81% | 8/8 | -79.68% / -77.26% | 0.38 / 5.82 / 7.65 | 0.44 / 7.26 / 22.53 |
| 5 / duration | 125,000 | 3 + 10 | 16/16 | 244.1 | -21.85% | 4/4 | -66.62% / -39.33% | 0.39 / 9.79 / 9.75 | 1.14 / 23.66 / 47.79 |
| 5 / duration | 125,000 | 10 + 30 | 16/16 | 707.9 | -21.48% | 4/4 | -65.53% / -46.01% | 0.28 / 3.49 / 4.38 | 0.59 / 9.23 / 25.63 |
| 5 / duration | 50,000 | 3 + 10 | 16/16 | 227.9 | +6.46% | 0/4 | +1.27% / +1.92% | 0.41 / 1.13 / 2.51 | 0.44 / 1.25 / 2.14 |
| 5 / duration | 50,000 | 10 + 30 | 16/16 | 670.5 | +7.56% | 0/4 | +1.57% / -1.21% | 0.51 / 0.80 / 0.84 | 1.38 / 0.48 / 1.74 |

Wall time sums trial setup, warmup, measurement, drain and checkpoint time across all four arms. It excludes fleet launch, shared setup, the gaps between trials and teardown. The control panel replaces the Unslow repeat with a one-worker stock arm.

For a 5% p99 or 10% p99.9 regression threshold, a same-binary difference of that size is a warning to collect more evidence. A smaller median difference alone does not prove adequate precision.

## Pair 5 · Can the shorter protocol screen CPU changes?

The chosen screen requires healthy windows, the same direction and an absolute difference of at most two percentage points between the short and long median CPU effects at each rate. Warmup and measurement duration change together. Four blocks per rate and duration cannot prove equivalence.

**50,000/s · Passed.** Short +6.46%, long +7.56%. The gap was 1.09 percentage points.

**125,000/s · Passed.** Short -21.85%, long -21.48%. The gap was 0.37 percentage points.

The same 32 trials took 471.9 s in the short protocol and 1378.5 s in the long protocol. The longer protocol used 2.92× the trial time.
