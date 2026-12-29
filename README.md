# Crush Test

Crush Test compares HTTP servers under the same intended load, with the load
generator on a different machine from the server.

A server and its load generator compete for CPU when they share a machine. A
client that waits for each reply before sending the next can also hide the delay
it was meant to measure. Crush Test runs a native Rust driver on its own guest,
can fix every arrival time in advance, and records what happened to each request.

For each request the driver records when it was due, when it was released, when
the driver started the write, and when the reply was validated byte for byte. The Rust
controller runs the variants in balanced, paired blocks, then replays the raw
traces to build the report.

## Test your own server

Deploy the application yourself. Use `crush-test run` to attach to a reserved
generator and an independently reserved target over SSH. An x86-64 generator
can measure a service on Arm64, or vice versa. The two machines exchange HTTP.
Each runs a native executable built for its own architecture.

Follow the [attachment guide](CLIENT.md#attach-to-your-own-server) to install
the driver and read-only observer and supply the private host descriptors.
Check the plan and reservations offline before starting a run.

```sh
mkdir -p .crush-test
crush-test profile http > plan.json
# Edit plan.json to match your service, including the exact response bytes.
crush-test run --plan plan.json --generator driver.json --target target.json --dry-run
crush-test run --plan plan.json --generator driver.json --target target.json --out .crush-test/run-01
crush-test audit-run .crush-test/run-01
```

This path never checks out, patches, builds or starts the application.
You control its revision, runtime, CPU placement, network access and teardown.
For server CPU and context switches per correct response, provide the existing
service's [process IDs and executable hashes](CLIENT.md#measure-the-service-processes).
Use a separate [bandwidth calibration](CLIENT.md#check-generator-and-network-headroom)
to check whether the link has room for more traffic.

## Compare deployments

Use a [comparison series](CLIENT.md#compare-deployments) to test identical
scheduled traffic on a reference and one or more candidates. You can also
sweep persistent connection counts to find the best sustained goodput you
observed. The controller shuffles each block, records one window at a time
and replays the traces into an offline HTML report with JSON and CSV data.

```sh
crush-test series example > design.json
crush-test series plan design.json
```

These commands only preview an example. Set the workload, revision labels
and executable hashes in your own design before measuring anything.

## Example: Tokio and Unslow

The included study compares two Rust schedulers, stock Tokio and
[Unslow](https://github.com/pwrdrvr/unslow), running the same basket-pricing
service. Each request runs eight tasks and calls a separate price service. The
server and the driver each had their own 16-vCPU c7a.4xlarge guest.

At 125,000 requests/s over 128 persistent connections:

| Median of eight 30 s windows | Tokio | Unslow | Median paired change |
| --- | ---: | ---: | ---: |
| Server CPU per correct reply | 48.67 µs | 38.35 µs | −21.4% |
| p99 latency | 2,632 µs | 437 µs | −83.2% |
| p99.9 latency | 3,484 µs | 760 µs | −78.3% |

Latency runs from the intended arrival time to the validated reply. All 60
million requests in these windows returned the correct bytes.

**The result depends on the load and the work.** At 50,000 requests/s, Unslow used
7.6% more CPU on the same route. On a route that does the work inline, it used
17.4% more at 125,000 requests/s. The CPU advantage appeared between 87,500 and
100,000 requests/s:

![Paired changes in server CPU and p99 latency by offered rate](bench/results/crossover.svg)

Read the [full results](bench/results/README.md) for the repeat runs, noise
checks, overload tests and a stopped transfer test. To explore the data, clone the
repository and open `bench/results/explore.html` in a browser. It works offline.

## Try it offline

The native CLI and stdio MCP server use Rust 1.100.1. Install once from a
trusted checkout. The same executable plans, controls and audits a study.
The offline commands below need no AWS credentials.

```sh
git clone https://github.com/pwrdrvr/crush-test.git
cd crush-test
cargo +1.100.1 install --locked --path .
crush-test doctor
crush-test profile mixed > mixed.json
crush-test check mixed.json
crush-test series example > design.json
crush-test series plan design.json
crush-test verify bench/results
```

`check` validates the profile and prints its digest. `series plan` shows
the scheduled windows, profile hashes and trace storage bound.
Neither sends load. To analyze an existing trace use
`crush-test diagnose PLAN TRACE`.

## Connect an agent

Start `crush-test mcp` over stdio. The server includes the operator skill
at `skill://crush-test/SKILL.md` and exposes it through `crush_test_skill`.
It runs offline by default. [Client setup](CLIENT.md) covers the embedded
tools, optional read-only AWS checks, and the separate opt-in flag for
[one prepared HTTP trial](CLIENT.md#let-an-mcp-client-run-one-prepared-trial).

## Reproduce the reference study in the cloud

**These runs create AWS resources and cost money.** Cloud commands take
`--config NAME`, which points to a private file outside this repository. The
[operator guide](bench/GUIDE.md) covers setup, cost guards and cleanup.

| Mode | Use it to | What you supply |
| --- | --- | --- |
| Dedicated EC2 pair | Compare server CPU, latency and throughput | An AWS network, plus your own [launcher and reservation system](bench/GUIDE.md#ec2-launcher-contract) |
| Private Lambda pool (optional) | Send short bursts from up to four source groups | A one-time [pool deployment](bench/GUIDE.md#optional-lambda-pool), plus a running EC2 pair as the target |

Use the EC2 pair for comparisons. Lambda workers have no reserved CPU, so their
timings describe the traffic source as well as the server.

The published pilot covered 450 comparison windows on five guest pairs. It cost
an estimated $6.93 at list prices.

## How the reference study works

```mermaid
flowchart LR
    C["Rust controller<br>your machine"]
    subgraph D["Driver guest"]
        R["Rust driver"]
        P["Mock price service"]
    end
    subgraph S["Server guest"]
        W["Service under test"]
    end
    C -- "control over SSM" --> D
    C -- "control over SSM" --> S
    R -- "scheduled HTTP requests" --> W
    W -- "price lookup" --> P
    R -- "checksummed traces" --> C
```

- **Rust driver** ([`bench/src`](bench/src)). Holds persistent connections, sends
  requests on schedule, validates replies and writes a compact trace. It also
  replays and diagnoses saved traces.
- **Rust controller** ([`src`](src)). Plans studies, checks reservations, manages
  the guests, collects traces, builds reports and serves the MCP tools and skill.
- **Rust guest and Lambda worker** ([`bench/src/bin`](bench/src/bin)). The guest
  collects placement and process evidence. The optional Lambda bootstrap runs
  the driver against a short-lived private target.
- **Service adapter** ([`src/bundle.rs`](src/bundle.rs)). Prepares the example
  service at a pinned revision for off-host testing.

The driver has three load modes. **Queued** makes late requests wait for their
connection. **Bounded** drops a request if its connection is busy. **Capacity**
sends the next request as soon as a connection is free.

## Limitations

- The driver sends plain HTTP/1.1 `POST` requests to private addresses. It has no
  TLS, HTTP/2 or public-endpoint support.
- Attached HTTP runs report client timings and host counters. Application
  CPU comparisons need separate process counters.
- The EC2 launcher and reservation system are not included.
- A plan is limited to 512 connections, 120 seconds and 250,000 scheduled
  requests/s. These are safety limits, not promised throughput.
- Separate guests do not prove separate physical hosts.
- Small p99.9 differences may be noise. At 125,000 requests/s, the median
  difference between back-to-back runs of the same Unslow binary was 23% to 48%,
  depending on the protocol.

## Documentation

- [Operator guide](bench/GUIDE.md): installation, AWS setup and running a study
- [Measurement reference](bench/README.md): panels, metrics, trace format and recovery
- [Results](bench/results/README.md): the full example study and its data

## License

MIT. See [LICENSE](LICENSE).
