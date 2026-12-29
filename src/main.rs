use anyhow::Result;
use clap::{Parser, Subcommand};
use crush_test::{
    DOCS, SKILL, Study, arrivals, catalog, check, cloud::Client, diagnose, mcp, plan::Plan,
    profile, trace,
};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Private configuration name or TOML file. Loaded once at startup.
    #[arg(long, global = true)]
    config: Option<String>,
    /// Profile for AWS calls. Overrides AWS_PROFILE and the configuration.
    #[arg(long, global = true)]
    aws_profile: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Drive a private listener on a separate, independently managed guest.
    Run(crush_test::attach::Run),
    /// Plan paired off-host comparisons, run one slot or export replayed results.
    Series {
        #[command(subcommand)]
        action: crush_test::attach::series::Series,
    },
    /// Measure both directions of a reserved private link on a separate port.
    Calibrate(crush_test::attach::Calibrate),
    /// Replay the evidence for one attached run, without contacting either host.
    AuditRun { out: PathBuf },
    /// Verify an exported study and optionally create a portable archive.
    Verify(crush_test::verify::Verify),
    /// Replay and export a fresh multi-pair report.
    Report(crush_test::report::Report),
    /// Control optional native Lambda workers on a reserved pair.
    Elastic(crush_test::elastic::Elastic),
    /// Inspect checkpoints, validation and generator headroom.
    Inspect(crush_test::inspect::Inspect),
    /// Validate a split-service scheduler archive.
    LeaseReport(crush_test::inspect::LeaseReport),
    /// Recompute deadline counts from audited arrivals.
    Deadlines(crush_test::inspect::Deadlines),
    /// Audit Lambda worker evidence and export timings.
    WorkerReport(crush_test::workers::WorkerReport),
    /// Run a pinned set of panels under one exclusive two-guest reservation.
    Suite(crush_test::study::Suite),
    /// Stage, execute, recover or audit one panel.
    Experiment(crush_test::study::Experiment),
    /// Manage the dedicated pair under a two-unit reservation.
    Fleet(crush_test::fleet::Fleet),
    /// Show offline diagnostics without revealing private identifiers.
    Doctor,
    /// List the bundled reference panels.
    Panels,
    /// Estimate a study without provisioning machines or sending requests.
    Plan {
        #[arg(required = true)]
        panels: Vec<String>,
        #[arg(long)]
        s3: bool,
        /// Estimate with a previously cached build.
        #[arg(long)]
        cached: bool,
        /// Estimate reuse of a previous build (no filesystem access).
        #[arg(long, conflicts_with = "cached")]
        reuse: Option<PathBuf>,
        #[arg(long)]
        compare_lambda: bool,
    },
    /// Print a portable HTTP profile.
    Profile {
        #[arg(value_parser=clap::builder::PossibleValuesParser::new(crush_test::PROFILES.iter().copied()))]
        name: String,
    },
    /// Validate a plan and compute the guest's plan hash.
    Check { plan: PathBuf },
    /// Validate a compressed trace against the plan and summarize arrivals.
    Replay { plan: PathBuf, trace: PathBuf },
    /// Show latency and dispatch tails.
    Diagnose { plan: PathBuf, trace: PathBuf },
    /// Emit validated per-arrival data to stdout.
    Csv {
        plan: PathBuf,
        trace: PathBuf,
        #[arg(default_value = "all")]
        filter: String,
    },
    /// Read the embedded client guide.
    Docs {
        #[arg(value_parser=["reference","operator"])]
        section: Option<String>,
    },
    /// Print the skill embedded in the MCP server.
    Skill,
    /// Verify the selected AWS identity without printing account or profile names.
    Identity,
    /// Package, inspect, wake or deploy the optional Lambda worker pool.
    Pool {
        #[command(subcommand)]
        action: crush_test::pool::Pool,
    },
    /// Serve MCP on stdin/stdout. Cloud tools are opt-in.
    Mcp {
        #[arg(long)]
        allow_aws: bool,
        /// Bind one operator-provided directory for a single attached HTTP run.
        #[arg(long)]
        allow_run: Option<PathBuf>,
    },
}

fn read(path: PathBuf) -> Result<Plan> {
    let p: Plan = serde_json::from_slice(&fs::read(path)?)?;
    p.validate()?;
    Ok(p)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = Client::load(args.config.as_deref(), args.aws_profile)?;
    if matches!(
        args.command,
        Command::Fleet(_) | Command::Suite(_) | Command::Experiment(_)
    ) {
        crush_test::study::handle_signals();
    }
    let output = match args.command {
        Command::Run(run) => run.run().await?,
        Command::Series { action } => action.run().await?,
        Command::Calibrate(c) => c.run().await?,
        Command::AuditRun { out } => crush_test::attach::audit(&out)?,
        Command::Verify(v) => v.run()?,
        Command::Report(r) => r.run(&client)?,
        Command::Elastic(e) => e.run(&client).await?,
        Command::Inspect(i) => return i.run(),
        Command::LeaseReport(i) => return i.run(),
        Command::Deadlines(d) => return d.run(&client),
        Command::WorkerReport(w) => w.run(&client)?,
        Command::Suite(s) => s.run(&client).await?,
        Command::Experiment(e) => e.run(&client).await?,
        Command::Fleet(f) => f.run(&client).await?,
        Command::Doctor => client.doctor(),
        Command::Panels => json!(catalog().keys().collect::<Vec<_>>()),
        Command::Plan {
            panels,
            s3,
            cached,
            reuse,
            compare_lambda,
        } => Study {
            panels,
            s3,
            cached: cached || reuse.is_some(),
            compare_lambda,
        }
        .estimate(client.reserve())?,
        Command::Profile { name } => return Ok(io::stdout().write_all(profile(&name)?.as_bytes())?),
        Command::Check { plan } => check(&read(plan)?)?,
        Command::Replay { plan, trace } => {
            let p = read(plan)?;
            trace::summarize(&p, &trace::read(&trace, &p)?)?
        }
        Command::Diagnose { plan, trace } => {
            let p = read(plan)?;
            let data = trace::read(&trace, &p)?;
            json!({"plan_hash":check(&p)?["sha256"],"summary":trace::summarize(&p,&data)?,"tail":diagnose::tails(&p,&data)?})
        }
        Command::Csv {
            plan,
            trace,
            filter,
        } => {
            let p = read(plan)?;
            return Ok(arrivals::export(
                &p,
                &trace::read(&trace, &p)?,
                &filter,
                io::BufWriter::new(io::stdout().lock()),
            )?);
        }
        Command::Docs { section } => {
            return Ok(io::stdout().write_all(match section.as_deref() {
                Some("reference") => crush_test::REFERENCE.as_bytes(),
                Some("operator") => crush_test::OPERATOR.as_bytes(),
                _ => DOCS.as_bytes(),
            })?);
        }
        Command::Skill => return Ok(io::stdout().write_all(SKILL.as_bytes())?),
        Command::Identity => client.identity().await?,
        Command::Pool { action } => action.run(&client).await?,
        Command::Mcp {
            allow_aws,
            allow_run,
        } => return mcp::serve(client, allow_aws, allow_run).await,
    };
    writeln!(io::stdout(), "{output}")?;
    Ok(())
}
