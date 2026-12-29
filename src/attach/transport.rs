use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

pub(super) struct Channel {
    child: Option<Child>,
    input: Box<dyn AsyncWrite + Send + Unpin>,
    output: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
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
        }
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
                .take(1 << 20)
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
