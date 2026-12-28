# Sustained goodput checks

Rates are medians of validated replies per measured second, excluding drain. Each row keeps all trials at one setting. Latencies are trial medians in µs. Misses are counts of correct replies later than 5 ms across those trials.

Each passing window had no errors or drops, delivered at least 99% of scheduled demand if applicable, and stayed at or below 3% variation in one-second goodput (population standard deviation divided by mean). The driver and price service each needed under 80% of their assigned CPUs. The busiest NIC direction had to stay below half of baseline, all ENA allowance counters had to stay clear, and the slowest measured calibration had to exceed twice the busiest observed direction. A missing probe makes that margin unknown.

The table shows the maximum CV, CPU and NIC percentages and minimum bandwidth multiple across each row. D and P denote driver and price worker counts. For closed loop, read latency from lane availability. Fixed rates measure from intended arrival. Check for further gains with more lanes and generator workers before concluding that a server plateau exists.

## Pair 2 · Connection sweep

| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 16 | Closed | 8 / 4 | Tokio | 79,162 | 304 / 492 | 0 | 1.74 | 8.3 / 25.4 | 5.9 | — | 0/2 | no probe |
| 16 | Closed | 8 / 4 | Unslow | 80,926 | 295 / 478 | 0 | 2.25 | 8.6 / 26.7 | 5.9 | — | 0/2 | no probe |
| 32 | Closed | 8 / 4 | Tokio | 106,740 | 787 / 941 | 0 | 2.23 | 11.0 / 33.4 | 7.8 | — | 0/2 | no probe |
| 32 | Closed | 8 / 4 | Unslow | 135,102 | 359 / 546 | 0 | 1.64 | 14.1 / 41.7 | 9.9 | — | 0/2 | no probe |
| 64 | Closed | 8 / 4 | Tokio | 163,174 | 955 / 1,568 | 0 | 2.06 | 16.1 / 47.5 | 11.9 | — | 0/2 | no probe |
| 64 | Closed | 8 / 4 | Unslow | 207,449 | 562 / 658 | 0 | 4.01 | 20.4 / 58.6 | 15.4 | — | 0/2 | no probe, variation |
| 128 | Closed | 8 / 4 | Tokio | 261,487 | 1,072 / 1,959 | 0 | 4.00 | 25.3 / 69.9 | 19.3 | — | 0/2 | no probe, variation |
| 128 | Closed | 8 / 4 | Unslow | 269,760 | 1,022 / 1,203 | 0 | 8.32 | 26.3 / 71.5 | 20.0 | — | 0/2 | no probe, variation |
| 256 | Closed | 8 / 4 | Tokio | 294,051 | 2,079 / 3,245 | 266 | 5.70 | 28.5 / 76.9 | 21.6 | — | 0/2 | no probe, variation |
| 256 | Closed | 8 / 4 | Unslow | 344,236 | 1,589 / 2,227 | 1 | 11.95 | 32.7 / 84.1 | 25.2 | — | 0/2 | no probe, price, variation |

## Pair 3 · Generator workers

| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 256 | Closed | 4 / 4 | Tokio | 307,436 | 1,524 / 2,187 | 85 | 1.09 | 26.2 / 82.3 | 22.9 | — | 0/4 | no probe, price |
| 256 | Closed | 4 / 4 | Unslow | 338,311 | 1,302 / 1,758 | 0 | 12.54 | 27.8 / 86.5 | 26.0 | — | 0/4 | no probe, price, variation |
| 256 | Closed | 8 / 4 | Tokio | 297,035 | 2,016 / 3,130 | 255 | 5.91 | 28.7 / 78.9 | 21.8 | — | 0/4 | no probe, variation |
| 256 | Closed | 8 / 4 | Unslow | 332,568 | 1,603 / 2,253 | 0 | 12.24 | 33.6 / 86.6 | 25.8 | — | 0/4 | no probe, price, variation |
| 256 | Closed | 11 / 4 | Tokio | 272,301 | 2,378 / 3,751 | 1,105 | 1.95 | 27.9 / 73.3 | 20.1 | — | 0/4 | no probe |
| 256 | Closed | 11 / 4 | Unslow | 306,408 | 2,071 / 2,498 | 7 | 11.69 | 32.9 / 78.5 | 22.9 | — | 0/4 | no probe, variation |

