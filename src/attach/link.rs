//! Optional, separately authorized bandwidth calibration. Only the calibrate
//! CLI can request a probe. HTTP trials consume the proof without rerunning it.
use super::*;
use crate::measurement::{PROBE_SECONDS, Probe};
use std::process::Stdio;

#[derive(clap::Args)]
pub struct Calibrate {
    #[arg(long)]
    generator: PathBuf,
    #[arg(long)]
    target: PathBuf,
    /// Dedicated private probe port on the target, distinct from its HTTP port.
    #[arg(long)]
    port: u16,
    /// Fresh private directory for link.json.
    #[arg(long, required_unless_present = "dry_run")]
    out: Option<PathBuf>,
    /// Check placement descriptors and report the payload size without sending traffic.
    #[arg(long)]
    dry_run: bool,
}

const PROBE_TIMEOUT: u64 = 120;
const PAYLOAD: u64 = 2 * (16 + 3 * 512) * 256 * 1024;

fn binding(pair: &Pair) -> String {
    digest(&json!([pair.generator, pair.target.host, pair.target.port]))
}

fn preflight(pair: &Pair, port: u16, at: u64) -> Result<u64> {
    let until = pair.limit(at)?;
    ensure!(
        port >= 1024 && port != pair.target.port,
        "use a dedicated non-system port"
    );
    ensure!(
        until.saturating_sub(at) > PROBE_TIMEOUT * 1000,
        "insufficient reservation for calibration"
    );
    Ok(until)
}

impl Calibrate {
    pub async fn run(self) -> Result<Value> {
        let pair = Pair::read(&self.generator, &self.target, None)?;
        preflight(&pair, self.port, clock()?)?;
        if self.dry_run {
            return Ok(json!({"connected":false,"calibration_payload_bytes":PAYLOAD}));
        }
        let out = self.out.context("missing calibration output directory")?;
        fresh(&out)?;
        let _lock = claim(&out)?;
        let generator =
            Channel::connect(&pair.generator.ssh, "crush-driver attach", Stdio::inherit())?;
        let target = Channel::connect(&pair.target.host.ssh, "crush-observer", Stdio::inherit())?;
        let proof = calibrate(&pair, self.port, generator, target, clock).await?;
        let rates = verify(&pair, &proof, clock()?, None)?;
        save(out.join("link.json"), &proof)?;
        Ok(
            json!({"calibration_payload_bytes":PAYLOAD,"to_target_mbps":rates.forward,"to_generator_mbps":rates.reverse}),
        )
    }
}

pub(super) async fn calibrate(
    pair: &Pair,
    port: u16,
    mut generator: Channel,
    mut target: Channel,
    now: impl Fn() -> Result<u64>,
) -> Result<Value> {
    let start = Instant::now();
    let wall = now()?;
    let until = preflight(pair, port, wall)?;
    let mut budget = Budget {
        now,
        wall,
        last: wall,
        start,
        until,
    };
    let hello = json!({"schema":2,"source":pair.generator.ip,"target":pair.address(),
        "calibration_port":port,"run":uuid::Uuid::new_v4().to_string(),"until_ms":until});
    timeout(Duration::from_secs(PROBE_TIMEOUT), async {
        let (g, t) = tokio::try_join!(generator.request(&hello, 30), target.request(&hello, 30))?;
        let mut proof = json!({
            "version":1, "binding":binding(pair), "hello":hello,
            "generator":g, "target":t, "entered_ms":wall
        });
        evidence::identities(pair, &proof)?;
        let listening = target.command("listen", 10).await?;
        ensure!(
            listening == json!({"stage":"listening","port":port}),
            "probe listener mismatch"
        );
        let started = budget.mark(PROBE_SECONDS * 1000)?;
        let command = json!(Probe::starting(started)?);
        proof["started_ms"] = json!(started);
        let (g, t) = tokio::try_join!(
            generator.request(&command, PROBE_SECONDS),
            target.request(&command, PROBE_SECONDS)
        )?;
        proof["received_ms"] = json!(budget.mark(0)?);
        tokio::try_join!(generator.finish(), target.finish())?;
        proof["samples"] = json!({"generator":g,"target":t});
        proof["finished_ms"] = json!(budget.mark(0)?);
        Ok(proof)
    })
    .await
    .context("link calibration timed out")?
}

