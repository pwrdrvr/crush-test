//! Bidirectional calibration on one source-bound private connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Driver,
    Server,
}
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
    time::timeout,
};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub fn listen(own: Ipv4Addr, port: u16) -> Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind((own, port).into())?;
    Ok(socket.listen(1)?)
}

pub async fn calibrate(
    role: Role,
    own: Ipv4Addr,
    peer: Ipv4Addr,
    port: u16,
    listener: Option<TcpListener>,
    run: Option<&str>,
) -> Result<Value> {
    let mut stream = match role {
        Role::Server => {
            let listener = listener.context("missing listener")?;
            timeout(Duration::from_secs(15), listener.accept())
                .await??
                .0
        }
        Role::Driver => {
            let socket = TcpSocket::new_v4()?;
            socket.bind((own, 0).into())?;
            timeout(IO_TIMEOUT, socket.connect((peer, port).into())).await??
        }
    };
    ensure!(
        stream.peer_addr()?.ip() == IpAddr::V4(peer)
            && stream.local_addr()?.ip() == IpAddr::V4(own),
        "wrong calibration peer"
    );
    stream.set_nodelay(true)?;
    if let Some(run) = run {
        timeout(IO_TIMEOUT, identify(&mut stream, run)).await??;
    }
    probe(&mut stream, role, [16, 512, 512, 512]).await
}

async fn identify(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), run: &str) -> Result<()> {
    ensure!(run.len() == 36, "invalid calibration ID");
    stream.write_all(run.as_bytes()).await?;
    let mut received = [0; 36];
    stream.read_exact(&mut received).await?;
    ensure!(received == run.as_bytes(), "wrong calibration peer session");
    Ok(())
}

#[cfg(unix)]
async fn within_probe<T>(
    deadline: tokio::time::Instant,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = tokio::time::timeout_at(deadline, work)
        .await
        .context("whole calibration probe timed out")??;
    ensure!(tokio::time::Instant::now() <= deadline, "late calibration");
    Ok(result)
}

#[cfg(unix)]
pub fn attached(session: &crate::attach::Session, role: Role, port: u16) -> Result<()> {
    use crate::{
        attach::{barrier, read, send},
        host::{nic_delta, nic_stats},
        measurement::Probe,
    };
    use std::time::{SystemTime, UNIX_EPOCH};
    let hello = &session.hello;
    let target = *hello.target.ip();
    let (own, peer) = match role {
        Role::Server => (target, hello.source),
        Role::Driver => (hello.source, target),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = if role == Role::Server {
            barrier("listen")?;
            let listener = listen(own, port)?;
            send(json!({"stage":"listening","port":port}))?;
            Some(listener)
        } else {
            None
        };
        let probe: Probe = read()?;
        let base = tokio::time::Instant::now();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        let remaining = probe.remaining_ms(now, hello.until_ms)?;
        ensure!(remaining >= 1_000, "insufficient time for calibration");
        let deadline = base + Duration::from_millis(remaining);
        // SAFETY: this single-use agent owns its alarm. Round down to
        // bound synchronous NIC reads and blocked stdio after disconnect.
        unsafe {
            libc::alarm((remaining / 1_000) as u32);
        }
        let (rates, ena) = within_probe(deadline, async {
            let initial = nic_stats(&session.device);
            let rates = calibrate(role, own, peer, port, listener, Some(&hello.run)).await?;
            let end = nic_stats(&session.device);
            ensure!(initial.keys().eq(end.keys()), "NIC counters changed");
            Ok((rates, nic_delta(&initial, &end)))
        })
        .await?;
        send(json!({
            "stage":"calibrated","run":hello.run,"mbps":rates,
            "probe_until_ms":probe.probe_until_ms,"ena":ena
        }))
    })
}