## Pair 4 · Price service workers

| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 256 | Closed | 8 / 4 | Tokio | 309,816 | 1,412 / 1,784 | 8 | 0.74 | 44.1 / 82.2 | 22.7 | 3.52× | 0/4 | price |
| 256 | Closed | 8 / 4 | Unslow | 339,187 | 1,268 / 1,727 | 0 | 9.70 | 49.2 / 89.1 | 26.1 | 3.06× | 0/4 | price, variation |
| 256 | Closed | 8 / 8 | Tokio | 306,889 | 1,478 / 2,289 | 175 | 1.16 | 43.8 / 48.5 | 22.5 | 3.55× | 4/4 | — |
| 256 | Closed | 8 / 8 | Unslow | 328,871 | 1,348 / 1,967 | 10 | 10.31 | 48.8 / 54.2 | 25.5 | 3.12× | 0/4 | variation |

## Pair 4 · Extended connection sweep

| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 384 | Closed | 8 / 8 | Tokio | 318,423 | 2,393 / 3,335 | 2,219 | 0.91 | 45.5 / 49.7 | 23.6 | 3.39× | 4/4 | — |
| 384 | Closed | 8 / 8 | Unslow | 343,526 | 1,960 / 3,429 | 1,100 | 6.57 | 48.0 / 53.1 | 25.2 | 3.16× | 0/4 | variation |
| 512 | Closed | 6 / 8 | Tokio | 324,795 | 3,326 / 4,298 | 5,640 | 0.71 | 42.5 / 50.6 | 23.8 | 3.36× | 4/4 | — |
| 512 | Closed | 6 / 8 | Unslow | 353,952 | 2,609 / 4,316 | 7,755 | 4.09 | 44.9 / 55.2 | 26.4 | 3.02× | 2/4 | variation |
| 512 | Closed | 8 / 8 | Tokio | 325,925 | 3,309 / 4,407 | 7,272 | 0.96 | 46.1 / 50.7 | 23.8 | 3.35× | 4/4 | — |
| 512 | Closed | 8 / 8 | Unslow | 355,906 | 2,625 / 4,380 | 6,968 | 5.42 | 49.0 / 55.4 | 26.3 | 3.04× | 0/4 | variation |

## Pair 4 · Matched fixed rates

| Lanes | Offered/s | D / P | Runtime | Correct/s | p99 / p99.9 | Misses | CV % | D / P CPU % | NIC % | Link | Pass | Checks to review |
| ---: | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 512 | 160,000 | 6 / 8 | Tokio | 159,996 | 3,030 / 4,085 | 1,044 | 0.11 | 40.2 / 26.4 | 11.7 | 6.81× | 4/4 | — |
| 512 | 160,000 | 6 / 8 | Unslow | 159,997 | 428 / 488 | 0 | 0.01 | 40.3 / 25.7 | 11.7 | 6.81× | 4/4 | — |
| 512 | 200,000 | 6 / 8 | Tokio | 199,995 | 3,027 / 4,328 | 3,105 | 0.08 | 44.6 / 32.7 | 14.6 | 5.45× | 4/4 | — |
| 512 | 200,000 | 6 / 8 | Unslow | 199,996 | 610 / 995 | 61 | 0.01 | 44.8 / 32.1 | 14.6 | 5.45× | 4/4 | — |
| 512 | 225,000 | 6 / 8 | Tokio | 224,995 | 2,848 / 4,380 | 6,189 | 0.04 | 48.0 / 36.6 | 16.5 | 4.84× | 4/4 | — |
| 512 | 225,000 | 6 / 8 | Unslow | 224,996 | 576 / 1,240 | 1 | 0.08 | 48.3 / 35.7 | 16.5 | 4.84× | 4/4 | — |
| 512 | 250,000 | 6 / 8 | Tokio | 249,994 | 2,804 / 4,601 | 10,583 | 0.10 | 51.4 / 39.9 | 18.3 | 4.36× | 3/4 | delivery |
| 512 | 250,000 | 6 / 8 | Unslow | 249,994 | 827 / 3,589 | 11,112 | 0.03 | 51.4 / 39.5 | 18.3 | 4.36× | 4/4 | — |
