//! Profile-bound AWS operations. A client owns a fixed profile for its entire lifetime.
//! Never forward AWS stdout/stderr to the protocol or inherit protocol stdin.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, env, fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) account_id: String,
    pub(crate) profile: String,
    pub(crate) region: String,
    pub(crate) zone: String,
    pub(crate) vpc: String,
    pub(crate) subnet: String,
    pub(crate) stack: Option<String>,
    pub(crate) layer: Option<String>,
    pub(crate) sources: Option<usize>,
    pub(crate) memory_mb: Option<u64>,
    pub(crate) launcher: Option<PathBuf>,
    pub(crate) fleet: Option<String>,
    pub(crate) slot_pool: Option<String>,
    pub(crate) pair_reserve_usd: Option<f64>,
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

fn profile_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.@+/-".contains(&c))
}

impl Config {
    fn read(name: &str) -> Result<Self> {
        let path = if identifier(name) {
            env::home_dir()
                .context("no home directory")?
                .join(".config/crush-test")
                .join(format!("{name}.toml"))
        } else {
            PathBuf::from(name)
        };
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "expected a regular configuration file"
        );
        let file = fs::File::open(path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 65536,
            "invalid configuration file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no arguments or preconditions.
            ensure!(
                meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
                "use an owner-only configuration (chmod 600)"
            );
        }
        let cfg: Self = toml::from_str(&std::io::read_to_string(file)?)
            .map_err(|_| anyhow::anyhow!("invalid configuration TOML or unknown field"))?;
        let stack = cfg.stack();
        let zone = cfg.zone.strip_prefix(&cfg.region);
        ensure!(
            cfg.account_id.len() == 12
                && cfg.account_id.bytes().all(|b| b.is_ascii_digit())
                && profile_name(&cfg.profile)
                && identifier(&cfg.region)
                && cfg.region.starts_with(|c: char| c.is_ascii_lowercase())
                && zone.is_some_and(|z| z.len() == 1 && z.as_bytes()[0].is_ascii_lowercase())
                && cfg.vpc.starts_with("vpc-")
                && identifier(&cfg.vpc)
                && cfg.subnet.starts_with("subnet-")
                && identifier(&cfg.subnet)
                && stack.len() <= 62
                && stack.starts_with(|c: char| c.is_ascii_alphabetic())
                && identifier(stack)
                && !stack.contains('_')
                && !["-2", "-3", "-4"].iter().any(|s| stack.ends_with(s))
                && identifier(cfg.layer())
                && cfg.layer().len() <= 64
                && (1..=4).contains(&cfg.count())
                && matches!(cfg.memory_mb.unwrap_or(4096), 2048 | 4096)
                && cfg
                    .pair_reserve_usd
                    .is_none_or(|v| v.is_finite() && v >= 2.5),
            "invalid worker or account configuration"
        );
        Ok(cfg)
    }
    pub(crate) fn stack(&self) -> &str {
        self.stack.as_deref().unwrap_or("crush-test-driver-v2")
    }
    pub(crate) fn layer(&self) -> &str {
        self.layer.as_deref().unwrap_or("crush-test-http-driver")
    }
    pub(crate) fn count(&self) -> usize {
        self.sources.unwrap_or(1)
    }
}

pub struct Client {
    config: Option<Config>,
    profile: Option<String>,
    source: &'static str,
}

