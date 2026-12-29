use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

pub fn sha(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(target_os = "linux")]
pub fn affinity(tid: libc::pid_t) -> Result<Vec<usize>> {
    // SAFETY: mask is a zero-initialized CPU bitset of the indicated size.
    unsafe {
        let mut mask: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(tid, size_of_val(&mask), &mut mask) != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok((0..libc::CPU_SETSIZE as usize)
            .filter(|&i| libc::CPU_ISSET(i, &mask))
            .collect())
    }
}

#[cfg(not(target_os = "linux"))]
pub fn affinity(_: libc::pid_t) -> Result<Vec<usize>> {
    anyhow::bail!("crush-guest requires Linux")
}

pub fn identity() -> Result<Value> {
    let output = Command::new("ip")
        .args(["-j", "-4", "addr", "show", "scope", "global"])
        .output()?;
    ensure!(output.status.success(), "ip addr failed");
    let mut addrs = BTreeMap::new();
    let devices: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    for dev in &devices {
        let name = dev["ifname"].as_str().context("interface name")?;
        for addr in dev["addr_info"].as_array().context("address info")? {
            addrs.insert(addr["local"].as_str().context("local address")?, name);
        }
    }
    Ok(json!({
        "cpu": affinity(0)?,
        "boot": fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
        "instance": machine_id()?.trim(),
        "addrs": addrs,
        "kernel": fs::read_to_string("/proc/sys/kernel/osrelease")?.trim(),
    }))
}

fn raise_soft_limit(limit: &mut libc::rlimit) -> Result<bool> {
    if limit.rlim_cur >= 2048 {
        return Ok(false);
    }
    ensure!(limit.rlim_max >= 2048, "insufficient descriptor limit");
    limit.rlim_cur = 2048;
    Ok(true)
}

pub fn reserve_descriptors() -> Result<()> {
    // SAFETY: getrlimit fills a valid rlimit and we preserve its hard limit.
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0
            || (raise_soft_limit(&mut limit)? && libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0)
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub type Counters = BTreeMap<String, i64>;

fn parse_stats(stats: &str) -> Counters {
    stats
        .lines()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once(':')?;
            (key.ends_with("_allowance_exceeded")
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .then_some((key.to_owned(), value.trim().parse().ok()?))
        })
        .collect()
}

pub fn nic_stats(dev: &str) -> Counters {
    match Command::new("ethtool")
        .args(["-S", dev])
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {
            parse_stats(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Counters::new(),
    }
}

pub fn nic_delta(before: &Counters, after: &Counters) -> Counters {
    before
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), after.get(k)? - v)))
        .collect()
}

struct Snapshot {
    time: Instant,
    ticks: [i64; 8],
    rx: i64,
    tx: i64,
}

impl Snapshot {
    fn read(dev: &str) -> Result<Self> {
        let stat = fs::read_to_string("/proc/stat")?;
        let mut fields = stat
            .lines()
            .next()
            .context("CPU counters")?
            .split_whitespace();
        ensure!(fields.next() == Some("cpu"), "CPU counters");
        let mut ticks = [0; 8];
        for tick in &mut ticks {
            *tick = fields.next().context("CPU ticks")?.parse()?;
        }
        let dir = Path::new("/sys/class/net").join(dev).join("statistics");
        let rx = fs::read_to_string(dir.join("rx_bytes"))?.trim().parse()?;
        let tx = fs::read_to_string(dir.join("tx_bytes"))?.trim().parse()?;
        Ok(Self {
            time: Instant::now(),
            ticks,
            rx,
            tx,
        })
    }
}

pub struct Window {
    warmed: Counters,
    before: Snapshot,
}

impl Window {
    pub fn start(dev: &str) -> Result<Self> {
        Ok(Self {
            warmed: nic_stats(dev),
            before: Snapshot::read(dev)?,
        })
    }

