//! Read-only Linux process observation. Directory descriptors stay open
//! through drain so that PID reuse cannot silently switch the sampled process.
use crate::measurement::{Identity, MAX_TASKS, Measurement, Process, Sample, Task};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Debug)]
struct Stat {
    user: u64,
    system: u64,
    threads: usize,
    start: u64,
}

impl Stat {
    fn parse(bytes: &[u8], pid: u32) -> Result<Self> {
        // The comm field is neither escaped nor necessarily UTF-8. Split
        // after its last ')' before counting fields starting at state (3).
        ensure!(
            bytes.starts_with(format!("{pid} (").as_bytes()),
            "unexpected task ID"
        );
        let pos = bytes
            .iter()
            .rposition(|b| *b == b')')
            .context("malformed comm")?;
        let mut fields = std::str::from_utf8(&bytes[pos + 1..])?.split_ascii_whitespace();
        ensure!(
            !matches!(fields.next(), None | Some("Z" | "X" | "x")),
            "dead task"
        );
        Ok(Self {
            user: fields.nth(10).context("missing utime")?.parse()?,
            system: fields.next().context("missing stime")?.parse()?,
            threads: fields.nth(4).context("missing thread count")?.parse()?,
            start: fields.nth(1).context("missing starttime")?.parse()?,
        })
    }
    fn read(root: &Path, id: u32) -> Result<Self> {
        Self::parse(&fs::read(root.join("stat"))?, id)
    }
}

fn status(bytes: &[u8], pid: u32, tid: u32, start: u64) -> Result<Task> {
    let mut tgid = None;
    let mut id = None;
    let mut cpus = None;
    let mut voluntary = None;
    let mut involuntary = None;
    for line in bytes.split(|b| *b == b'\n') {
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let value = || std::str::from_utf8(&line[colon + 1..]).map(str::trim);
        match &line[..colon] {
            b"Tgid" => tgid = Some(value()?.parse::<u32>()?),
            b"Pid" => id = Some(value()?.parse::<u32>()?),
            b"Cpus_allowed_list" => cpus = Some(value()?.to_owned()),
            b"voluntary_ctxt_switches" => voluntary = Some(value()?.parse()?),
            b"nonvoluntary_ctxt_switches" => involuntary = Some(value()?.parse()?),
            _ => {}
        }
    }
    ensure!(
        tgid == Some(pid) && id == Some(tid),
        "unexpected thread group"
    );
    Ok(Task {
        tid,
        start_ticks: start,
        cpus: cpus.context("missing CPU affinity")?,
        voluntary: voluntary.context("missing voluntary switch counter")?,
        involuntary: involuntary.context("missing involuntary switch counter")?,
    })
}

type FileKey = (u64, u64);
fn file_key(file: &File) -> Result<FileKey> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

struct Pinned {
    _dir: File,
    root: PathBuf,
    pid: u32,
    start: u64,
    key: FileKey,
    hash: String,
}

impl Pinned {
    fn sample(&self, wanted: &BTreeSet<u64>, remaining: &mut usize) -> Result<Process> {
        let root = &self.root;
        let stat = Stat::read(root, self.pid)?;
        ensure!(
            stat.start == self.start && stat.threads <= *remaining,
            "process changed or too many tasks"
        );
        let sockets = owned(root, wanted)?;
        let mut tasks = Vec::new();
        for entry in fs::read_dir(root.join("task"))? {
            let entry = entry?;
            let tid = entry.file_name().to_string_lossy().parse()?;
            let thread = entry.path();
            let before = Stat::read(&thread, tid)?;
            let task = status(
                &fs::read(thread.join("status"))?,
                self.pid,
                tid,
                before.start,
            )?;
            ensure!(
                Stat::read(&thread, tid)?.start == before.start,
                "thread restarted"
            );
            *remaining = remaining.checked_sub(1).context("too many tasks")?;
            tasks.push(task);
        }
        tasks.sort_unstable_by_key(|t| t.tid);
        let end = Stat::read(root, self.pid)?;
        ensure!(
            end.start == stat.start && tasks.len() == stat.threads && tasks.len() == end.threads,
            "thread group changed during sample"
        );
        ensure!(
            file_key(&File::open(root.join("exe"))?)? == self.key,
            "executable changed"
        );
        Ok(Process {
            identity: Identity {
                pid: self.pid,
                start_ticks: self.start,
                device: self.key.0,
                inode: self.key.1,
                sha256: self.hash.clone(),
            },
            sockets,
            user_ticks: end.user,
            system_ticks: end.system,
            tasks,
        })
    }
}

