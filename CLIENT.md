# Native client and stdio MCP

Install from a trusted checkout with Rust 1.100.1 and Cargo.

```sh
cargo +1.100.1 install --locked --path .
crush-test doctor
crush-test panels
crush-test plan quick
```

The client is a single Rust executable. It includes the profiles, planner,
trace decoder, skill and guide. It runs outside the checkout without Python.
If another installation is on PATH, check `crush-test --version`. The native
command reports 0.2.0. On Windows, use the executable in `%USERPROFILE%\.cargo\bin`.
On Unix the usual path is `~/.cargo/bin/crush-test`.

## Offline work

- `crush-test profile steady` prints a complete profile. Other choices are
  `burst` and `capacity`. Save as UTF-8 JSON and run `crush-test check PLAN`.
- `crush-test plan quick --s3` estimates the fixed reference workload.
  Specify multiple panel names in run order. `--cached` estimates reuse of
  a frozen build. `--compare-lambda` includes four worker trials. These
  options affect the estimate only. The reserve is a planning allowance,
  separate from live prices or permission to spend.
- `crush-test replay PLAN TRACE` reads an existing compressed trace.
  Use `diagnose` for tails and `csv PLAN TRACE [FILTER]` for arrivals.
  Filters are `all`, `drops`, `deadlines`, `exceptions` and `tail`.
  Use the exact profile from the recorded job. Keep raw traces private.
- `crush-test skill` prints the embedded workflow. `crush-test docs reference`
  prints the study controller's measurement reference.

## Studies and recovery

The same binary runs `suite`, `fleet`, `experiment`, `pool`, `elastic` and
the reporting commands. Use `crush-test docs operator` for the full setup
and recovery guide. Check a pinned source checkout offline with
`crush-test experiment stage SCRATCH --source UNSLOW` in an empty scratch
directory. Use a new private directory for each reservation.
`crush-test verify bench/results` checks the published pilot locally.
For scheduler comparisons reserve separate guests and keep the mock service
off the server. Cloud operations require external tools and a private launcher
for EC2. The CLI never starts a local load generator.

## Add the MCP server

Give your MCP host an absolute executable path if it has a different PATH.
This example works offline. The host starts and stops the process. Only MCP
messages use stdout.

```json
{
  "mcpServers": {
    "crush-test": {
      "command": "crush-test",
      "args": ["mcp"]
    }
  }
}
```

Call `crush_test_skill` or read `skill://crush-test/SKILL.md`. The same skill
appears in `skills/list`, `skills/get` and the `crush-test` prompt. Tools
include `crush_test_doctor`, `crush_test_plan`, `crush_test_profile` and
`crush_test_check`. Pass a profile object as the `plan` argument to check it.
For the full guides, pass `references/operator.md` or
`references/measurement.md` as the `path` to `crush_test_skill`.
The server accepts only embedded document names.

## Read-only AWS checks

Install AWS CLI v2 separately and authenticate a named profile. The native
client uses its subprocess for AWS access. No background login starts.
The optional TOML file uses the study configuration fields. For a name such
as `study` the file is `~/.config/crush-test/study.toml`. Keep it private.
On Unix use mode 0600. On Windows restrict access to your user via ACLs.

```sh
crush-test --aws-profile lab identity
crush-test --config study pool status
crush-test --config study --aws-profile lab mcp --allow-aws
```

`--aws-profile` takes precedence over inherited `AWS_PROFILE`, then the
profile in the config. The account and region come from the config.
With a profile alone, identity checks authentication and reports
`account_checked: false`. With a config, an STS account mismatch stops
the operation before any pool reads.

For MCP, add `--allow-aws` to the startup arguments to enable
`crush_test_identity`. Include `--config study` to also enable
`crush_test_pool_status`. You can pass the profile at startup or set
`AWS_PROFILE` in the host's environment. For separate accounts start separate
processes. The server accepts no per-call profile or credential overrides.
Status checks the configured subnet, stacks, worker settings, security groups
and layer digest. It never invokes Lambda or opens access. `--allow-aws`
alone cannot enable load generation or deployment.

## Attach to your own server

The application owner deploys and runs the service, reserves the guests,
controls inbound access, and releases them after the trace is safe. Crush Test
uses two existing SSH aliases and makes no AWS calls in this mode. Put the
controller and output directory outside both guests. Restrict the listener
to the generator's private address and port for the duration of the trial.
Put any mock upstream on a separate host or dedicated generator cores.

1. Build the two tools from the same trusted release, separately for each
   Linux guest's architecture. For example, on an appropriate build host
   run the following commands, then install only the relevant binary in
   the corresponding SSH session's PATH.

   ```sh
   cargo +1.100.1 build --manifest-path bench/Cargo.toml --locked --release --bin crush-driver
   cargo +1.100.1 build --manifest-path bench/Cargo.toml --locked --release --bin crush-observer
   ```

