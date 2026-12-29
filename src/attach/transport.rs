use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

const CONTROL_LIMIT: u64 = 1 << 20;
// Sparse CPU lists can take several KiB per task across 2,048 threads.
// Allow the same bounded size as the agents' input only on a measured
// observer channel. The reader allocates as bytes arrive.
const PROCESS_LIMIT: u64 = 16 << 20;

pub(super) struct Channel {
    child: Option<Child>,
    input: Box<dyn AsyncWrite + Send + Unpin>,
    output: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    reply_limit: u64,
}

impl Channel {
    fn new(
        child: Option<Child>,
        input: impl AsyncWrite + Send + Unpin + 'static,
        output: impl AsyncRead + Send + Unpin + 'static,
    ) -> Self {
        Self {
            child,
            input: Box::new(input),
            output: BufReader::with_capacity(128 * 1024, Box::new(output)),
            reply_limit: CONTROL_LIMIT,
        }
    }
    pub(super) fn expect_process_samples(&mut self) {
        self.reply_limit = PROCESS_LIMIT;
    }
    pub(super) fn connect(alias: &str, command: &'static str, diagnostics: Stdio) -> Result<Self> {
        // Only fixed commands on previously authenticated SSH aliases. All
        // experiment input is data on stdin, never a remote shell argument.
        let mut child = Command::new("ssh")
            .args([
                "-T",
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oClearAllForwardings=yes",
                "-oForwardAgent=no",
                "-oControlMaster=no",
                "-oControlPath=none",
                "-oConnectTimeout=15",
                "--",
                alias,
                command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(diagnostics)
            .kill_on_drop(true)
            .spawn()
            .context("start SSH")?;
        let input = child.stdin.take().context("SSH stdin")?;
        let output = child.stdout.take().context("SSH stdout")?;
        Ok(Self::new(Some(child), input, output))
    }
    #[cfg(test)]
    pub(super) fn simulated(stream: tokio::io::DuplexStream) -> Self {
        let (output, input) = tokio::io::split(stream);
        Self::new(None, input, output)
    }
    pub(super) async fn request(&mut self, msg: &Value, seconds: u64) -> Result<Value> {
        self.command(&serde_json::to_string(msg)?, seconds).await
    }
    pub(super) async fn command(&mut self, line: &str, seconds: u64) -> Result<Value> {
        timeout(Duration::from_secs(seconds), async {
            self.input.write_all(line.as_bytes()).await?;
            self.input.write_all(b"\n").await?;
            self.input.flush().await?;
            let mut response = Vec::new();
            (&mut self.output)
                .take(self.reply_limit)
                .read_until(b'\n', &mut response)
                .await?;
            ensure!(
                response.last() == Some(&b'\n'),
                "missing or oversized endpoint reply"
            );
            Ok(serde_json::from_slice(&response)?)
        })
        .await
        .context("endpoint timed out")?
    }
    pub(super) async fn checkpoint(&mut self, root: &Path, limit: u64) -> Result<String> {
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        let mut sha = Sha256::new();
        self.input.write_all(b"close\n").await?;
        self.input.flush().await?;
        // One bounded buffer, regardless of number of arrivals. Preserve
        // buffered binary bytes that follow the JSON drain line.
        let mut buf = vec![0; 128 * 1024];
        let mut size = 0;
        loop {
            let n = self.output.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            size += n as u64;
            ensure!(size <= limit, "oversized trace");
            file.write_all(&buf[..n])?;
            sha.update(&buf[..n]);
        }
        self.finish().await?;
        ensure!(size > 0, "empty trace");
        file.as_file().sync_all()?;
        file.persist_noclobber(root.join("events.gz"))?;
        Ok(format!("{:x}", sha.finalize()))
    }
    pub(super) async fn finish(&mut self) -> Result<()> {
        timeout(Duration::from_secs(15), async {
            self.input.shutdown().await?;
            ensure!(
                self.output.read(&mut [0u8]).await? == 0,
                "unexpected endpoint output"
            );
            if let Some(mut child) = self.child.take() {
                ensure!(
                    child.wait().await?.success(),
                    "endpoint exited unsuccessfully"
                );
            }
            Ok(())
        })
        .await
        .context("endpoint failed to exit")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn oversized_control_lines_fail_before_eof() {
        for (measured, limit) in [(false, CONTROL_LIMIT), (true, PROCESS_LIMIT)] {
            let (client, mut peer) = tokio::io::duplex(64 * 1024);
            let mut channel = Channel::simulated(client);
            if measured {
                channel.expect_process_samples();
            }
            let write = async {
                let mut cmd = [0; 6];
                peer.read_exact(&mut cmd).await.unwrap();
                assert_eq!(&cmd, b"begin\n");
                let block = [b' '; 8192];
                for _ in 0..limit / block.len() as u64 {
                    peer.write_all(&block).await.unwrap();
                }
                // Keep the peer open. Reaching the bound must be enough.
            };
            let (result, ()) = tokio::join!(channel.command("begin", 15), write);
            assert_eq!(
                result.unwrap_err().to_string(),
                "missing or oversized endpoint reply"
            );
        }
    }
}