fn owned(root: &Path, wanted: &BTreeSet<u64>) -> Result<Vec<u64>> {
    let mut found = BTreeSet::new();
    for fd in fs::read_dir(root.join("fd"))? {
        let target = match fs::read_link(fd?.path()) {
            Ok(p) => p,
            // Unrelated descriptors may close between enumeration and readlink.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if let Some(id) = target
            .to_str()
            .and_then(|s| s.strip_prefix("socket:["))
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<u64>().ok())
            && wanted.contains(&id)
        {
            found.insert(id);
        }
    }
    Ok(found.into_iter().collect())
}

pub struct Monitor(Vec<Pinned>);
impl Monitor {
    pub fn open(spec: &Measurement) -> Result<Self> {
        spec.validate()?;
        let mut handles = Vec::new();
        let mut hashes = BTreeMap::new();
        for p in &spec.processes {
            let dir = File::open(format!("/proc/{}", p.pid))?;
            let root = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
            let start = Stat::read(&root, p.pid)?.start;
            let mut exe = File::open(root.join("exe")).context("read server executable")?;
            let key = file_key(&exe)?;
            // Prefork services can share a large binary across all workers.
            if let std::collections::btree_map::Entry::Vacant(entry) = hashes.entry(key) {
                let mut hash = Sha256::new();
                io::copy(&mut exe, &mut hash)?;
                entry.insert(format!("{:x}", hash.finalize()));
            }
            ensure!(hashes[&key] == p.sha256, "server executable hash mismatch");
            handles.push(Pinned {
                _dir: dir,
                root,
                pid: p.pid,
                start,
                key,
                hash: p.sha256.clone(),
            });
        }
        Ok(Self(handles))
    }
    pub fn sample(&self, inodes: impl IntoIterator<Item = u64>) -> Result<Sample> {
        let wanted = inodes.into_iter().collect::<BTreeSet<_>>();
        let mut remaining = MAX_TASKS;
        let processes = self
            .0
            .iter()
            .map(|p| p.sample(&wanted, &mut remaining))
            .collect::<Result<_>>()?;
        // SAFETY: sysconf takes only the system clock tick selector.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        ensure!(hz > 0, "invalid clock tick frequency");
        Ok(Sample {
            version: 1,
            hz: hz as u64,
            processes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_field_positions_and_unescaped_task_names() -> Result<()> {
        let line = b"41 (x) \xff\ny) S 4 5 6 7 8 9 10 11 12 13 14 15 -1 -1 18 19 20 21 22 23";
        let stat = Stat::parse(line, 41)?;
        assert_eq!(
            (stat.user, stat.system, stat.threads, stat.start),
            (14, 15, 20, 22)
        );
        assert!(Stat::parse(line, 1).is_err());
        assert!(Stat::parse(b"41 (name) Z", 41).is_err());
        let values=b"Name:\tfoo\xff\nTgid:\t41\nPid:\t42\nCpus_allowed_list:\t2-4,12\nvoluntary_ctxt_switches:\t46\nnonvoluntary_ctxt_switches:\t9\n";
        let task = status(values, 41, 42, 100)?;
        assert_eq!((task.voluntary, task.involuntary), (46, 9));
        assert_eq!(task.cpus, "2-4,12");
        assert!(status(values, 42, 42, 100).is_err());
        assert!(status(&values[..values.len() - 6], 41, 42, 100).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_procfs_pins_an_inert_child_until_exit() -> Result<()> {
        use std::{
            os::{fd::OwnedFd, unix::net::UnixStream},
            process::{Command, Stdio},
        };
        // The child holds one anonymous socket. No address, TCP or payload.
        let (input, control) = UnixStream::pair()?;
        let stdin = File::from(OwnedFd::from(input));
        let inode = stdin.metadata()?.ino();
        let mut child = Command::new("cat")
            .stdin(stdin)
            .stdout(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let mut spec = Measurement {
            version: 1,
            revision: "fixture".to_owned(),
            processes: vec![crate::measurement::Executable {
                pid,
                sha256: crate::host::sha(Path::new(&format!("/proc/{pid}/exe")))?,
            }],
        };
        let monitor = Monitor::open(&spec)?;
        let observed = monitor.sample([inode, inode + 1])?;
        assert_eq!(observed.processes[0].tasks[0].tid, pid);
        assert_eq!(observed.processes[0].sockets, [inode]);
        spec.processes[0].sha256 = "0".repeat(64);
        assert!(Monitor::open(&spec).is_err());
        drop(control);
        assert!(child.wait()?.success());
        assert!(monitor.sample([]).is_err());
        Ok(())
    }
}
