use super::host::affinity;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

pub struct Process {
    child: Child,
    output: BufReader<ChildStdout>,
    err: PathBuf,
}

impl Drop for Process {
    fn drop(&mut self) {
        // Covers RPC errors, abort, reinitialization, and session EOF.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Process {
    pub fn spawn(mut cmd: Command, err: PathBuf) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create_new(&err)?)
            .spawn()?;
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self { child, output, err })
    }

    pub fn mask(&mut self) -> Result<Vec<usize>> {
        let mut mask = None;
        for entry in fs::read_dir(format!("/proc/{}/task", self.child.id()))? {
            let tid = entry?.file_name().to_string_lossy().parse()?;
            let current = affinity(tid)?;
            ensure!(
                mask.get_or_insert_with(|| current.clone()) == &current,
                "inconsistent CPU affinities"
            );
        }
        ensure!(
            self.child.try_wait()?.is_none(),
            "inconsistent CPU affinities"
        );
        mask.context("inconsistent CPU affinities")
    }

    pub fn send(&mut self, word: &str) -> Result<()> {
        writeln!(self.child.stdin.as_mut().context("child stdin")?, "{word}")?;
        Ok(())
    }

    pub fn read(&mut self, word: Option<&str>, seconds: u64) -> Result<Value> {
        if let Some(word) = word {
            self.send(word)?;
        }
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut line = Vec::new();
        loop {
            // Poll only when the reader has no buffered bytes. A partial line
            // must not let a stalled child escape the deadline.
            if self.output.buffer().is_empty() {
                let mut fd = libc::pollfd {
                    fd: self.output.get_ref().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let left = deadline.saturating_duration_since(Instant::now());
                ensure!(!left.is_zero(), "child timed out");
                // SAFETY: fd is one valid pollfd borrowing the live stdout pipe.
                let n = unsafe { libc::poll(&mut fd, 1, left.as_millis().max(1) as i32) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e.into());
                }
                ensure!(n > 0, "child timed out");
            }
            let bytes = self.output.fill_buf()?;
            if bytes.is_empty() {
                let stderr = fs::read_to_string(&self.err)?;
                let start = stderr.char_indices().rev().nth(1499).map_or(0, |(i, _)| i);
                bail!("process stopped: {}", &stderr[start..]);
            }
            let newline = bytes.iter().position(|&b| b == b'\n');
            let len = newline.map_or(bytes.len(), |i| i + 1);
            line.extend_from_slice(&bytes[..len]);
            self.output.consume(len);
            if newline.is_some() {
                return Ok(serde_json::from_slice(&line)?);
            }
        }
    }

    pub fn finish(mut self, driver: bool) -> Result<Vec<String>> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "child exit");
                break;
            }
            ensure!(Instant::now() < deadline, "child timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        diagnostics(&fs::read_to_string(&self.err)?, driver)
    }
}

fn driver_failure(line: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    line.strip_prefix("lane ")
        .and_then(|s| s.split_once(" request "))
        .is_some_and(|(lane, rest)| {
            digits(lane)
                && rest
                    .split_once(" failed: ")
                    .is_some_and(|(id, _)| digits(id))
        })
}

fn diagnostics(stderr: &str, driver: bool) -> Result<Vec<String>> {
    if driver && stderr.lines().all(driver_failure) {
        return Ok(stderr.lines().map(str::to_owned).collect());
    }
    let lines: Vec<_> = stderr.lines().collect();
    ensure!(
        lines.iter().all(|s| s.starts_with("PEER ")),
        "unexpected child stderr {:?}",
        &lines[lines.len().saturating_sub(3)..]
    );
    Ok(lines.iter().map(|s| s[5..].to_owned()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_child_diagnostics() {
        let failures = "lane 1 request 123 failed: error";
        assert_eq!(diagnostics(failures, true).unwrap(), [failures]);
        assert!(diagnostics(failures, false).is_err());
        assert!(diagnostics("lane x request 123 failed: error", true).is_err());
        assert!(diagnostics("PEER a\nunexpected", false).is_err());
        assert_eq!(diagnostics("PEER a\nPEER b\n", false).unwrap(), ["a", "b"]);
    }

    #[test]
    fn child_lines_and_partial_line_deadline() -> Result<()> {
        let err = PathBuf::from(format!("guest-{}.err", std::process::id()));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"read word && printf '"%s"\n42\n{' "$word" && read wait"#,
        ]);
        {
            let mut p = Process::spawn(cmd, err.clone())?;
            assert_eq!(p.read(Some("start"), 2)?, "start");
            assert_eq!(p.read(None, 2)?, 42);
            assert_eq!(p.read(None, 1).unwrap_err().to_string(), "child timed out");
        }
        fs::remove_file(err)?;
        Ok(())
    }
}
