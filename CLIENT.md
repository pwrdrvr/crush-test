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
and layer digest. It never invokes Lambda or opens access. The server exposes
no resource changes, load generation or deployment actions.
