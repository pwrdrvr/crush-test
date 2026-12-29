//! Observe an existing server over stdio. Never launch or signal the workload.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use crush_driver::{
        attach::{Session, barrier, send, sockets},
        host::Window,
    };
    use serde_json::json;
    let session = Session::open(false)?;
    if let Some(port) = session.hello.calibration_port {
        return crush_driver::link::attached(&session, crush_driver::link::Role::Server, port);
    }
    let target = session.hello.target;
    barrier("begin")?;
    let before = sockets(target)?;
    let window = Window::start(&session.device)?;
    let sample = |peers: &crush_driver::attach::Sockets| {
        session
            .monitor
            .as_ref()
            .map(|m| m.sample(peers.peers.values().copied()))
            .transpose()
    };
    send(json!({"stage":"begin","peers":before.peers,"sample":sample(&before)?}))?;
    barrier("end")?;
    let after = sockets(target)?;
    let counters = sample(&after)?;
    let metrics = window.stop(&session.device, &Default::default())?;
    send(json!({"stage":"end","peers":after.peers,"metrics":metrics,"sample":counters}))
}
#[cfg(not(unix))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("crush-observer requires Linux")
}