pub(super) struct Rates {
    forward: f64,
    reverse: f64,
    counters_complete: bool,
}

// Report an absent or partial device counter set as unknown, never zero.
fn allowances(map: &Value) -> Result<Option<bool>> {
    let counters = map.as_object().context("invalid NIC counters")?;
    let mut clean = true;
    for v in counters.values() {
        clean &= uint(v)? == 0;
    }
    let full = ["bw_in", "bw_out", "pps", "conntrack", "linklocal"]
        .iter()
        .all(|key| counters.contains_key(&format!("{key}_allowance_exceeded")));
    Ok((full || !clean).then_some(clean))
}

pub(super) fn verify(pair: &Pair, proof: &Value, at: u64, trial: Option<&Value>) -> Result<Rates> {
    let h = &proof["hello"];
    let entered = uint(&proof["entered_ms"])?;
    let until = preflight(pair, uint(&h["calibration_port"])?.try_into()?, entered)?;
    let started = uint(&proof["started_ms"])?;
    let received = uint(&proof["received_ms"])?;
    let probe = Probe::starting(started)?;
    probe.remaining_ms(started, until)?;
    let finished = uint(&proof["finished_ms"])?;
    ensure!(
        proof["version"] == 1
            && proof["binding"] == binding(pair)
            && h["schema"] == 2
            && h["until_ms"] == until
            && entered <= started
            && started < received
            && received <= probe.probe_until_ms
            && received <= finished
            && finished <= at
            && finished < until
            && finished - entered <= (PROBE_TIMEOUT + 2) * 1000,
        "link evidence outside its allocation or measurement window"
    );
    evidence::identities(pair, proof)?;
    let mut floor = [f64::INFINITY; 2];
    let mut counters_complete = true;
    for role in ["generator", "target"] {
        if let Some(r) = trial {
            ensure!(
                r[role]["host"] == proof[role]["host"] && r["hello"]["run"] != h["run"],
                "link calibration from another guest, boot or binary"
            );
        }
        let sample = &proof["samples"][role];
        let nic = allowances(&sample["ena"])?;
        counters_complete &= nic.is_some();
        ensure!(
            sample["stage"] == "calibrated"
                && sample["run"] == h["run"]
                && sample["probe_until_ms"] == probe.probe_until_ms
                && nic != Some(false),
            "incomplete or throttled calibration"
        );
        for (i, direction) in ["driver", "server"].iter().enumerate() {
            let samples = list(&sample["mbps"][direction])?;
            ensure!(samples.len() == 3, "missing link samples");
            for v in samples {
                let rate = num(v)?;
                ensure!(rate > 0. && rate <= 10_000_000., "invalid link speed");
                floor[i] = floor[i].min(rate);
            }
        }
    }
    Ok(Rates {
        forward: floor[0],
        reverse: floor[1],
        counters_complete,
    })
}

fn guest_cpu(m: &Value) -> Result<f64> {
    let ticks = list(&m["ticks"])?
        .iter()
        .map(|v| uint(v).map(|n| n as f64))
        .collect::<Result<Vec<_>>>()?;
    ensure!(ticks.len() == 8, "invalid CPU ticks");
    let total = ticks.iter().sum::<f64>();
    let hz = uint(&m["clock_ticks_per_second"])?;
    let seconds = num(&m["seconds"])?;
    ensure!(
        total > 0. && (1..=1_000_000).contains(&hz) && seconds > 0.,
        "missing CPU observations"
    );
    let busy = ticks[0] + ticks[1] + ticks[2] + ticks[5] + ticks[6];
    for (key, value) in [
        ("busy_cores", busy / hz as f64 / seconds),
        ("steal_pct", 100. * ticks[7] / total),
        ("rx_mbps", uint(&m["rx_bytes"])? as f64 * 8. / seconds / 1e6),
        ("tx_mbps", uint(&m["tx_bytes"])? as f64 * 8. / seconds / 1e6),
    ] {
        ensure!(
            (num(&m[key])? - value).abs() <= value.max(1.) * 1e-10,
            "inconsistent guest counter: {key}"
        );
    }
    Ok(busy / total)
}

