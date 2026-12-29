---
name: crush-test
description: Plan off-host HTTP comparisons, check load profiles and interpret arrival traces.
---

# Crush Test

Use this skill for HTTP load planning and measurement review. The native MCP
does offline calculations and optional read-only AWS checks. It cannot
allocate resources. Only `mcp --allow-run DIRECTORY` enables a single
operator-bound trial. When present, use `crush_test_ready`, confirm the
requested experiment and authorization, then pass `profile.sha256` as
`plan_hash` to `crush_test_run`. This sends real traffic. Afterward call
`crush_test_audit_run` to replay totals. Never retry a failed trial blindly.

1. Call `crush_test_doctor` to check the client version and profile selection.
   Do not ask for secrets. The operator binds one profile when starting MCP.
2. Call `crush_test_profile` with `name` set to `http` for plain GET or
   `mixed` for templates, binary bodies and several routes. The original
   `steady`, `burst` and `capacity` examples require a sequence echo.
   Pass that object as `plan` to `crush_test_check`. Record the returned hash.
   A capacity run has no fixed scheduled count. It measures throughput at a
   given concurrency. Use fixed rates to compare tail latency at matched load.
3. For a comparison call `crush_test_series_plan` with a `spec` object from
   `crush-test series example` adapted to the requested arms and settings.
   Use identical clients and a separate reservation for each guest. The
   application owner prepares the deployment for each numbered slot.
   Keep the same service CPU masks across all arms. Budget more than the
   remaining `minimum_reservation_ms` shown by `series next` on both guests
   to allow for deployment and checkpoint time.
   See the client guide for `series next`, `series run` and `series report`.
   Report exclusions and distinguish matched latency from best observed
   stable goodput. The MCP series planner is offline.
4. Call `crush_test_plan` with `{"panels":["quick"]}` for a reference study.
   This estimates the pinned Unslow experiment independently of custom
   profiles. Report the estimated trials, time and storage. Treat the dollar
   reserve as a planning allowance. It does not authorize spending.
5. If the operator requested live verification and enabled cloud tools, use
   `crush_test_identity` and `crush_test_pool_status`. Confirm the account
   was checked, the pool is ready and the memory matches. A pool can be idle
   while its network interfaces are inactive. Never treat it as a reserved
   generator.

## Measurement contract

Reserve a dedicated driver and a different server in the same zone. Keep
the mock upstream off the server. Reject loopback or shared guest identity.
Use the same driver, persistent lanes, input bytes, route mix and intended
schedule across shuffled paired arms. Record binary hashes and raw traces
outside the guests. Check bandwidth, socket reuse and generator CPU separately
from server CPU and context switches per validated reply.

For an existing service, use the attachment workflow in the client guide.
The owner deploys the application. Ask for a version 1 `measurement` on
the target with its revision, PIDs and executable hashes when comparing
server costs. Without it, only whole-guest counters are available. Confirm
the observed processes stayed stable. Use `headroom.generator_cpu_ok`,
dispatch lag and `headroom.network_ok` separately. Null means unknown.
Check generator headroom over the nominal load window. Full-drain CPU
usage can look low while the generator is waiting for late responses.
The network check needs sustained budgets, NIC counters and a matching
`link.json` from a separately authorized CLI calibration. Never initiate
calibration as part of an ordinary HTTP trial.

For a local trace use `crush-test diagnose PLAN TRACE` or
`crush-test csv PLAN TRACE exceptions` in the operator's terminal. Report
offered, admitted, correct, dropped, error and deadline counts together.
Split due-to-release from release-to-send delay. High client lag can distort
due-to-reply latency. Exclude windows with insufficient headroom and say why.
Keep private state and identifiers out of reports.

## Operate from the CLI

For an independently deployed service, prefer `crush-test run`. Use
`crush_test_preflight` with plan, generator and target objects for an
offline check when the operator permits sharing those values. Otherwise
use `run --plan PLAN --generator DRIVER --target TARGET --dry-run` locally.
After authorization replace `--dry-run` with `--out FRESH_DIRECTORY`.
Use `audit-run DIRECTORY` to replay the checkpoint. See the client guide
for installation and reservation fields. The application owner manages
deployment, network access and cleanup. Guest CPU is a host-wide measure.
Do not present it as process CPU.

Use `crush-test docs operator` for launch prerequisites, commands and cleanup.
The installed Rust CLI owns the whole workflow. Verify source staging offline
with `experiment stage`. Only run `suite` on an explicitly authorized budget
with a fresh reservation and state directory. Keep the reservation until
termination, disk deletion, access removal and checkpoint closure are verified.
Use `inspect` for partial results and `report OUT STATE --audit --closed` to
replay a complete study into a fresh export. Check it with `verify OUT`.
Use `docs reference` for the exact panel and recovery contracts.

Read `skill://crush-test/references/client.md` for commands and scope.
The same resource directory contains `operator.md` and `measurement.md`.
