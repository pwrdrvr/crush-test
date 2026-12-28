# Install and operate Crush Test

Install the CLI once on a controller. You can use the same installation from any
checkout. Only the optional Lambda pool stays in AWS between experiments.
A scheduler comparison always reserves a separate driver and server. Keep the
mock upstream off the server too. A Lambda invocation cannot substitute for a
reserved, instrumented generator in this comparison.

## Install or upgrade

Use Rust 1.100.1 and Cargo. From a trusted checkout run

```sh
cargo +1.100.1 install --locked --path .
crush-test --version
crush-test doctor
crush-test profile steady > steady.json
crush-test check steady.json
crush-test plan quick
crush-test verify bench/results
crush-test docs reference
```

Add Cargo's bin directory to PATH if necessary. To upgrade from a script
installation check which executable your shell selects. Repeat the install
after each update. Use `--offline` with a populated Cargo cache. The installed
controller embeds the guest sources, profiles, reporting templates, operator
guide and [MCP skill](../CLIENT.md). Use Git to stage the pinned application.
Planning, reporting and trace replay need no AWS credentials.

## Private AWS configuration

Run `crush-test --config study doctor` from any directory for an offline
configuration check. Verify live placement separately.

Use an AWS CLI v2 profile authorized for the intended account. No account
configuration belongs in this repository. Private deployments run from the
operator's CLI or a separate private infrastructure repository. Public CI
only builds and tests this driver. The optional legacy CDK smoke test has
its own manual workflow for a designated public test account.

Create `~/.config/crush-test/study.toml` outside version control, owned by
you with mode 0600. Use `crush-test --config study ...` or pass an explicit
file path. Replace all placeholders using independently approved values.
The CLI verifies the account through STS. Never place credentials in TOML.

```toml
profile = "<aws-cli-profile>"
account_id = "<approved 12-digit account>"
region = "<aws-region>"
zone = "<availability-zone-in-region>"
vpc = "<vpc-id>"
subnet = "<subnet-id>"
sources = 4
memory_mb = 4096
# Optional overrides for a separately named pool
# stack = "crush-test-driver-v2"
# layer = "crush-test-http-driver"

# For EC2 only
launcher = "/absolute/path/to/your-launcher"
fleet = "<fleet-alias>"
slot_pool = "<reservation-resource-id>"
pair_reserve_usd = 2.50
```

Keep one configuration per account, network and independent worker pool.
Stack names ending in `-2`, `-3` and `-4` are reserved for worker slots.
The CLI sets both AWS region environment variables for the fleet launcher
and derives the layer ARN partition from the verified caller identity.
Choose a subnet in the same AZ as the test guests. Use one controller
at a time per pool. Keep the AWS CLI and fleet launcher on
the same profile. No public HTTP endpoint or SSH ingress is required.

## Optional Lambda pool

Use the pool for short, private, multi-source simulations. Skip this section
for dedicated EC2 comparisons. Use a trusted x86-64 Linux builder with Rust,
the musl target and a musl linker to prepare a release from `bench/`.

```sh
rustup target add x86_64-unknown-linux-musl
cargo +1.100.1 build --bins --release --locked --target x86_64-unknown-linux-musl
crush-test pool package --binary target/x86_64-unknown-linux-musl/release/crush-driver --out driver.zip
```

On other controllers, transfer the ZIP and check its SHA-256 against the
builder's output. An alternative on an already reserved pair is
`crush-test --config study elastic build "$STATE"`, which produces
`$STATE/driver.zip` on the controller. Keep the trusted release ZIP private.
The archive check verifies the file layout, ELF architecture, absence of a
dynamic loader and presence of both `bootstrap` and `bin/crush-driver`. It
cannot establish provenance. The bootstrap runs on `provided.al2023`.

```sh
crush-test --config study pool deploy driver.zip
# Only on approval to create or migrate a pool
crush-test --config study pool deploy driver.zip --bucket "$BUCKET" --apply
crush-test --config study pool status
```

The preview is read-only. First creation or migration from a legacy pool
requires an existing versioned S3 bucket in the same account and region.
Grant GetBucketLocation, GetBucketVersioning, PutObject and GetObjectVersion
with checksums, plus any applicable KMS permissions. S3 holds an inert
`crush-test/<stack>/placeholder.zip`. Lambda loads both executables from
the layer. Keep the pinned object versions (including noncurrent versions)
and layers for rollback. Later updates can reuse the pinned object with
`pool deploy driver.zip --apply`. Migrate before using native worker trials.
Finish any interrupted legacy trials with their original controller first.

The deployment uses AWS CLI, CloudFormation and a Lambda layer. It needs
permission to describe the subnet and security groups, read stacks and
Lambda configurations and layers, publish a layer, and deploy the template
in `cloud/elastic.yaml` including its execution role, log group and security
group. Review the template before granting deployment access. No guest
reservation is required. The execution role handles VPC attachment and
logging. Code in the function is denied EC2 API access.

Each source is a separate stack and private function, with a dedicated
security group. Use one to four sources and 2048 or 4096 MB. Status checks
ownership, network, idle settings, uniform layer and memory, and the
installed archive digest. Deployment refuses a busy or foreign pool. A
matching installed layer is reused. An unchanged deployment does no writes.
Increasing the source count adds workers. Reducing it leaves higher-numbered
stacks untouched. Keep the full count for normal operations.

