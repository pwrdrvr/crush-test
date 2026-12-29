//! Offline worker packaging and explicit, idle-only reconciliation of the Lambda pool.
use crate::cloud::{Client, Config};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

const TEMPLATE: &str = include_str!("../bench/cloud/elastic.yaml");
const RUNTIME: &str = "provided.al2023";
const LEGACY: &str = "python3.13";
const LIMIT: u64 = 32 * 1024 * 1024;
const DRIVER: &str = "bin/crush-driver";
const BOOTSTRAP: &str = "bootstrap";

#[derive(clap::Subcommand)]
pub enum Pool {
    /// Package two trusted, static x86-64 Linux musl executables locally.
    Package {
        #[arg(long)]
        binary: PathBuf,
        /// Defaults to bootstrap beside the driver.
        #[arg(long)]
        bootstrap: Option<PathBuf>,
        /// New private layer ZIP.
        #[arg(long)]
        out: PathBuf,
    },
    /// Inspect the idle worker pool without invoking any functions.
    Status,
    /// Invoke each inactive worker once with an empty event and wait for activation.
    Wake,
    /// Preview the idle pool update, or explicitly apply it.
    Deploy {
        archive: PathBuf,
        /// Existing versioned S3 bucket in this account and region for initial deploy or migration.
        /// Retain the pinned placeholder ZIP versions and Lambda layers for rollback.
        #[arg(long)]
        bucket: Option<String>,
        #[arg(long)]
        apply: bool,
    },
}

impl Pool {
    pub async fn run(self, client: &Client) -> Result<Value> {
        match self {
            Self::Package {
                binary,
                bootstrap,
                out,
            } => {
                let runtime = bootstrap.unwrap_or_else(|| binary.with_file_name(BOOTSTRAP));
                package_layer(&binary, &runtime, &out)
            }
            Self::Status => client.status().await,
            Self::Wake => Target::load(client).await?.wake().await,
            Self::Deploy {
                archive,
                bucket,
                apply,
            } => {
                let archive = Archive::inspect(read_file(&archive)?)?;
                Target::load(client)
                    .await?
                    .deploy(archive, bucket.as_deref(), apply)
                    .await
            }
        }
    }
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "expected regular file");
    read_limited(File::open(path)?)
}

fn read_limited(reader: impl Read) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, "file too large");
    Ok(data)
}

fn check_native(data: &[u8]) -> Result<()> {
    let word = |i| u16::from_le_bytes([data[i], data[i + 1]]);
    ensure!(
        data.len() >= 64
            && data.starts_with(b"\x7fELF\x02\x01\x01")
            && matches!(word(16), 2 | 3)
            && word(18) == 62,
        "expected x86-64 Linux ELF"
    );
    let offset = usize::try_from(u64::from_le_bytes(data[32..40].try_into()?))?;
    let count = usize::from(word(56));
    ensure!(
        offset >= 64
            && word(54) == 56
            && count > 0
            && offset <= data.len().saturating_sub(count * 56),
        "invalid ELF program headers"
    );
    let mut loadable = false;
    for header in data[offset..offset + count * 56].as_chunks::<56>().0 {
        match u32::from_le_bytes(header[..4].try_into()?) {
            1 => loadable = true,
            3 => bail!("use a static musl executable"),
            _ => {}
        }
    }
    ensure!(loadable, "missing ELF load segment");
    Ok(())
}

fn zip_files(entries: &[(&str, &[u8])], mode: u32, method: CompressionMethod) -> Result<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .system(zip::System::Unix)
        .unix_permissions(mode)
        .compression_method(method)
        .last_modified_time(zip::DateTime::default());
    for &(name, data) in entries {
        writer.start_file(name, options)?;
        writer.write_all(data)?;
    }
    let mut raw = writer.finish()?.into_inner();

    // Lambda identifies both the placeholder and layer by the entire ZIP.
    // zip 0.6 wrote "made by" 4.6 on Unix and "needed" 2.0 even for
    // stored files. zip 9 derives both fields and has no writer overrides.
    // Only adjust the headers of the archive we just wrote.
    let version = match method {
        CompressionMethod::Stored => 10,
        CompressionMethod::Deflated => 20,
        _ => bail!("unsupported worker ZIP compression"),
    };
    let metadata = ZipArchive::new(Cursor::new(&raw))?.metadata();
    ensure!(metadata.len() == entries.len(), "incomplete worker ZIP");
    for i in 0..metadata.len() {
        let entry = metadata.entry(i)?;
        let local = raw
            .get_mut(usize::try_from(entry.header_start())?..)
            .context("missing worker ZIP local header")?;
        ensure!(
            local.starts_with(&[b'P', b'K', 3, 4, version, 0]),
            "unexpected worker ZIP local header"
        );
        local[4] = 20;
        let central = raw
            .get_mut(usize::try_from(entry.central_header_start())?..)
            .context("missing worker ZIP central header")?;
        ensure!(
            central.starts_with(&[b'P', b'K', 1, 2, version, 3, version, 0]),
            "unexpected worker ZIP central header"
        );
        central[4] = 46;
        central[6] = 20;
    }
    Ok(raw)
}

struct Archive {
    raw: Vec<u8>,
    summary: Value,
}

