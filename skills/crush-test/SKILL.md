---
name: crush-test
description: Plan off-host HTTP comparisons, check load profiles and interpret arrival traces.
---

# Crush Test

Use this skill for HTTP load planning and measurement review. The native MCP
does offline calculations and optional read-only AWS checks. It cannot start a
benchmark or allocate resources.

1. Call `crush_test_doctor` to check the client version and profile selection.
   Do not ask for secrets. The operator binds one profile when starting MCP.
2. Call `crush_test_profile` with `name` set to `steady`, `burst` or `capacity`.
   Pass that object as `plan` to `crush_test_check`. Record the returned hash.
   A capacity run has no fixed scheduled count. It measures throughput at a
   given concurrency. Use fixed rates to compare tail latency at matched load.
3. Call `crush_test_plan` with `{"panels":["quick"]}` for a reference study.
   This estimates the pinned Unslow experiment independently of custom
   profiles. Report the estimated trials, time and storage. Treat the dollar
   reserve as a planning allowance. It does not authorize spending.
4. If the operator requested live verification and enabled cloud tools, use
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

For a local trace use `crush-test diagnose PLAN TRACE` or
`crush-test csv PLAN TRACE exceptions` in the operator's terminal. Report
offered, admitted, correct, dropped, error and deadline counts together.
Split due-to-release from release-to-send delay. High client lag can distort
due-to-reply latency. Exclude windows with insufficient headroom and say why.
Keep private state and identifiers out of reports.

## Operate from the CLI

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
