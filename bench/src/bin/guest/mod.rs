use crush_driver::{
    host,
    link::{self, Role},
};
mod process;

use anyhow::{Context, Result, bail, ensure};
use host::{Counters, Window, nic_delta, nic_stats};
use process::Process;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, Write},
    net::Ipv4Addr,
    path::PathBuf,
    process::Command,
};
use tokio::net::TcpListener;

const DRIVER: &str = "target/release/crush-driver";
const HTTP: &str = "unslow/experiments/http/target/release/unslow-http";
const WEB_PORT: u16 = 17831;
const PRICE_PORT: u16 = 17832;

pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let role = match args.as_slice() {
        [s] if s == "driver" => Role::Driver,
        [s] if s == "server" => Role::Server,
        _ => bail!("usage: crush-guest driver|server"),
    };
    ensure!(cfg!(target_os = "linux"), "crush-guest requires Linux");
    let mut host = host::identity()?;
    host["server_hash"] = json!(host::sha(std::path::Path::new(HTTP))?);
    let driver = std::path::Path::new(DRIVER);
    host["driver_hash"] = json!(driver.is_file().then(|| host::sha(driver)).transpose()?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(session(role, host, io::stdin().lock(), io::stdout().lock()))
}

#[derive(Deserialize)]
struct Request {
    op: String,
    #[serde(default)]
    arg: Value,
}

async fn session(
    role: Role,
    host: Value,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let mut trial: Option<Trial> = None;
    for line in input.split(b'\n') {
        let line = line?;
        let result: Result<Value> = async {
            let Request { op, arg } = serde_json::from_slice(&line)?;
            match op.as_str() {
                "hello" => Ok(host.clone()),
                "init" => {
                    trial = None;
                    let next = Trial::init(role, &host, arg)?;
                    let reply = json!({"ready": next.config.id});
                    trial = Some(next);
                    Ok(reply)
                }
                "abort" => {
                    trial = None;
                    Ok(json!({"aborted": true}))
                }
                "masks" if trial.is_none() => Ok(json!({})),
                _ => trial.as_mut().context("invalid phase")?.act(&op, arg).await,
            }
        }
        .await;
        let response = match result {
            Ok(value) => json!({"ok": value}),
            Err(err) => {
                trial = None;
                json!({"error": format!("{err:#}")})
            }
        };
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Layout {
    generator_cpus: u8,
    price_workers: u8,
}

#[derive(Deserialize)]
struct Config {
    id: String,
    own: Ipv4Addr,
    peer: Ipv4Addr,
    #[serde(default = "default_layout")]
    layout: Layout,
}

fn default_layout() -> Layout {
    Layout {
        generator_cpus: 12,
        price_workers: 4,
    }
}

impl Config {
    fn validate<'a>(&self, host: &'a Value) -> Result<&'a str> {
        ensure!(
            matches!(
                (self.layout.generator_cpus, self.layout.price_workers),
                (12, 4) | (8, 4) | (8, 8)
            ),
            "CPU layout"
        );
        ensure!(
            (1..=80).contains(&self.id.len())
                && self
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "trial ID"
        );
        let addrs = &host["addrs"];
        let dev = addrs[self.own.to_string()]
            .as_str()
            .context("own address")?;
        ensure!(
            self.peer.is_private() && addrs.get(self.peer.to_string()).is_none(),
            "local peer"
        );
        Ok(dev)
    }

    fn http_command(&self, role: Role, arg: &Value) -> Result<(Command, u16, bool)> {
        let price = role == Role::Driver;
        let (route, engine, workers, port, cpus) = if price {
            let n = self.layout.price_workers;
            (
                "prices",
                "tokio",
                u64::from(n),
                PRICE_PORT,
                format!("{}-15", 16 - n),
            )
        } else {
            (
                arg["route"]
                    .as_str()
                    .context("route")?
                    .trim_start_matches('/'),
                arg["engine"].as_str().context("runtime")?,
                arg["workers"].as_u64().context("workers")?,
                WEB_PORT,
                "0-15".to_owned(),
            )
        };
        ensure!(
            matches!(route, "prices" | "fork" | "quote" | "echo"),
            "route"
        );
        ensure!(matches!(engine, "tokio" | "unslow"), "runtime");
        let size = arg
            .get("bytes")
            .map_or(Some(0), Value::as_u64)
            .context("body size")?;
        ensure!(
            matches!(
                (route, size),
                ("echo", 8192 | 65536) | ("prices" | "fork" | "quote", 0)
            ),
            "body size"
        );
        let downstream = if matches!(route, "fork" | "quote") {
            PRICE_PORT
        } else {
            0
        };
        let client = if !price && arg.get("elastic") == Some(&Value::Bool(true)) {
            "vpc-lambda".to_owned()
        } else {
            self.peer.to_string()
        };
        let mut cmd = Command::new("taskset");
        cmd.args([
            "-c",
            &cpus,
            HTTP,
            engine,
            &workers.to_string(),
            "serve",
            route,
            &size.to_string(),
            &downstream.to_string(),
            "0",
            "0",
        ])
        .env("CRUSH_BIND", format!("{}:{port}", self.own))
        .env("CRUSH_PRICE_IP", self.peer.to_string())
        .env("CRUSH_PEER", client);
        Ok((cmd, port, engine == "unslow"))
    }

    fn driver_command(&self, path: &std::path::Path) -> Command {
        let mut cmd = Command::new("taskset");
        cmd.args([
            "-c",
            &format!("0-{}", self.layout.generator_cpus - 1),
            DRIVER,
            "measure",
        ])
        .arg(path.join("profile.json"))
        .arg(path.join("events.gz"))
        .arg(self.own.to_string())
        .arg(format!("{}:{WEB_PORT}", self.peer));
        cmd
    }
}