impl Client {
    pub(crate) fn cfg(&self) -> Result<&Config> {
        self.config.as_ref().context("supply --config NAME")
    }
    pub(crate) fn profile(&self) -> Result<&str> {
        self.profile.as_deref().context("missing AWS profile")
    }
    pub fn slot(&self) -> Option<&str> {
        self.config.as_ref()?.slot_pool.as_deref()
    }
    pub fn configured(&self) -> bool {
        self.config.is_some()
    }
    pub fn selected(&self) -> bool {
        self.profile.is_some()
    }
    pub fn load(name: Option<&str>, explicit: Option<String>) -> Result<Self> {
        let config = name.map(Config::read).transpose()?;
        let (profile, source) = if let Some(profile) = explicit {
            (Some(profile), "flag")
        } else if let Some(value) = env::var_os("AWS_PROFILE") {
            (
                Some(
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("invalid AWS_PROFILE"))?,
                ),
                "environment",
            )
        } else if let Some(cfg) = &config {
            (Some(cfg.profile.clone()), "config")
        } else {
            (None, "unset")
        };
        ensure!(
            profile.as_deref().is_none_or(profile_name),
            "invalid AWS profile"
        );
        Ok(Self {
            profile,
            source,
            config,
        })
    }
    pub fn reserve(&self) -> f64 {
        self.config
            .as_ref()
            .and_then(|c| c.pair_reserve_usd)
            .unwrap_or(2.5)
    }
    pub fn doctor(&self) -> Value {
        json!({"version":env!("CARGO_PKG_VERSION"), "os":env::consts::OS,"arch":env::consts::ARCH,
            "aws_profile_source":self.source,"configured_sources":self.config.as_ref().map(Config::count),
            "launcher_configured":self.config.as_ref().is_some_and(|c| c.launcher.as_ref().is_some_and(|p|p.is_absolute()&&p.is_file())&&c.fleet.is_some()&&c.slot_pool.is_some())})
    }

    pub(crate) async fn aws(&self, service: &str, op: &str, args: &[&str]) -> Result<Value> {
        let profile = self
            .profile
            .as_deref()
            .context("set AWS_PROFILE, --aws-profile or --config at startup")?;
        let mut cmd = Command::new("aws");
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .env("AWS_PAGER", "")
            .env("AWS_CLI_AUTO_PROMPT", "off")
            .env("AWS_PROFILE", profile)
            .args(["--profile", profile, "--output", "json", "--no-cli-pager"]);
        if let Some(cfg) = &self.config {
            cmd.args(["--region", &cfg.region]);
        }
        let output = timeout(
            Duration::from_secs(30),
            cmd.args([service, op]).args(args).output(),
        )
        .await
        .context("AWS CLI timed out")?
        .context("could not run AWS CLI v2")?;
        if !output.status.success() {
            bail!("AWS {service} {op} failed. Check profile, session, region and read permissions")
        }
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&output.stdout).context("invalid AWS response")
    }

    pub(crate) async fn partition(&self) -> Result<String> {
        let result = self.aws("sts", "get-caller-identity", &[]).await?;
        let account = result["Account"].as_str().context("missing account")?;
        let arn = result["Arn"]
            .as_str()
            .context("missing STS ARN")?
            .splitn(6, ':')
            .collect::<Vec<_>>();
        ensure!(
            arn.len() == 6
                && arn[0] == "arn"
                && arn[1].starts_with("aws")
                && identifier(arn[1])
                && account.len() == 12
                && account.bytes().all(|c| c.is_ascii_digit())
                && arn[4] == account,
            "invalid STS identity"
        );
        ensure!(
            self.config.as_ref().is_none_or(|c| c.account_id == account),
            "AWS account mismatch"
        );
        Ok(arn[1].to_string())
    }
    pub async fn identity(&self) -> Result<Value> {
        Ok(
            json!({"authenticated":true,"account_checked":self.config.is_some(),"partition":self.partition().await?}),
        )
    }

    pub async fn status(&self) -> Result<Value> {
        let c = self.config.as_ref().context("pool status needs --config")?;
        let partition = self.partition().await?;
        let subnet = self
            .aws("ec2", "describe-subnets", &["--subnet-ids", &c.subnet])
            .await?;
        let s = one(&subnet["Subnets"])?;
        ensure!(
            s["OwnerId"] == c.account_id
                && s["State"] == "available"
                && s["AvailabilityZone"] == c.zone
                && s["VpcId"] == c.vpc
                && s["SubnetId"] == c.subnet,
            "subnet placement mismatch"
        );
        let mut groups = HashSet::new();
        let mut signatures = HashSet::new();
        let mut inactive = 0;
        for i in 1..=c.count() {
            let name = if i == 1 {
                c.stack().to_owned()
            } else {
                format!("{}-{i}", c.stack())
            };
            let result = self
                .aws(
                    "cloudformation",
                    "describe-stacks",
                    &["--stack-name", &name],
                )
                .await?;
            let stack = one(&result["Stacks"])?;
            ensure!(
                matches!(
                    stack["StackStatus"].as_str(),
                    Some("CREATE_COMPLETE" | "UPDATE_COMPLETE" | "UPDATE_ROLLBACK_COMPLETE")
                ) && contains(
                    &stack["Tags"],
                    &json!({"Key":"Project","Value":"crush-test"})
                ),
                "stack ownership or status"
            );
            let output = |key: &str| {
                stack["Outputs"]
                    .as_array()?
                    .iter()
                    .find(|r| r["OutputKey"] == key)?["OutputValue"]
                    .as_str()
            };
            ensure!(output("Function") == Some(&name), "wrong function");
            let group = output("WorkerGroup").context("missing worker group")?;
            ensure!(
                group.starts_with("sg-") && identifier(group) && groups.insert(group.to_owned()),
                "invalid or duplicate worker group"
            );
            let f = self
                .aws(
                    "lambda",
                    "get-function-configuration",
                    &["--function-name", &name],
                )
                .await?;
            ensure!(
                f["FunctionName"] == name
                    && matches!(f["State"].as_str(), Some("Active" | "Inactive"))
                    && f["LastUpdateStatus"] == "Successful"
                    && matches!(
                        (f["Runtime"].as_str(), f["Handler"].as_str()),
                        (Some("python3.13"), Some("index.handler"))
                            | (Some("provided.al2023"), Some("bootstrap"))
                    )
                    && f["Architectures"] == json!(["x86_64"])
                    && f["Timeout"] == 100
                    && f["Environment"]
                        == json!({"Variables":{"CRUSH_TRIAL":"","CRUSH_TARGET":""}})
                    && f["VpcConfig"]["VpcId"] == c.vpc
                    && f["VpcConfig"]["SubnetIds"] == json!([c.subnet])
                    && f["VpcConfig"]["SecurityGroupIds"] == json!([group]),
                "worker is busy, misplaced or misconfigured"
            );
            inactive += usize::from(f["State"] == "Inactive");
            let layer = one(&f["Layers"])?["Arn"]
                .as_str()
                .context("missing layer")?;
            signatures.insert((
                layer.to_owned(),
                f["Runtime"].clone(),
                f["MemorySize"].as_u64().context("missing memory")?,
            ));
            let result = self
                .aws("ec2", "describe-security-groups", &["--group-ids", group])
                .await?;
            let sg = one(&result["SecurityGroups"])?;
            let rule = one(&sg["IpPermissionsEgress"])?;
            ensure!(
                sg["GroupId"] == group
                    && sg["VpcId"] == c.vpc
                    && sg["IpPermissions"] == json!([])
                    && rule["IpProtocol"] == "tcp"
                    && rule["FromPort"] == 1
                    && rule["ToPort"] == 1
                    && rule["IpRanges"] == json!([{"CidrIp":"127.0.0.1/32"}])
                    && ["Ipv6Ranges", "PrefixListIds", "UserIdGroupPairs"]
                        .iter()
                        .all(|k| rule[*k] == json!([])),
                "unexpected worker access"
            );
        }
        ensure!(signatures.len() == 1, "inconsistent worker signatures");
        let (arn, runtime, memory) = signatures.into_iter().next().context("empty pool")?;
        let prefix = format!(
            "arn:{partition}:lambda:{}:{}:layer:{}:",
            c.region,
            c.account_id,
            c.layer()
        );
        let version = arn
            .strip_prefix(&prefix)
            .context("layer identity mismatch")?;
        let number = version.parse::<u64>()?;
        ensure!(
            number > 0 && version == number.to_string(),
            "invalid layer version"
        );
        let layer = self
            .aws("lambda", "get-layer-version-by-arn", &["--arn", &arn])
            .await?;
        ensure!(
            layer["LayerVersionArn"] == arn
                && contains(&layer["CompatibleArchitectures"], &json!("x86_64"))
                && contains(&layer["CompatibleRuntimes"], &runtime),
            "layer runtime mismatch"
        );
        let digest = STANDARD.decode(
            layer["Content"]["CodeSha256"]
                .as_str()
                .context("missing archive hash")?,
        )?;
        ensure!(digest.len() == 32, "archive digest size");
        Ok(
            json!({"runtime":runtime,"sources":c.count(),"idle":true,"ready":inactive==0,"inactive_sources":inactive,
            "memory_mb":memory,"memory_matches_config":memory==c.memory_mb.unwrap_or(4096),
            "layer_version":number,"archive_sha256":digest.iter().map(|b|format!("{b:02x}")).collect::<String>()}),
        )
    }
}

fn one(array: &Value) -> Result<&Value> {
    match array.as_array().map(Vec::as_slice) {
        Some([item]) => Ok(item),
        _ => bail!("expected exactly one AWS resource"),
    }
}
fn contains(array: &Value, item: &Value) -> bool {
    array.as_array().is_some_and(|list| list.contains(item))
}
