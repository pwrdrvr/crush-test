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
    /// Profile for read-only AWS calls. Overrides AWS_PROFILE and the configuration.
    #[arg(long, global = true)]
    aws_profile: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Pool {
    /// Check deployment, placement, idle access and layer consistency (read-only).
    Status,
}

#[derive(Subcommand)]
enum Command {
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
        #[arg(value_parser=["steady","burst","capacity"])]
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
        #[arg(value_parser=["reference"])]
        section: Option<String>,
    },
    /// Print the skill embedded in the MCP server.
    Skill,
    /// Verify the selected AWS identity without printing account or profile names.
    Identity,
    /// Inspect the optional worker pool.
    Pool {
        #[command(subcommand)]
        action: Pool,
    },
    /// Serve MCP on stdin/stdout. Cloud tools are opt-in.
    Mcp {
        #[arg(long)]
        allow_aws: bool,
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
    let output = match args.command {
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
            return Ok(io::stdout().write_all(if section.is_some() {
                include_bytes!("../bench/README.md").as_slice()
            } else {
                DOCS.as_bytes()
            })?);
        }
        Command::Skill => return Ok(io::stdout().write_all(SKILL.as_bytes())?),
        Command::Identity => client.identity().await?,
        Command::Pool {
            action: Pool::Status,
        } => client.status().await?,
        Command::Mcp { allow_aws } => return mcp::serve(client, allow_aws).await,
    };
    writeln!(io::stdout(), "{output}")?;
    Ok(())
}