    pub fn stop(self, dev: &str, initial: &Counters) -> Result<Value> {
        let end = Snapshot::read(dev)?;
        let counters = nic_stats(dev);
        // SAFETY: sysconf takes only a constant selector.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        self.delta(end, initial, &counters, hz)
    }

    fn delta(
        self,
        end: Snapshot,
        initial: &Counters,
        counters: &Counters,
        hz: libc::c_long,
    ) -> Result<Value> {
        let before = self.before;
        let ticks: [i64; 8] = std::array::from_fn(|i| end.ticks[i] - before.ticks[i]);
        let total: i64 = ticks.iter().sum();
        let seconds = end.time.duration_since(before.time).as_secs_f64();
        ensure!(seconds > 0.0 && total > 0 && hz > 0, "guest counter window");
        let busy = ticks[0] + ticks[1] + ticks[2] + ticks[5] + ticks[6];
        Ok(json!({
            "seconds": seconds,
            "clock_ticks_per_second":hz,
            "rx_bytes":end.rx-before.rx,"tx_bytes":end.tx-before.tx,
            "busy_cores": busy as f64 / hz as f64 / seconds,
            "steal_pct": 100.0 * ticks[7] as f64 / total as f64,
            "ticks": ticks,
            "rx_mbps": (end.rx - before.rx) as f64 * 8.0 / seconds / 1e6,
            "tx_mbps": (end.tx - before.tx) as f64 * 8.0 / seconds / 1e6,
            "ena": nic_delta(initial, counters),
            "ena_warm": nic_delta(initial, &self.warmed),
            "ena_measured": nic_delta(&self.warmed, counters),
        }))
    }
}

fn machine_id() -> Result<String> {
    match fs::read_to_string("/var/lib/cloud/data/instance-id") {
        Ok(id) => Ok(id),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Ok(fs::read_to_string("/etc/machine-id")?)
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn descriptor_reserve_preserves_hard_limit() {
        for hard in [4096, libc::RLIM_INFINITY] {
            let mut limit = libc::rlimit {
                rlim_cur: 1024,
                rlim_max: hard,
            };
            assert!(raise_soft_limit(&mut limit).unwrap());
            assert_eq!((limit.rlim_cur, limit.rlim_max), (2048, hard));
            limit.rlim_cur = 4096;
            assert!(!raise_soft_limit(&mut limit).unwrap());
            assert_eq!(limit.rlim_cur, 4096);
        }
        let mut low = libc::rlimit {
            rlim_cur: 1024,
            rlim_max: 1024,
        };
        assert!(raise_soft_limit(&mut low).is_err());
    }

    #[test]
    fn cpu_byte_rates_and_split_allowances() -> Result<()> {
        let initial = parse_stats(
            "NIC statistics:\n bw_in_allowance_exceeded: 4\n rx: 123\n other_allowance_exceeded: 2",
        );
        let warmed = parse_stats("bw_in_allowance_exceeded: 9");
        let end = parse_stats("bw_in_allowance_exceeded: 10\n rx: 999");
        let now = Instant::now();
        let window = Window {
            warmed,
            before: Snapshot {
                time: now,
                ticks: [10; 8],
                rx: 50,
                tx: 0,
            },
        };
        let after = Snapshot {
            time: now + Duration::from_secs(2),
            ticks: [110, 30, 60, 160, 40, 20, 30, 30],
            rx: 1_000_050,
            tx: 2_000_000,
        };
        let stats = window.delta(after, &initial, &end, 100)?;
        assert_eq!(stats["busy_cores"], 1.0);
        assert_eq!(stats["steal_pct"], 5.0);
        assert_eq!(stats["rx_mbps"], 4.0);
        assert_eq!(stats["tx_mbps"], 8.0);
        assert_eq!(stats["ena"], json!({"bw_in_allowance_exceeded":6}));
        assert_eq!(stats["ena_warm"], json!({"bw_in_allowance_exceeded":5}));
        assert_eq!(stats["ena_measured"], json!({"bw_in_allowance_exceeded":1}));
        Ok(())
    }
}