async fn probe(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    role: Role,
    counts: [usize; 4],
) -> Result<Value> {
    let mut payload: Vec<_> = (0..=255u8).cycle().take(256 * 1024).collect();
    let mut received = vec![0; payload.len()];
    let mut driver = Vec::new();
    let mut server = Vec::new();
    for (sample, count) in counts.into_iter().enumerate() {
        for (sender, rates) in [(Role::Driver, &mut driver), (Role::Server, &mut server)] {
            let start = Instant::now();
            for i in 0..count {
                payload[..8].copy_from_slice(&((i + sample * 1024) as u64).to_le_bytes());
                if sender == role {
                    timeout(IO_TIMEOUT, stream.write_all(&payload)).await??;
                } else {
                    timeout(IO_TIMEOUT, stream.read_exact(&mut received))
                        .await?
                        .context("short calibration stream")?;
                    ensure!(received == payload, "bad calibration data");
                }
            }
            if sender == role {
                ensure!(
                    timeout(IO_TIMEOUT, stream.read_u8())
                        .await?
                        .context("missing calibration ack")?
                        == b'+',
                    "missing calibration ack"
                );
            } else {
                timeout(IO_TIMEOUT, stream.write_all(b"+")).await??;
            }
            let ns = start.elapsed().as_nanos();
            if sample > 0 {
                rates.push((count * payload.len()) as f64 * 8000.0 / ns as f64);
            }
        }
    }
    Ok(json!({"driver": driver, "server": server}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn slow_progress_cannot_extend_a_shared_probe_cutoff() -> Result<()> {
        use crate::measurement::Probe;
        use tokio::time::{Instant, sleep};
        let probe = Probe::starting(100_000)?;
        assert_eq!(probe.probe_until_ms, 175_000);
        assert!(probe.remaining_ms(175_000, 200_000).is_err());
        assert!(probe.remaining_ms(100_000, 175_000).is_err());
        assert_eq!(probe.remaining_ms(95_000, 200_000)?, 75_000);
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?
            .block_on(async {
                // A late command leaves less time on that endpoint.
                for delay in [0, 8_000, 72_000] {
                    let remaining = probe.remaining_ms(100_000 + delay, 200_000)?;
                    let start = Instant::now();
                    let mut completed = 0;
                    let (mut writer, mut reader) = tokio::io::duplex(32);
                    let result = within_probe(start + Duration::from_millis(remaining), async {
                        for _ in 0..16 {
                            timeout(IO_TIMEOUT, async {
                                sleep(Duration::from_secs(8)).await;
                                writer.write_u8(1).await
                            })
                            .await??;
                            completed += 1;
                        }
                        Ok(())
                    })
                    .await;
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("whole calibration")
                    );
                    assert_eq!(completed, remaining / 8000);
                    assert!(start.elapsed() <= Duration::from_millis(remaining + 1));
                    drop(writer);
                    assert_eq!(reader.read_to_end(&mut vec![]).await? as u64, completed);
                }
                Ok(())
            })
    }

    #[test]
    fn calibration_session_cannot_cross_runs() -> Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .build()?
            .block_on(async {
                for same in [false, true] {
                    let (mut a, mut b) = tokio::io::duplex(64);
                    let first = "a".repeat(36);
                    let other = if same { first.clone() } else { "b".repeat(36) };
                    let peer = tokio::spawn(async move { identify(&mut a, &first).await });
                    assert_eq!(identify(&mut b, &other).await.is_ok(), same);
                    assert_eq!(peer.await?.is_ok(), same);
                }
                Ok(())
            })
    }

    #[test]
    fn in_memory_probe_checks_both_directions_and_skips_warmup() -> Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async {
                let (mut left, mut right) = tokio::io::duplex(4096);
                let server =
                    tokio::spawn(async move { probe(&mut right, Role::Server, [1; 4]).await });
                let client = probe(&mut left, Role::Driver, [1; 4]).await?;
                for rates in [client, server.await??] {
                    for role in ["driver", "server"] {
                        let samples = rates[role].as_array().unwrap();
                        assert_eq!(samples.len(), 3);
                        assert!(samples.iter().all(|s| s.as_f64().unwrap() > 0.));
                    }
                }
                Ok(())
            })
    }

    #[test]
    fn rejects_wrong_bytes_or_ack() -> Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async {
                let (mut left, mut right) = tokio::io::duplex(256 * 1024);
                right.write_all(&vec![0; 256 * 1024]).await?;
                let err = probe(&mut left, Role::Server, [1; 4]).await.unwrap_err();
                assert_eq!(err.to_string(), "bad calibration data");
                right.write_all(b"-").await?;
                let err = probe(&mut left, Role::Driver, [1; 4]).await.unwrap_err();
                assert_eq!(err.to_string(), "missing calibration ack");
                Ok(())
            })
    }
}