pub(super) fn headroom(pair: &Pair, p: &Plan, r: &Value, out: &Value) -> Result<Value> {
    let g = &r["drained"]["metrics"];
    let t = &r["end"]["metrics"];
    let g_cpu = guest_cpu(g)?;
    let t_cpu = guest_cpu(t)?;
    let validated = uint(&out["summary"]["total"]["validated_bytes"])?;
    ensure!(
        uint(&g["rx_bytes"])? >= validated && uint(&t["tx_bytes"])? >= validated,
        "guest byte counters do not cover validated responses"
    );
    let active_threads =
        p.workers.min(p.lanes) + usize::from(p.mode != crate::plan::Mode::Capacity);
    let cpus = uint(&out["assigned_generator_cpus"])? as usize;
    // The top-level generator_cpu_fraction describes the full interval
    // through drain. For headroom charge *all* work to the load window:
    // waiting for a final response cannot make a busy pacer look idle.
    let cost = &r["drained"];
    let cpu_us = uint(&cost["user_us"])? as f64 + uint(&cost["sys_us"])? as f64;
    let generator = cpu_us / (1e6 * p.seconds as f64 * cpus.min(active_threads) as f64);
    let host_scale = num(&g["seconds"])? / p.seconds as f64;
    let generator_ok =
        generator < 0.8 && g_cpu * host_scale < 0.8 && num(&g["steal_pct"])? * host_scale < 1.;
    let bytes = |m: &Value, key: &str| -> Result<f64> {
        Ok(uint(&m[key])? as f64 * 8. / 1e6 / p.seconds as f64)
    };
    // Account for all guest bytes, including protocol overhead, drain and
    // unrelated load, over the nominal window. This avoids diluting saturation
    // when the observer or the last few replies take longer than expected.
    let forward = bytes(g, "tx_bytes")?.max(bytes(t, "rx_bytes")?);
    let reverse = bytes(g, "rx_bytes")?.max(bytes(t, "tx_bytes")?);
    // Both guests carry the same combined load. The smallest known budget
    // can rule out headroom even when the other budget is unknown.
    let budgets = [
        pair.generator.sustained_mbps,
        pair.target.host.sustained_mbps,
    ];
    let declared = budgets.into_iter().flatten().min().map(|v| v as f64);
    let rates = pair
        .link
        .as_ref()
        .map(|proof| verify(pair, proof, uint(&r["entered_ms"])?, Some(r)))
        .transpose()?;
    let measured = rates
        .as_ref()
        .map(|rates| (forward / rates.forward).max(reverse / rates.reverse));
    let sustained = declared.map(|budget| (forward + reverse) / budget);
    let g_nic = allowances(&g["ena_measured"])?;
    let t_nic = allowances(&t["ena_measured"])?;
    let network = if g_nic == Some(false)
        || t_nic == Some(false)
        || measured.is_some_and(|v| v >= 0.5)
        || sustained.is_some_and(|v| v >= 0.5)
    {
        Some(false)
    } else if forward > 0.
        && reverse > 0.
        && g_nic == Some(true)
        && t_nic == Some(true)
        && rates.as_ref().is_some_and(|r| r.counters_complete)
        && budgets.iter().all(Option::is_some)
    {
        Some(true)
    } else {
        None
    };
    Ok(json!({
        "generator_cpu_ok":generator_ok,"generator_active_fraction":generator,
        "generator_host_load_fraction":g_cpu * host_scale,
        "generator_load_steal_pct":num(&g["steal_pct"])? * host_scale,
        "generator_host_fraction":g_cpu,"target_host_fraction":t_cpu,
        "target_steal_pct":t["steal_pct"],"generator_steal_pct":g["steal_pct"],
        "generator_allowances_ok":g_nic,"target_allowances_ok":t_nic,
        "to_target_mbps":forward,"to_generator_mbps":reverse,
        "probe_to_target_mbps":rates.as_ref().map(|x|x.forward),
        "probe_to_generator_mbps":rates.as_ref().map(|x|x.reverse),
        "probe_counters_complete":rates.as_ref().map(|x|x.counters_complete),
        "sustained_budget_mbps":declared, "sustained_fraction":sustained,
        "sustained_budgets_complete":budgets.iter().all(Option::is_some),
        "probe_fraction":measured,"network_ok":network
    }))
}
