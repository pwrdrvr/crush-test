//! SSH over SSM with a pinned host key and a fresh EC2 Instance Connect identity.
use crate::{bundle, cloud::Client, fleet::checked_id, state::*};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};

const HTTP: &str = "crush/unslow/experiments/http/target/release/unslow-http";
const DRIVER: &str = "crush/target/release/crush-driver";
const GUEST: &str = "crush/target/release/crush-guest";
const BUILD: &str = r#"set -eu
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTUP_TOOLCHAIN=1.100.1
cd crush
rustc -Vv
cargo build --release --locked --manifest-path unslow/experiments/http/Cargo.toml &
app=$!
cargo build --release --locked --jobs 6 --bin crush-driver --bin crush-guest
cargo test --release --locked --jobs 4 --bin crush-driver
wait "$app"
"#;

pub struct Remote<'a> {
    client: &'a Client,
    instance: String,
    key: PathBuf,
    known: PathBuf,
    socket: PathBuf,
    master: Option<Child>,
}
pub struct Pair<'a> {
    pub driver: Remote<'a>,
    pub server: Remote<'a>,
    _keys: tempfile::TempDir,
}
pub struct Agent {
    _process: Child,
    read: BufReader<ChildStdout>,
    write: ChildStdin,
}

async fn host_key(client: &Client, id: &str) -> Result<String> {
    let res = client
        .aws(
            "ssm",
            "send-command",
            &[
                "--document-name",
                "AWS-RunShellScript",
                "--instance-ids",
                id,
                "--parameters",
                r#"{"commands":["cat /etc/ssh/ssh_host_ed25519_key.pub"]}"#,
            ],
        )
        .await?;
    let command = text(&res["Command"]["CommandId"])?;
    for _ in 0..24 {
        sleep(Duration::from_secs(1)).await;
        let Ok(v) = client
            .aws(
                "ssm",
                "get-command-invocation",
                &["--command-id", command, "--instance-id", id],
            )
            .await
        else {
            continue;
        };
        if v["Status"] == "Success" {
            let mut parts = text(&v["StandardOutputContent"])?.split_whitespace();
            ensure!(parts.next() == Some("ssh-ed25519"), "expected ed25519");
            let public = parts.next().context("missing host key")?;
            ensure!(
                public.len() > 32
                    && public
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
                "invalid host key"
            );
            return Ok(format!("{id} ssh-ed25519 {public}\n"));
        }
        ensure!(
            matches!(
                v["Status"].as_str(),
                Some("Pending" | "InProgress" | "Delayed")
            ),
            "host identity lookup failed"
        );
    }
    anyhow::bail!("timed out pinning guest identity")
}