struct Trial {
    role: Role,
    config: Config,
    path: PathBuf,
    dev: String,
    initial: Counters,
    window: Option<Window>,
    listener: Option<TcpListener>,
    http: Option<Process>,
    driver: Option<Process>,
}

impl Trial {
    fn init(role: Role, host: &Value, arg: Value) -> Result<Self> {
        let explicit = arg.get("layout").is_some();
        let config: Config = serde_json::from_value(arg)?;
        let dev = config.validate(host)?.to_owned();
        if explicit && role == Role::Server {
            host::reserve_descriptors()?;
        }
        let path = PathBuf::from("runs").join(&config.id);
        if config.id != "link" {
            fs::create_dir_all("runs")?;
            fs::create_dir(&path)?;
        }
        let initial = nic_stats(&dev);
        Ok(Self {
            role,
            config,
            path,
            dev,
            initial,
            window: None,
            listener: None,
            http: None,
            driver: None,
        })
    }

    async fn act(&mut self, op: &str, arg: Value) -> Result<Value> {
        let cfg = &self.config;
        let link_only = cfg.id == "link" && self.http.is_none() && self.driver.is_none();
        match op {
            "listen" => {
                ensure!(self.role == Role::Server && link_only, "wrong role");
                self.listener = Some(link::listen(cfg.own, WEB_PORT)?);
                Ok(json!("ready"))
            }
            "calibrate" => {
                ensure!(link_only, "invalid phase");
                let rates = link::calibrate(
                    self.role,
                    cfg.own,
                    cfg.peer,
                    WEB_PORT,
                    self.listener.take(),
                    None,
                )
                .await?;
                Ok(json!({"mbps": rates, "ena": nic_delta(&self.initial, &nic_stats(&self.dev))}))
            }
            "serve" => {
                ensure!(cfg.id != "link" && self.http.is_none(), "invalid phase");
                let (cmd, port, owner) = cfg.http_command(self.role, &arg)?;
                let mut http = Process::spawn(cmd, self.path.join("http.err"))?;
                let result = http.read(None, 8)?;
                ensure!(
                    result["port"] == port && result["owner"] == owner,
                    "listener"
                );
                self.http = Some(http);
                Ok(result)
            }
            "warm" => {
                ensure!(self.role == Role::Driver, "wrong role");
                ensure!(cfg.id != "link" && self.driver.is_none(), "invalid phase");
                fs::write(self.path.join("profile.json"), serde_json::to_vec(&arg)?)?;
                let mut driver =
                    Process::spawn(cfg.driver_command(&self.path), self.path.join("driver.err"))?;
                let result = driver.read(None, 60)?;
                self.driver = Some(driver);
                Ok(result)
            }
            "masks" => {
                let mut masks = json!({});
                if let Some(http) = &mut self.http {
                    masks["http"] = json!(http.mask()?);
                }
                if let Some(driver) = &mut self.driver {
                    masks["driver"] = json!(driver.mask()?);
                }
                Ok(masks)
            }
            "start" => {
                let http = self.http.as_mut().context("missing http")?;
                self.window = Some(Window::start(&self.dev)?);
                http.read(Some("start"), 5)
            }
            "measure" => self
                .driver
                .as_mut()
                .context("missing driver")?
                .read(Some("start"), 160),
            "stop" => {
                let cost = self
                    .http
                    .as_mut()
                    .context("missing http")?
                    .read(Some("stop"), 5)?;
                let stats = self
                    .window
                    .take()
                    .context("missing start")?
                    .stop(&self.dev, &self.initial)?;
                Ok(json!({"cost": cost, "guest": stats}))
            }
            "close" => {
                self.driver
                    .as_mut()
                    .context("missing driver")?
                    .send("close")?;
                Ok(json!({"closing": true}))
            }
            "quit" => {
                let mut http = self.http.take().context("missing http")?;
                let counts = http.read(Some("quit"), 25)?;
                let peers = http.finish(false)?;
                ensure!(counts["connections"] == peers.len(), "connection totals");
                Ok(json!({"counts": counts, "peers": peers}))
            }
            "collect" => {
                let mut driver = self.driver.take().context("missing driver")?;
                let report = driver.read(None, 90)?;
                let diagnostics = driver.finish(true)?;
                let trace = self.path.join("events.gz");
                Ok(json!({"report": report, "diagnostics": diagnostics,
                    "sha256": host::sha(&trace)?, "bytes": trace.metadata()?.len()}))
            }
            _ => bail!("unknown operation {op}"),
        }
    }
}

#[cfg(test)]
mod tests;