impl Archive {
    fn inspect(raw: Vec<u8>) -> Result<Self> {
        ensure!(raw.len() as u64 <= LIMIT, "archive too large");
        let mut zip = ZipArchive::new(Cursor::new(&raw))?;
        ensure!(!zip.has_duplicate_names(), "duplicate layer file name");
        ensure!(zip.len() == 2, "unexpected layer files");
        let mut summary = json!({"archive_sha256":hex_digest(&raw)});
        for (name, key) in [(DRIVER, "driver_sha256"), (BOOTSTRAP, "bootstrap_sha256")] {
            let entry = zip.by_name(name)?;
            ensure!(
                entry.size() <= LIMIT && entry.unix_mode() == Some(0o100755),
                "invalid layer file size or permissions"
            );
            let size = entry.size();
            let data = read_limited(entry)?;
            ensure!(size == data.len() as u64, "incorrect entry size");
            check_native(&data)?;
            summary[key] = json!(hex_digest(&data));
        }
        ensure!(
            summary["driver_sha256"] != summary["bootstrap_sha256"],
            "expected distinct binaries"
        );
        Ok(Self { raw, summary })
    }
}

fn hex_digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub fn package_layer(binary: &Path, bootstrap: &Path, out: &Path) -> Result<Value> {
    let driver = read_file(binary)?;
    let runtime = read_file(bootstrap)?;
    check_native(&driver)?;
    check_native(&runtime)?;
    let archive = Archive::inspect(zip_files(
        &[(DRIVER, &driver), (BOOTSTRAP, &runtime)],
        0o755,
        CompressionMethod::Deflated,
    )?)?;
    let mut file = tempfile::NamedTempFile::new_in(out.parent().unwrap_or(Path::new(".")))?;
    file.write_all(&archive.raw)?;
    file.persist_noclobber(out)?;
    Ok(archive.summary)
}

fn one(values: &Value) -> Result<&Value> {
    match values.as_array().map(Vec::as_slice) {
        Some([item]) => Ok(item),
        _ => bail!("expected one AWS resource"),
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .context("missing AWS field")
}

fn lookup<'a>(stack: &'a Value, kind: &str, key: &str) -> Result<&'a str> {
    let rows = stack[format!("{kind}s")]
        .as_array()
        .context("missing stack fields")?;
    let mut found = rows.iter().filter(|r| r[format!("{kind}Key")] == key);
    let row = found.next().context("missing stack field")?;
    ensure!(found.next().is_none(), "duplicate stack field");
    text(row, &format!("{kind}Value"))
}

trait Control {
    async fn aws(&self, service: &str, operation: &str, args: &[&str]) -> Result<Value>;
}

impl Control for Client {
    async fn aws(&self, service: &str, operation: &str, args: &[&str]) -> Result<Value> {
        match (service, operation) {
            ("cloudformation", "describe-stacks" | "deploy") | ("lambda", "invoke") => {
                special(self, operation, args).await
            }
            _ => Client::aws(self, service, operation, args).await,
        }
    }
}

// The normal client expects JSON and deliberately hides AWS stderr. These three operations
// additionally need precise missing-stack classification, single-shot invocation, or text output.
async fn special(client: &Client, operation: &str, args: &[&str]) -> Result<Value> {
    let profile = client.profile()?;
    let invoke = operation == "invoke";
    let mut cmd = Command::new("aws");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .env("AWS_PAGER", "")
        .env("AWS_CLI_AUTO_PROMPT", "off")
        .env("AWS_PROFILE", profile)
        .args([
            "--profile",
            profile,
            "--region",
            &client.cfg()?.region,
            "--output",
            "json",
            "--no-cli-pager",
        ]);
    if invoke {
        cmd.env("AWS_MAX_ATTEMPTS", "1").arg("lambda");
    } else {
        cmd.arg("cloudformation");
    }
    let seconds = match operation {
        "deploy" => 600,
        "invoke" => 125,
        _ => 30,
    };
    let out = timeout(
        Duration::from_secs(seconds),
        cmd.arg(operation).args(args).output(),
    )
    .await
    .context("AWS CLI timed out")?
    .context("could not run AWS CLI v2")?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        if operation == "describe-stacks"
            && error.contains("(ValidationError)")
            && error.contains(&format!("Stack with id {} does not exist", args[1]))
        {
            return Ok(Value::Null);
        }
        if invoke
            && [
                "ResourceNotReadyException",
                "ResourceConflictException",
                "ENINotReadyException",
            ]
            .iter()
            .any(|e| error.contains(e))
        {
            return Ok(Value::Null);
        }
        bail!("AWS {operation} failed. Check profile, session, permissions and stack status");
    }
    if operation == "describe-stacks" {
        let data: Value = serde_json::from_slice(&out.stdout)?;
        let stack = one(&data["Stacks"])?;
        ensure!(stack.is_object(), "invalid stack response");
        return Ok(stack.clone());
    }
    Ok(Value::Null)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Code {
    bucket: String,
    version: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Worker {
    group: String,
    layer: String,
    memory: u64,
    inactive: bool,
    code: Option<Code>,
    revision: String,
}

impl Worker {
    fn runtime(&self) -> &'static str {
        if self.code.is_some() { RUNTIME } else { LEGACY }
    }
}

