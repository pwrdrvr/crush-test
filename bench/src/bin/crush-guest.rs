//! Unprivileged JSON-lines controller. Run from the deployed crush directory.
#[cfg(unix)]
mod guest;

fn main() -> anyhow::Result<()> {
    #[cfg(unix)]
    return guest::run();
    #[cfg(not(unix))]
    anyhow::bail!("crush-guest requires Linux")
}