An idle pool has no armed trial or service egress. Check `ready` separately.
AWS can [reclaim the VPC interfaces of idle functions](https://docs.aws.amazon.com/lambda/latest/dg/configuration-vpc.html).
If `inactive_sources` is positive, run `crush-test --config study pool wake`.
This explicit operation invokes each inactive function once with an empty
event, waits up to three minutes for activation, then checks the original
network, runtime, layer and memory. It never sets a target. Status and
deployment preview leave inactive functions untouched. Wake before using
the pool or applying updates. A stack in `UPDATE_ROLLBACK_COMPLETE` can
be updated after the same ownership and idle checks.

Use the same pool across runs. Redeploy only when the worker, template, or
pool settings change. A new study still needs a fresh EC2 pair. The reference
Lambda adapter only accepts its bounded private basket contract on port 17831.
Vary the worker count, rate, burst and duration without deploying another
copy. Per-trial access and target settings are removed during cleanup.
Inspect the observed peer addresses before claiming source diversity.

If interrupted, preserve the state journal and follow `crush-test docs reference`
under “Recover an interruption”. Recheck status before retrying. To retire an
unused pool, first confirm every source is idle and coordinate with other users.
Delete only its CloudFormation stacks in the approved account. Check for layer
versions unused by any function before retiring those separately.

## Dedicated EC2 study

The reference adapter builds the public Unslow basket application at
`09947706ae83c5ac2abce1e4ee9b9361e810a680` from an existing clone. It does
not benchmark the clone's current working tree. Validate the source pin and
response oracle when adding another fixture or testing a new revision.

1. Run `crush-test --config study plan quick --s3` to estimate cost, time
   and space. Omit `--s3` to transfer results over SSM. Adjust the pair
   reserve for local pricing. The estimate is a guard per launch, not a
   cumulative spending limit.
2. Use the reservation authority to acquire two whole guests exclusively
   for this experiment. Verify the live receipt before use. Save it as
   `grant.json` in a new owner-only directory outside Git. The controller
   checks `outcome` (granted), `resourceId`, a unique `allocationId`, `units`
   (2), and `expiresAt` (Unix milliseconds with at least one hour remaining).
   Keep the release capability with the caller. A file alone cannot prove
   a live grant. Never reuse a receipt. The controller rechecks the grant
   after preflight. Each trial must leave time for checkpointing and cleanup
   before the earlier of the fleet cutoff and the reservation deadline.
3. Set `STATE` to the directory above, `UNSLOW` to the source checkout and
   `REMAINING` to the uncommitted dollar budget. Use a finite plan.

```sh
umask 077
crush-test --config study suite "$STATE" quick --source "$UNSLOW" --s3 --remaining "$REMAINING"
crush-test inspect "$STATE"
crush-test report "$STATE/export" "$STATE" --audit --closed
crush-test verify "$STATE/export"
```

4. One controller holds the state directory lock through teardown. A failed
   launch can clean up only the journal that it created. Check `fleet.json` for verified termination of both guests, disk deletion
   and network cleanup, and every `storage.json` for closure. Then release
   the reservation. Keep raw checkpoints, frozen binaries and journals on
   the controller. Only publish a reviewed, redacted export.

A closed report includes any successful Lambda trials, verified against this
reservation and bound to their guest pair by the trace digests. Use a new
export directory if a previous export contains unrelated tables.

For an independent replication, replace `--source "$UNSLOW"` with
`--reuse "$PREVIOUS_STATE"` to use the same checked artifacts. Specify
`--compare-lambda` at planning and execution to also time four short Lambda
bursts once the dedicated measurements finish. This requires four installed
native sources.

### EC2 launcher contract

The public project ships the controller. Supply an executable backed by
your own fleet manager and reservation authority. It must support these
commands, exit nonzero on failure, and keep diagnostics on stderr.

| Arguments | Result |
| --- | --- |
| `zones REGION` | One available AZ per line, first field is the AZ name |
| `sg FLEET` | Existing base security group ID with empty ingress |
| `up FLEET --client-token UUID --type TYPE --az ZONE` | Idempotently launch one guest and wait for SSM |
| `id FLEET --client-token UUID` | Only that guest's instance ID |
| `down FLEET --client-token UUID` | Terminate only that guest, safe on retry |

The Unslow panels assume two Linux x86-64 On-Demand c7a.4xlarge guests,
a one-hour independent expiry guard, IMDSv2, a single delete-on-termination
disk, a common private subnet and only the specified base group at boot.
Provide Ubuntu with the `ubuntu` user, SSM, EC2 Instance Connect, OpenSSH,
curl, rustup, Rust 1.100.1, build tools, ENA counters and access to the pinned
dependencies. The controller needs the Session Manager plugin, OpenSSH,
quota and placement reads, temporary peer group management, SSM and
Instance Connect. S3 transfers additionally need regional short-lived
private bucket access. The guest receives only per-object signed PUTs.

## Other fixtures

* **Compatible HTTP/1.1 service**. Use the driver protocol in
  `crush-test docs reference` on a dedicated generator. Verify distinct
  placement and socket peers, and supply independent server counters.
  Keep every adapter's dynamic response checks and hashes with the fixture.
* **Tokio leases**. Keep the split fixture's dynamic lease client and
  32 persistent lanes. Use `crush-test lease-report --help` for the offline
  arrival audit of the original window JSON and arrivals CSV.
* **Rayon search**. Keep its route oracle and split controller. Record
  per-arrival release and write attempts in the client before computing
  phase percentiles. Aggregates cannot generate missing timestamps.

A different HTTP protocol needs a matching client adapter. Sharing the
controller and evidence conventions does not make the basket-specific
Lambda handler a general load endpoint.