impl<'a> Remote<'a> {
    async fn connect(client: &'a Client, h: &Value, dir: &Path, role: &str) -> Result<Self> {
        let id = checked_id(&h["id"], "i-")?;
        let key = dir.join(format!("{role}.key"));
        let known = dir.join(format!("{role}.hosts"));
        fs::write(&known, host_key(client, id).await?)?;
        ensure!(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .stdin(Stdio::null())
                .status()
                .await?
                .success(),
            "session key generation"
        );
        let mut session = Self {
            client,
            instance: id.into(),
            key,
            known,
            socket: dir.join(role),
            master: None,
        };
        // Windows OpenSSH has no ControlMaster. Refresh the short authorization
        // for each channel there. Unix keeps a single managed master per guest.
        if cfg!(unix) {
            let mut cmd = session.ssh().await?;
            let mut master = cmd
                .args(["-M", "-N"])
                .arg(session.dest())
                .stdout(Stdio::null())
                .spawn()?;
            timeout(Duration::from_secs(55), async {
                loop {
                    ensure!(master.try_wait()?.is_none(), "SSH session stopped");
                    if session.socket.exists() {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            session.master = Some(master);
        }
        Ok(session)
    }
    fn dest(&self) -> String {
        format!("ubuntu@{}", self.instance)
    }
    async fn ssh(&self) -> Result<Command> {
        let c = self.client.cfg()?;
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-F",
            "none",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ConnectTimeout=30",
        ])
        .arg("-o")
        .arg(format!("UserKnownHostsFile=\"{}\"", self.known.display()))
        .args(["-o", "GlobalKnownHostsFile=none"])
        .arg("-i")
        .arg(&self.key)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env("AWS_PROFILE", self.client.profile()?)
        .env("AWS_REGION", &c.region)
        .env("AWS_DEFAULT_REGION", &c.region)
        .env("AWS_PAGER", "");
        // Give the proxy the same named profile as the API calls.
        for k in [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_SECURITY_TOKEN",
        ] {
            cmd.env_remove(k);
        }
        if cfg!(unix) {
            cmd.arg("-S").arg(&self.socket);
        }
        if self.master.is_some() {
            cmd.args(["-o", "ProxyCommand=false"]);
        } else {
            let key = fs::read_to_string(self.key.with_extension("key.pub"))?;
            let response = self
                .client
                .aws(
                    "ec2-instance-connect",
                    "send-ssh-public-key",
                    &[
                        "--instance-id",
                        &self.instance,
                        "--availability-zone",
                        &c.zone,
                        "--instance-os-user",
                        "ubuntu",
                        "--ssh-public-key",
                        key.trim(),
                    ],
                )
                .await?;
            ensure!(response["Success"] == true, "guest key rejected");
            cmd.arg("-o").arg(format!("ProxyCommand=aws ssm start-session --region {} --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p",c.region));
        }
        Ok(cmd)
    }
    pub async fn input(&self, cmd: &str, data: &[u8], timeout_secs: u64) -> Result<Vec<u8>> {
        let mut child = self
            .ssh()
            .await?
            .arg(self.dest())
            .arg(cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().context("SSH stdin")?;
        timeout(Duration::from_secs(timeout_secs), async {
            let send = async move {
                stdin.write_all(data).await?;
                stdin.shutdown().await
            };
            let (_, output) = tokio::try_join!(send, child.wait_with_output())?;
            ensure!(
                output.status.success(),
                "remote operation failed ({})",
                output.status
            );
            Ok(output.stdout)
        })
        .await?
    }
    async fn call(&self, cmd: &str) -> Result<String> {
        Ok(String::from_utf8(self.input(cmd, &[], 60).await?)?
            .trim()
            .into())
    }
    async fn checksum(&self, src: &str) -> Result<String> {
        let output = self.call(&format!("sha256sum {src}")).await?;
        let hash = output.split_whitespace().next().context("empty checksum")?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad remote hash"
        );
        Ok(hash.into())
    }
    async fn install(&self, path: &Path, dst: &str) -> Result<()> {
        self.input(
            &format!("set -eu; cat > {dst}; chmod 700 {dst}"),
            &fs::read(path)?,
            180,
        )
        .await?;
        ensure!(
            self.checksum(dst).await? == sha(path)?,
            "guest binary mismatch"
        );
        Ok(())
    }
    pub async fn pull(&self, src: &str, dst: &Path, expected: &str) -> Result<()> {
        ensure!(!dst.exists(), "duplicate local destination");
        let dir = dst.parent().context("invalid destination")?;
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        let status = timeout(
            Duration::from_secs(240),
            self.ssh()
                .await?
                .arg(self.dest())
                .arg(format!("cat {src}"))
                .stdout(tmp.reopen()?)
                .status(),
        )
        .await??;
        ensure!(status.success(), "download failed");
        tmp.as_file().sync_all()?;
        ensure!(sha(tmp.path())? == expected, "download checksum mismatch");
        tmp.persist_noclobber(dst)?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
    async fn agent(&self, role: &str) -> Result<Agent> {
        let mut p = self
            .ssh()
            .await?
            .arg(self.dest())
            .arg(format!(
                "cd crush && exec timeout 3150 target/release/crush-guest {role}"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(Agent {
            read: BufReader::new(p.stdout.take().context("agent stdout")?),
            write: p.stdin.take().context("agent stdin")?,
            _process: p,
        })
    }
    async fn mount(&self, path: &Path) -> Result<()> {
        let hash = sha(path)?;
        let command = format!(
            "set -eu; cat > bundle.tar.gz; echo '{hash}  bundle.tar.gz' | sha256sum --check; mkdir crush; tar -xzf bundle.tar.gz -C crush; mkdir -p crush/target/release crush/unslow/experiments/http/target/release"
        );
        self.input(&command, &fs::read(path)?, 180).await?;
        Ok(())
    }
}

impl Agent {
    pub async fn ask(&mut self, op: &str, arg: Value) -> Result<Value> {
        timeout(Duration::from_secs(181), async {
            let mut request = serde_json::to_vec(&json!({"op":op,"arg":arg}))?;
            request.push(b'\n');
            self.write.write_all(&request).await?;
            self.write.flush().await?;
            let mut line = String::new();
            ensure!(
                self.read.read_line(&mut line).await? > 0,
                "guest disconnected during {op}"
            );
            let mut v: Value = serde_json::from_str(&line)?;
            ensure!(v.get("ok").is_some(), "guest rejected {op}");
            Ok(v["ok"].take())
        })
        .await?
    }
}
impl<'a> Pair<'a> {
    pub async fn connect(client: &'a Client, hosts: &Value) -> Result<Self> {
        placement(hosts)?;
        #[cfg(unix)]
        let keys = tempfile::Builder::new().prefix("ct").tempdir_in("/tmp")?;
        #[cfg(not(unix))]
        let keys = tempfile::tempdir()?;
        let (driver, server) = tokio::try_join!(
            Remote::connect(client, &hosts["driver"], keys.path(), "driver"),
            Remote::connect(client, &hosts["server"], keys.path(), "server")
        )?;
        Ok(Self {
            driver,
            server,
            _keys: keys,
        })
    }
    pub async fn agents(&self) -> Result<(Agent, Agent)> {
        Ok(tokio::try_join!(
            self.driver.agent("driver"),
            self.server.agent("server")
        )?)
    }
    pub async fn prepare(&self, root: &Path, reuse: bool) -> Result<()> {
        let path = root.join("bundle.tar.gz");
        tokio::try_join!(self.driver.mount(&path), self.server.mount(&path))?;
        if reuse {
            let hashes = load(root.join("frozen.json"))?;
            ensure!(bundle::freeze(root)? == hashes, "input drift");
            self.driver
                .install(&root.join("driver-linux"), DRIVER)
                .await?;
            self.driver.install(&root.join("unslow-http"), HTTP).await?;
            // An older archive can provide both measured binaries. Build only
            // the control helper in a separate directory on the reserved guest.
            let helper = bundle::pack(&bundle::driver())?;
            self.driver.input(r#"set -eu; mkdir helper; tar -xzf - -C helper; cd helper; export PATH="$HOME/.cargo/bin:$PATH"; cargo +1.100.1 build --locked --release --bin crush-guest; cp target/release/crush-guest ../crush/target/release/"#,&helper,420).await?;
        } else {
            let log = self
                .driver
                .input(&format!("exec 2>&1\n{BUILD}"), &[], 480)
                .await?;
            atomic(&root.join("build.log"), &log, true)?;
            let driver = self.driver.checksum(DRIVER).await?;
            let server = self.driver.checksum(HTTP).await?;
            self.driver
                .pull(HTTP, &root.join("unslow-http"), &server)
                .await?;
            save(
                root.join("build.json"),
                &json!({"server_hash":server,"driver_hash":driver}),
            )?;
            self.freeze(root).await?;
        }
        self.server.install(&root.join("unslow-http"), HTTP).await?;
        let hash = self.driver.checksum(GUEST).await?;
        self.driver
            .pull(GUEST, &root.join("guest-linux"), &hash)
            .await?;
        self.server
            .install(&root.join("guest-linux"), GUEST)
            .await?;
        save(root.join("guest.json"), &json!({"sha256":hash}))
    }
    pub async fn freeze(&self, root: &Path) -> Result<()> {
        let binary = root.join("driver-linux");
        if !binary.exists() {
            self.driver
                .pull(
                    DRIVER,
                    &binary,
                    text(&load(root.join("build.json"))?["driver_hash"])?,
                )
                .await?;
        }
        save(root.join("frozen.json"), &bundle::freeze(root)?)
    }
}
pub async fn build_layer(client: &Client, root: &Path) -> Result<Value> {
    let d = client.verify(root, 420.).await?;
    let pair = Pair::connect(client, &d["hosts"]).await?;
    let source = bundle::pack(&bundle::driver())?;
    let cmd = r#"set -eu
mkdir crush-worker
tar -xzf - -C crush-worker
cd crush-worker
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add --toolchain 1.100.1 x86_64-unknown-linux-musl
cargo +1.100.1 build --locked --release --bin crush-driver --bin bootstrap --target x86_64-unknown-linux-musl"#;
    pair.driver.input(cmd, &source, 360).await?;
    for name in ["bootstrap", "crush-driver"] {
        let key = format!("crush-worker/target/x86_64-unknown-linux-musl/release/{name}");
        pair.driver
            .pull(&key, &root.join(name), &pair.driver.checksum(&key).await?)
            .await?;
    }
    crate::pool::package_layer(
        &root.join("crush-driver"),
        &root.join("bootstrap"),
        &root.join("driver.zip"),
    )
}