struct Target<'a, C> {
    client: &'a C,
    cfg: &'a Config,
    prefix: String,
    key: String,
    placeholder: Vec<u8>,
}

impl<'a> Target<'a, Client> {
    async fn load(client: &'a Client) -> Result<Self> {
        let cfg = client.cfg()?;
        let partition = client.partition().await?;
        let data = client
            .aws("ec2", "describe-subnets", &["--subnet-ids", &cfg.subnet])
            .await?;
        let subnet = one(&data["Subnets"])?;
        ensure!(
            subnet["OwnerId"] == cfg.account_id
                && subnet["State"] == "available"
                && subnet["AvailabilityZone"] == cfg.zone
                && subnet["VpcId"] == cfg.vpc
                && subnet["SubnetId"] == cfg.subnet,
            "subnet placement mismatch"
        );
        let prefix = format!(
            "arn:{partition}:lambda:{}:{}:layer:{}:",
            cfg.region,
            cfg.account_id,
            cfg.layer()
        );
        Ok(Self {
            client,
            cfg,
            prefix,
            key: format!("crush-test/{}/placeholder.zip", cfg.stack()),
            placeholder: placeholder()?,
        })
    }
}

impl<C: Control> Target<'_, C> {
    async fn config(&self, name: &str) -> Result<Value> {
        self.client
            .aws(
                "lambda",
                "get-function-configuration",
                &["--function-name", name],
            )
            .await
    }

    async fn inspect(&self, name: &str) -> Result<Option<Worker>> {
        let stack = self
            .client
            .aws("cloudformation", "describe-stacks", &["--stack-name", name])
            .await?;
        if stack.is_null() {
            return Ok(None);
        }
        let group = check_stack(&stack, name)?;
        let function = self.config(name).await?;
        let worker = self.check_function(&function, &stack, name, group)?;
        let data = self
            .client
            .aws("ec2", "describe-security-groups", &["--group-ids", group])
            .await?;
        check_group(one(&data["SecurityGroups"])?, group, &self.cfg.vpc)?;
        Ok(Some(worker))
    }

    fn check_function(&self, f: &Value, stack: &Value, name: &str, group: &str) -> Result<Worker> {
        ensure!(
            f["FunctionName"] == name
                && matches!(f["State"].as_str(), Some("Active" | "Inactive"))
                && f["LastUpdateStatus"] == "Successful"
                && f["Architectures"] == json!(["x86_64"])
                && f["Timeout"] == 100
                && f["Environment"] == json!({"Variables":{"CRUSH_TRIAL":"","CRUSH_TARGET":""}})
                && f["VpcConfig"]["VpcId"] == self.cfg.vpc
                && f["VpcConfig"]["SubnetIds"] == json!([self.cfg.subnet])
                && f["VpcConfig"]["SecurityGroupIds"] == json!([group]),
            "worker is busy, misplaced or misconfigured"
        );
        let code = match (f["Runtime"].as_str(), f["Handler"].as_str()) {
            (Some(LEGACY), Some("index.handler")) => None,
            (Some(RUNTIME), Some("bootstrap")) => {
                ensure!(
                    f["CodeSha256"] == STANDARD.encode(Sha256::digest(&self.placeholder))
                        && lookup(stack, "Parameter", "CodeKey")? == self.key,
                    "unexpected worker code"
                );
                let bucket = lookup(stack, "Parameter", "CodeBucket")?;
                let version = lookup(stack, "Parameter", "CodeVersion")?;
                check_bucket_name(bucket)?;
                check_version(version)?;
                Some(Code {
                    bucket: bucket.into(),
                    version: version.into(),
                })
            }
            _ => bail!("unexpected worker runtime"),
        };
        let layer = text(one(&f["Layers"])?, "Arn")?;
        layer_version(&self.prefix, layer)?;
        Ok(Worker {
            group: group.into(),
            layer: layer.into(),
            memory: f["MemorySize"].as_u64().context("missing memory")?,
            inactive: f["State"] == "Inactive",
            code,
            revision: text(f, "RevisionId")?.into(),
        })
    }

    async fn digest(&self, arn: &str, runtime: &str) -> Result<String> {
        layer_version(&self.prefix, arn)?;
        let layer = self
            .client
            .aws("lambda", "get-layer-version-by-arn", &["--arn", arn])
            .await?;
        check_layer(&layer, arn, runtime)
    }

    // Allow an incomplete or mixed pool after interruption. Verify every existing worker and
    // immutable layer before the first write, including slots that won't need an update.
    async fn inventory(&self) -> Result<Inventory> {
        let mut slots = Vec::new();
        let mut groups = HashSet::new();
        let mut digests = BTreeMap::new();
        for n in 1..=self.cfg.count() {
            let name = if n == 1 {
                self.cfg.stack().to_owned()
            } else {
                format!("{}-{n}", self.cfg.stack())
            };
            let worker = self.inspect(&name).await?;
            if let Some(w) = &worker {
                ensure!(groups.insert(w.group.clone()), "duplicate worker groups");
                let key = (w.layer.clone(), w.runtime());
                if let std::collections::btree_map::Entry::Vacant(e) = digests.entry(key) {
                    e.insert(self.digest(&w.layer, w.runtime()).await?);
                }
            }
            slots.push((name, worker));
        }
        Ok(Inventory { slots, digests })
    }

    async fn wake(&self) -> Result<Value> {
        let inventory = self.inventory().await?;
        let workers: Vec<_> = inventory
            .slots
            .iter()
            .filter_map(|(name, w)| Some((name, w.as_ref()?)))
            .collect();
        ensure!(!workers.is_empty(), "no workers deployed");
        let temp = tempfile::tempdir()?;
        let mut count = 0;
        for (name, w) in &workers {
            if w.inactive {
                let out = temp.path().join(name);
                self.client
                    .aws(
                        "lambda",
                        "invoke",
                        &[
                            "--function-name",
                            name,
                            "--cli-read-timeout",
                            "115",
                            "--cli-binary-format",
                            "raw-in-base64-out",
                            "--payload",
                            "{}",
                            path_str(&out)?,
                        ],
                    )
                    .await?;
                count += 1;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(180);
        for (name, w) in &workers {
            if w.inactive {
                loop {
                    let state = tokio::time::timeout_at(deadline, self.config(name))
                        .await
                        .context("activation timed out")??;
                    match state["State"].as_str() {
                        Some("Active") => break,
                        Some("Inactive" | "Pending") => sleep(Duration::from_secs(2)).await,
                        _ => bail!("worker activation failed"),
                    }
                }
            }
        }
        for (name, w) in &workers {
            let mut actual = self.inspect(name).await?.context("worker disappeared")?;
            ensure!(!actual.inactive, "worker did not activate");
            actual.inactive = w.inactive;
            ensure!(&actual == *w, "worker changed while waking");
        }
        Ok(json!({"ready":true,"sources":workers.len(),"reactivated":count}))
    }

    async fn check_bucket(&self, bucket: &str) -> Result<()> {
        check_bucket_name(bucket)?;
        let args = [
            "--bucket",
            bucket,
            "--expected-bucket-owner",
            &self.cfg.account_id,
        ];
        let location = self
            .client
            .aws("s3api", "get-bucket-location", &args)
            .await?;
        ensure!(
            bucket_region(&location)? == self.cfg.region,
            "bucket region mismatch"
        );
        let versioning = self
            .client
            .aws("s3api", "get-bucket-versioning", &args)
            .await?;
        ensure!(
            versioning["Status"] == "Enabled",
            "enable bucket versioning first"
        );
        Ok(())
    }

    async fn verify_code(&self, code: &Code) -> Result<()> {
        let head = self
            .client
            .aws(
                "s3api",
                "head-object",
                &[
                    "--bucket",
                    &code.bucket,
                    "--expected-bucket-owner",
                    &self.cfg.account_id,
                    "--key",
                    &self.key,
                    &format!("--version-id={}", code.version),
                    "--checksum-mode",
                    "ENABLED",
                ],
            )
            .await?;
        ensure!(
            head["VersionId"] == code.version
                && head["ChecksumSHA256"] == STANDARD.encode(Sha256::digest(&self.placeholder)),
            "unexpected placeholder object"
        );
        Ok(())
    }

    async fn stage(&self, bucket: &str, dir: &Path) -> Result<Code> {
        // Only this inert ZIP goes to S3. CloudFormation needs its exact version on rollback.
        let path = dir.join("placeholder.zip");
        fs::write(&path, &self.placeholder)?;
        let hash = STANDARD.encode(Sha256::digest(&self.placeholder));
        let result = self
            .client
            .aws(
                "s3api",
                "put-object",
                &[
                    "--bucket",
                    bucket,
                    "--key",
                    &self.key,
                    "--expected-bucket-owner",
                    &self.cfg.account_id,
                    "--body",
                    path_str(&path)?,
                    "--checksum-sha256",
                    &hash,
                ],
            )
            .await?;
        let version = text(&result, "VersionId")?;
        check_version(version)?;
        let code = Code {
            bucket: bucket.into(),
            version: version.into(),
        };
        self.verify_code(&code).await?;
        Ok(code)
    }

    async fn publish(&self, archive: &Archive, dir: &Path) -> Result<String> {
        let path = dir.join("driver.zip");
        fs::write(&path, &archive.raw)?;
        let result = self
            .client
            .aws(
                "lambda",
                "publish-layer-version",
                &[
                    "--layer-name",
                    self.cfg.layer(),
                    "--compatible-runtimes",
                    RUNTIME,
                    "--compatible-architectures",
                    "x86_64",
                    "--zip-file",
                    &format!("fileb://{}", path_str(&path)?),
                ],
            )
            .await?;
        let arn = text(&result, "LayerVersionArn")?;
        ensure!(
            self.digest(arn, RUNTIME).await? == archive.summary["archive_sha256"],
            "published layer differs from archive"
        );
        Ok(arn.into())
    }

    async fn same_template(&self, name: &str) -> Result<bool> {
        let data = self
            .client
            .aws(
                "cloudformation",
                "get-template",
                &["--stack-name", name, "--template-stage", "Original"],
            )
            .await?;
        Ok(data["TemplateBody"]
            .as_str()
            .is_some_and(|body| body.trim() == TEMPLATE.trim()))
    }

    async fn deploy(&self, archive: Archive, bucket: Option<&str>, apply: bool) -> Result<Value> {
        let inventory = self.inventory().await?;
        let existing = inventory.matching_layer(&archive.summary["archive_sha256"]);
        let memory = self.cfg.memory_mb.unwrap_or(4096);
        let mut changes = Vec::new();
        let mut inactive = 0;
        let mut pinned = None;
        for (name, worker) in &inventory.slots {
            if let Some(w) = worker {
                inactive += usize::from(w.inactive);
                if let Some(code) = &w.code {
                    if let Some(previous) = pinned {
                        ensure!(previous == code, "inconsistent worker code versions");
                    }
                    pinned = Some(code);
                    if Some(w.layer.as_str()) == existing
                        && w.memory == memory
                        && self.same_template(name).await?
                    {
                        continue;
                    }
                }
            }
            changes.push((name, worker));
        }
        let mut result = archive.summary.clone();
        result["sources"] = json!(inventory.slots.len());
        result["memory_mb"] = json!(memory);
        result["changes"] = json!(changes.len());
        result["inactive_sources"] = json!(inactive);
        result["new_layer"] = json!(existing.is_none());
        result["needs_bucket"] = json!(pinned.is_none());
        if let Some(code) = pinned {
            ensure!(
                bucket.is_none_or(|b| b == code.bucket),
                "bucket differs from pinned pool"
            );
        }
        if changes.is_empty() {
            result["action"] = json!("unchanged");
            result["layer_version"] = json!(layer_version(
                &self.prefix,
                existing.context("missing layer")?
            )?);
            return Ok(result);
        }
        let bucket = pinned.map(|c| c.bucket.as_str()).or(bucket);
        if let Some(bucket) = bucket {
            self.check_bucket(bucket).await?;
            if let Some(code) = pinned {
                self.verify_code(code).await?;
            }
        }
        if !apply {
            result["action"] = json!("preview");
            return Ok(result);
        }
        ensure!(
            inactive == 0,
            "inactive worker, run pool wake before applying changes"
        );
        let bucket = bucket.context("supply --bucket for initial deploy or legacy migration")?;
        let tmp = tempfile::tempdir()?;
        let template = tmp.path().join("elastic.yaml");
        fs::write(&template, TEMPLATE)?;
        let code = match pinned {
            Some(code) => code.clone(),
            None => self.stage(bucket, tmp.path()).await?,
        };
        let layer = match existing {
            Some(arn) => arn.to_owned(),
            None => self.publish(&archive, tmp.path()).await?,
        };
        for (name, previous) in changes {
            ensure!(
                self.inspect(name).await?.as_ref() == previous.as_ref(),
                "worker changed before deployment"
            );
            self.client
                .aws(
                    "cloudformation",
                    "deploy",
                    &[
                        "--stack-name",
                        name,
                        "--template-file",
                        path_str(&template)?,
                        "--parameter-overrides",
                        &format!("Vpc={}", self.cfg.vpc),
                        &format!("Subnet={}", self.cfg.subnet),
                        &format!("Function={name}"),
                        &format!("DriverLayer={layer}"),
                        &format!("MemoryMB={memory}"),
                        &format!("CodeBucket={bucket}"),
                        &format!("CodeVersion={}", code.version),
                        &format!("CodeKey={}", self.key),
                        "--capabilities",
                        "CAPABILITY_IAM",
                        "--no-fail-on-empty-changeset",
                        "--tags",
                        "Project=crush-test",
                    ],
                )
                .await?;
            let worker = self
                .inspect(name)
                .await?
                .context("missing worker after deploy")?;
            ensure!(worker.matches(&layer, memory, &code), "deployment mismatch");
        }
        let verified = self.inventory().await?;
        ensure!(
            verified.matching_layer(&archive.summary["archive_sha256"]) == Some(layer.as_str())
                && verified
                    .slots
                    .iter()
                    .all(|(_, w)| w.as_ref().is_some_and(|w| w.matches(&layer, memory, &code))),
            "inconsistent pool after deployment"
        );
        result["action"] = json!("applied");
        result["layer_version"] = json!(layer_version(&self.prefix, &layer)?);
        Ok(result)
    }
}

impl Worker {
    fn matches(&self, layer: &str, memory: u64, code: &Code) -> bool {
        self.layer == layer
            && self.memory == memory
            && self.code.as_ref() == Some(code)
            && !self.inactive
    }
}

struct Inventory {
    slots: Vec<(String, Option<Worker>)>,
    digests: BTreeMap<(String, &'static str), String>,
}

impl Inventory {
    fn matching_layer(&self, expected: &Value) -> Option<&str> {
        self.digests
            .iter()
            .find(|((_, runtime), digest)| *runtime == RUNTIME && expected == *digest)
            .map(|((arn, _), _)| arn.as_str())
    }
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("non-UTF-8 temporary path")
}

fn placeholder() -> Result<Vec<u8>> {
    zip_files(
        &[(
            "README",
            b"Crush Test runtime and driver are supplied by the Lambda layer.\n",
        )],
        0o644,
        CompressionMethod::Stored,
    )
}

fn bucket_region(location: &Value) -> Result<&str> {
    match location.get("LocationConstraint") {
        Some(Value::Null) => Ok("us-east-1"),
        Some(Value::String(s)) if s == "EU" => Ok("eu-west-1"),
        Some(Value::String(s)) => Ok(s),
        _ => bail!("missing bucket region"),
    }
}

fn check_bucket_name(s: &str) -> Result<()> {
    ensure!(
        (3..=63).contains(&s.len())
            && !s.starts_with(['-', '.'])
            && !s.ends_with(['-', '.'])
            && !s.contains("..")
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-".contains(&c)),
        "expected S3 bucket name"
    );
    Ok(())
}

fn check_version(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && s != "null"
            && s.len() <= 1024
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+/=".contains(&b)),
        "invalid S3 version"
    );
    Ok(())
}

fn layer_version(prefix: &str, arn: &str) -> Result<u64> {
    let version = arn
        .strip_prefix(prefix)
        .context("layer identity mismatch")?;
    let number = version.parse::<u64>()?;
    ensure!(
        number > 0 && version == number.to_string(),
        "invalid layer version"
    );
    Ok(number)
}

fn check_layer(layer: &Value, arn: &str, runtime: &str) -> Result<String> {
    ensure!(
        layer["LayerVersionArn"] == arn
            && layer["CompatibleArchitectures"]
                .as_array()
                .is_some_and(|a| a.contains(&json!("x86_64")))
            && layer["CompatibleRuntimes"]
                .as_array()
                .is_some_and(|a| a.contains(&json!(runtime))),
        "layer runtime mismatch"
    );
    let digest = STANDARD.decode(text(&layer["Content"], "CodeSha256")?)?;
    ensure!(digest.len() == 32, "invalid archive digest");
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn check_stack<'a>(stack: &'a Value, name: &str) -> Result<&'a str> {
    ensure!(
        stack["StackName"] == name
            && matches!(
                stack["StackStatus"].as_str(),
                Some("CREATE_COMPLETE" | "UPDATE_COMPLETE" | "UPDATE_ROLLBACK_COMPLETE")
            )
            && stack["Tags"]
                .as_array()
                .is_some_and(|t| t.contains(&json!({"Key":"Project","Value":"crush-test"})))
            && lookup(stack, "Output", "Function")? == name,
        "stack ownership or status"
    );
    let group = lookup(stack, "Output", "WorkerGroup")?;
    ensure!(
        group.starts_with("sg-")
            && group
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid worker group"
    );
    Ok(group)
}

