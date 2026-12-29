//! Observe an existing server over stdio. Never launch or signal the workload.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use crush_driver::{
        attach::{Session, barrier, send, sockets},
        host::Window,
    };
    use serde_json::json;
    let session = Session::open(false)?;
    let target = session.hello.target;
    barrier("begin")?;
    let before = sockets(target)?;
    let window = Window::start(&session.device)?;
    send(json!({"stage":"begin","peers":before.peers}))?;
    barrier("end")?;
    let metrics = window.stop(&session.device, &Default::default())?;
    let after = sockets(target)?;
    send(json!({"stage":"end","peers":after.peers,"metrics":metrics}))
}
#[cfg(not(unix))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("crush-observer requires Linux")
}