2. Configure trusted OpenSSH aliases with pinned host keys, batch access and
   no interactive shell output. The fixed commands are `crush-driver attach`
   on the generator and `crush-observer` on the server. Both read Linux
   procfs, sysfs, `ip -j -4 addr`, cloud-init instance ID (falling back to
   machine ID), boot ID and CPU affinity. Use the host network namespace.
   For an IPv6 wildcard listener, install iproute2 with `ss` support for
   per-socket `v6only` reporting. If dual-stack operation cannot be verified,
   bind the application to its private IPv4 address. Install ethtool for
   optional allowance counters. Keep the guests' wall
   clocks synchronized for grant expiration. Arrival times use a monotonic
   clock on the generator alone.
3. Create private JSON descriptors. Replace **all** example values with your
   inventory and active receipts. Times are Unix milliseconds. `whole_guest`
   is your assertion that each receipt reserves the entire named guest. The
   controller checks receipt consistency, deadlines and observed host IDs.
   It cannot contact your allocator to verify receipt authenticity or revocation.
   Keep the reservation active throughout the run.

   `driver.json`

   ```json
   {
     "ssh": "load-a", "instance": "driver-id", "ip": "10.1.1.10",
     "zone": "example-a", "whole_guest": true,
     "grant": {
       "resourceId": "guests", "allocationId": "first", "outcome": "granted",
       "units": 1, "grantedAt": 1000, "expiresAt": 3601000
     }
   }
   ```

   `target.json`

   ```json
   {
     "host": {
       "ssh": "service-b", "instance": "server-id", "ip": "10.1.1.11",
       "zone": "example-a", "whole_guest": true,
       "grant": {
         "resourceId": "guests", "allocationId": "second", "outcome": "granted",
         "units": 1, "grantedAt": 1000, "expiresAt": 3601000
       }
     },
     "port": 8080
   }
   ```

   Alternatively put the same two-unit grant in both descriptors. The
   earlier of `deadlineAt` and `expiresAt` applies. Copy just the grant
   fields shown above and `deadlineAt` if present. Unknown fields, including
   misspelled deadlines, fail validation. Budget warmup, duration
   and more than two minutes for setup and checkpointing. Set the optional
   `agent_sha256` alongside `ssh` to pin the executable. Require the same
   `zone` for both guests when cloud-init supplies availability zone data.
   Omit both zone fields if unavailable.
4. Run `crush-test profile steady > plan.json`. Replace the routes with
   your service's exact paths and request and response bytes. The initial
   wire contract is persistent plain HTTP/1.1 POST, JSON, Host benchmark,
   HTTP 200, Content-Length and echoed decimal X-Sequence. Use a dedicated
   private listener on a port of 1024 or higher. No NAT, other clients or
   load balancer may obscure the two endpoints.

   ```sh
   mkdir -p .crush-test
   crush-test run --plan plan.json --generator driver.json --target target.json --dry-run
   # The next command sends traffic. Only run against an authorized target.
   crush-test run --plan plan.json --generator driver.json --target target.json --out .crush-test/run-01
   crush-test audit-run .crush-test/run-01
   crush-test diagnose .crush-test/run-01/plan.json .crush-test/run-01/events.gz
   ```

The controller verifies both guests before sending the plan. After warmup
it matches all source ports and TCP socket identities on the server. It holds
the lanes open through the final observation, streams a compressed trace to
the controller, then replays it before writing `result.json`. An interrupted
run may contain diagnostic files. Only a successful `audit-run` confirms a
complete record. Keep the entire directory private. Its digests detect drift,
and assume the controller and endpoint agents are trusted. Each run uses a
fresh directory. Cross-host duration checks allow 100 parts per million of
clock-rate difference plus controller millisecond rounding. All timings
from the generator's clock and reservation deadlines remain strict.
Neither guest is terminated on failure. If disconnected
during measurement, allow for the bounded window and drain to finish before
releasing either guest.

The read-only stdio tool `crush_test_preflight` takes the same three JSON
values under `plan`, `generator`, and `target`. For private inventory that
must stay out of chat use the local CLI with `--dry-run` instead. Neither
offline path establishes placement. That happens during the SSH handshake.

### Let an MCP client run one prepared trial

For an authorized experiment, prepare a private directory with
`generator.json`, `target.json` and `plan.json` as above. Keep this directory,
the SSH configuration and PATH under the operator's control. Start
`crush-test mcp --allow-run DIRECTORY` on the controller. This separate
capability sends real HTTP traffic to the single preconfigured target.
Warmup and measured requests can change application state. MCP suppresses
SSH diagnostics to keep host details out of its logs. The CLI displays them.
Enable it only for clients trusted to start that trial. Startup snapshots
all three inputs. There are no per-call host, path or command overrides.

1. Call `crush_test_ready` to preflight the bound inputs and obtain
   `profile.sha256`. The result omits host addresses and grant IDs.
2. To send traffic, call `crush_test_run` with this digest as `plan_hash`.
   Allow for startup, warmup, the measured window and trace transfer in the
   MCP timeout. Each attempt claims `DIRECTORY/run` exclusively. A failed
   attempt may leave partial evidence. Preserve it and use a fresh directory
   for retries.
3. Call `crush_test_audit_run` for the replayed totals. Use
   `crush-test audit-run DIRECTORY/run` locally for the full result.