fn check_group(sg: &Value, group: &str, vpc: &str) -> Result<()> {
    let rule = one(&sg["IpPermissionsEgress"])?;
    ensure!(
        sg["GroupId"] == group
            && sg["VpcId"] == vpc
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn elf(marker: u8) -> Vec<u8> {
        let mut data = vec![0; 121];
        data[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        data[16] = 3;
        data[18] = 62;
        data[32] = 64;
        data[54] = 56;
        data[56] = 1;
        data[64] = 1;
        data[120] = marker;
        data
    }

    fn archive() -> Archive {
        Archive::inspect(
            zip_files(
                &[(DRIVER, &elf(1)), (BOOTSTRAP, &elf(2))],
                0o755,
                CompressionMethod::Deflated,
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn deterministic_package_and_exclusive_output() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let driver = temp.path().join("driver");
        let runtime = temp.path().join("bootstrap");
        let out = temp.path().join("driver.zip");
        fs::write(&driver, elf(1))?;
        fs::write(&runtime, elf(2))?;
        let summary = package_layer(&driver, &runtime, &out)?;
        // Whole ZIP produced by 5fb9825 with elf(1) and elf(2).
        assert_eq!(
            summary["archive_sha256"],
            "6d5bddbe59ee0022675ddabce5475e08771ce4cebb7f274b7249fdeebb5d056c"
        );
        assert_eq!(summary["driver_sha256"], hex_digest(&elf(1)));
        assert_eq!(summary["bootstrap_sha256"], hex_digest(&elf(2)));
        assert!(package_layer(&driver, &runtime, &out).is_err());
        assert_eq!(fs::read(out)?, archive().raw);
        Ok(())
    }

    #[test]
    fn placeholder_matches_deployed_code_digest() -> Result<()> {
        // The README-only ZIP from 5fb9825 is the worker's CodeSha256 input.
        assert_eq!(
            hex_digest(&placeholder()?),
            "05947cc181bc913431ac63703861896e392edc14c21469e7b4b3d1d8958f0bf6"
        );
        Ok(())
    }

    #[test]
    fn reject_invalid_worker_archives() -> Result<()> {
        for (offset, byte) in [(0, 0), (18, 183), (32, 255), (56, 2), (64, 3), (64, 0)] {
            let mut bad = elf(1);
            bad[offset] = byte;
            for (a, b) in [(&bad, &elf(2)), (&elf(2), &bad)] {
                assert!(
                    Archive::inspect(zip_files(
                        &[(DRIVER, a), (BOOTSTRAP, b)],
                        0o755,
                        CompressionMethod::Stored
                    )?)
                    .is_err()
                );
            }
        }
        for (name, mode) in [("../bootstrap", 0o755), (BOOTSTRAP, 0o644)] {
            assert!(
                Archive::inspect(zip_files(
                    &[(DRIVER, &elf(1)), (name, &elf(2))],
                    mode,
                    CompressionMethod::Stored
                )?)
                .is_err()
            );
        }
        assert!(Archive::inspect(placeholder()?).is_err());
        Ok(())
    }

    #[test]
    fn reject_duplicate_names_in_complete_worker_layer() -> Result<()> {
        for repeated in [DRIVER, BOOTSTRAP] {
            // ZipWriter rejects duplicate names. Rename a third valid entry
            // in both headers while keeping both required binaries present.
            let alias = repeated.to_ascii_uppercase();
            let mut raw = zip_files(
                &[(DRIVER, &elf(1)), (BOOTSTRAP, &elf(2)), (&alias, &elf(3))],
                0o755,
                CompressionMethod::Stored,
            )?;
            let mut renamed = 0;
            for i in 0..=raw.len() - alias.len() {
                let name = &mut raw[i..i + alias.len()];
                if name == alias.as_bytes() {
                    name.copy_from_slice(repeated.as_bytes());
                    renamed += 1;
                }
            }
            assert_eq!(renamed, 2);
            assert!(
                Archive::inspect(raw).is_err(),
                "accepted duplicate {repeated}"
            );
        }
        Ok(())
    }

    #[test]
    fn namespace_and_region() {
        for bad in ["layer:01", "other:1", "layer:0", "layer:-1", "layer:1:2"] {
            assert!(layer_version("layer:", bad).is_err());
        }
        assert_eq!(layer_version("layer:", "layer:42").unwrap(), 42);
        assert!(bucket_region(&json!({})).is_err());
        assert_eq!(
            bucket_region(&json!({"LocationConstraint":null})).unwrap(),
            "us-east-1"
        );
        assert_eq!(
            bucket_region(&json!({"LocationConstraint":"EU"})).unwrap(),
            "eu-west-1"
        );
        assert!(check_version("null").is_err());
        assert!(check_bucket_name("--region").is_err());
        assert!(check_bucket_name("file://bucket").is_err());
        assert!(
            TEMPLATE.contains("Runtime: provided.al2023")
                && TEMPLATE.contains("Handler: bootstrap")
        );
        assert!(!TEMPLATE.contains("ZipFile:"));
    }

    #[derive(Default)]
    struct Fake {
        writes: RefCell<Vec<String>>,
        native: RefCell<HashSet<String>>,
        inactive: Cell<bool>,
        fault: Cell<&'static str>,
    }

    impl Fake {
        fn target<'a>(&'a self, cfg: &'a Config) -> Target<'a, Self> {
            Target {
                client: self,
                cfg,
                prefix: "layer:".into(),
                key: "crush-test/demo/placeholder.zip".into(),
                placeholder: placeholder().unwrap(),
            }
        }
    }

    fn config() -> Config {
        serde_json::from_value(json!({"account_id":"000000000000","profile":"test","region":"us-east-1",
            "zone":"us-east-1a","vpc":"vpc-test","subnet":"subnet-test","stack":"demo","sources":2})).unwrap()
    }

    impl Control for Fake {
        async fn aws(&self, service: &str, op: &str, args: &[&str]) -> Result<Value> {
            let arg = |key: &str| {
                args.windows(2)
                    .find(|pair| pair[0] == key)
                    .map(|pair| pair[1])
                    .unwrap()
            };
            let fault = self.fault.get();
            if service == "s3api" {
                assert_eq!(arg("--expected-bucket-owner"), "000000000000");
                assert_eq!(arg("--bucket"), "test-bucket");
            }
            if matches!(
                op,
                "publish-layer-version" | "put-object" | "deploy" | "invoke"
            ) {
                self.writes.borrow_mut().push(op.into());
            }
            let checksum = STANDARD.encode(Sha256::digest(placeholder()?));
            Ok(match op {
                "describe-stacks" => {
                    let name = arg("--stack-name");
                    if name == "demo-2" && !self.native.borrow().contains(name) {
                        return Ok(Value::Null);
                    }
                    json!({"StackName":name, "StackStatus": if fault=="rollback" {"ROLLBACK_COMPLETE"} else {"UPDATE_ROLLBACK_COMPLETE"},
                        "Tags":[{"Key":"Project","Value": if fault=="owner" {"foreign"} else {"crush-test"}}],
                        "Outputs":[{"OutputKey":"Function","OutputValue":name},{"OutputKey":"WorkerGroup","OutputValue":format!("sg-{name}")}],
                        "Parameters":[{"ParameterKey":"CodeBucket","ParameterValue":"test-bucket"},
                        {"ParameterKey":"CodeKey","ParameterValue":"crush-test/demo/placeholder.zip"},
                        {"ParameterKey":"CodeVersion","ParameterValue":"pinned"}]})
                }
                "get-function-configuration" => {
                    let name = arg("--function-name");
                    let native = self.native.borrow().contains(name);
                    json!({"FunctionName":name,"State":if self.inactive.get() {"Inactive"} else {"Active"},
                        "LastUpdateStatus":"Successful","Architectures":["x86_64"],"Timeout":100,
                        "Runtime":if native {RUNTIME} else {LEGACY},
                        "Handler":if native || fault=="handler" {"bootstrap"} else {"index.handler"},
                        "VpcConfig":{"VpcId":"vpc-test","SubnetIds":[if fault=="network" {"subnet-other"} else {"subnet-test"}],
                            "SecurityGroupIds":[format!("sg-{name}")]},
                        "Environment":{"Variables":{"CRUSH_TRIAL":if fault=="busy" {"armed"} else {""},"CRUSH_TARGET":""}},
                        "Layers":[{"Arn":if native {"layer:2"} else if fault=="layer" {"other:1"} else {"layer:1"}}],
                        "RevisionId":"rev","MemorySize":4096,"CodeSha256":checksum})
                }
                "describe-security-groups" => {
                    json!({"SecurityGroups":[{"GroupId":arg("--group-ids"),"VpcId":"vpc-test",
                    "IpPermissions":[],"IpPermissionsEgress":[{"IpProtocol":"tcp","FromPort":1,"ToPort":if fault=="egress"{2}else{1},
                    "IpRanges":[{"CidrIp":"127.0.0.1/32"}],"Ipv6Ranges":[],"PrefixListIds":[],"UserIdGroupPairs":[]}]}]})
                }
                "get-layer-version-by-arn" => {
                    let arn = arg("--arn");
                    let runtime = if arn == "layer:1" { LEGACY } else { RUNTIME };
                    json!({"LayerVersionArn":arn,"CompatibleRuntimes":[runtime],"CompatibleArchitectures":["x86_64"],
                        "Content":{"CodeSha256":STANDARD.encode(Sha256::digest(archive().raw))}})
                }
                "get-bucket-location" => {
                    json!({"LocationConstraint": if fault=="region" {"other"} else {"us-east-1"}})
                }
                "get-bucket-versioning" => {
                    json!({"Status":if fault=="versioning" {"Suspended"} else {"Enabled"}})
                }
                "put-object" => {
                    assert_eq!(fs::read(arg("--body"))?, placeholder()?);
                    assert_eq!(arg("--checksum-sha256"), checksum);
                    json!({"VersionId":"pinned"})
                }
                "head-object" => json!({"VersionId":"pinned","ChecksumSHA256":checksum}),
                "publish-layer-version" => {
                    assert_eq!(arg("--compatible-runtimes"), RUNTIME);
                    assert_eq!(
                        fs::read(arg("--zip-file").strip_prefix("fileb://").unwrap())?,
                        archive().raw
                    );
                    json!({"LayerVersionArn":"layer:2"})
                }
                "get-template" => json!({"TemplateBody":TEMPLATE}),
                "deploy" => {
                    let name = arg("--stack-name");
                    if name == "demo-2" && fault == "interrupted" {
                        bail!("interrupted")
                    }
                    assert!(
                        args.contains(&"DriverLayer=layer:2")
                            && args.contains(&"CodeVersion=pinned")
                    );
                    self.native.borrow_mut().insert(name.into());
                    Value::Null
                }
                "invoke" => {
                    assert_eq!(arg("--payload"), "{}");
                    assert!(self.inactive.replace(false));
                    Value::Null
                }
                _ => panic!("unexpected operation {op}"),
            })
        }
    }

    #[tokio::test]
    async fn legacy_migration_and_partial_retry_reuse_pins() -> Result<()> {
        let cfg = config();
        let aws = Fake::default();
        let target = aws.target(&cfg);
        let preview = target.deploy(archive(), None, false).await?;
        assert_eq!(preview["changes"], 2);
        assert_eq!(preview["new_layer"], true);
        assert_eq!(preview["needs_bucket"], true);
        assert!(target.deploy(archive(), None, true).await.is_err());
        assert!(aws.writes.borrow().is_empty());
        aws.fault.set("interrupted");
        assert!(
            target
                .deploy(archive(), Some("test-bucket"), true)
                .await
                .is_err()
        );
        assert_eq!(
            *aws.writes.borrow(),
            ["put-object", "publish-layer-version", "deploy", "deploy"]
        );
        aws.fault.set("");
        aws.writes.borrow_mut().clear();
        let result = target.deploy(archive(), None, true).await?;
        assert_eq!(result["action"], "applied");
        assert_eq!(result["changes"], 1);
        assert_eq!(result["new_layer"], false);
        assert_eq!(
            target.deploy(archive(), None, true).await?["action"],
            "unchanged"
        );
        assert_eq!(*aws.writes.borrow(), ["deploy"]);
        Ok(())
    }

    #[tokio::test]
    async fn refuse_writes_before_all_checks_and_wake_only_once() -> Result<()> {
        let cfg = config();
        let aws = Fake::default();
        let target = aws.target(&cfg);
        for fault in [
            "owner",
            "rollback",
            "handler",
            "network",
            "layer",
            "busy",
            "egress",
            "region",
            "versioning",
        ] {
            aws.fault.set(fault);
            assert!(
                target
                    .deploy(archive(), Some("test-bucket"), true)
                    .await
                    .is_err(),
                "{fault}"
            );
        }
        aws.fault.set("");
        aws.inactive.set(true);
        assert!(
            target
                .deploy(archive(), Some("test-bucket"), true)
                .await
                .is_err()
        );
        assert!(aws.writes.borrow().is_empty());
        assert_eq!(target.wake().await?["reactivated"], 1);
        assert_eq!(target.wake().await?["reactivated"], 0);
        assert_eq!(*aws.writes.borrow(), ["invoke"]);
        Ok(())
    }
}
