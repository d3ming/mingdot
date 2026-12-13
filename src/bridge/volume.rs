use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

/// Use the deployment SSH account and Nura's native volume owner.
pub async fn run_volume(host: &str, percent: Option<u8>) -> Result<u8> {
    let remote = match percent {
        Some(percent) => {
            ensure!(percent <= 100, "volume must be 0–100 percent");
            format!("sudo -n /usr/bin/python3 -I - {percent}")
        }
        None => "/usr/bin/python3 -I -".into(),
    };

    let mut child = Command::new("ssh")
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=2",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlMaster=auto",
            "-o",
            "ControlPersist=30s",
            "-o",
            "ControlPath=~/.ssh/mingdot-%C",
            "--",
            host,
            &remote,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start SSH for satellite volume")?;

    let output = timeout(Duration::from_secs(3), async move {
        let mut stdin = child.stdin.take().context("missing SSH stdin")?;
        let write = stdin.write_all(include_bytes!("volume.py")).await;
        drop(stdin);
        let output = child.wait_with_output().await?;
        if output.status.success() {
            write?;
        }
        Ok::<_, anyhow::Error>(output)
    })
    .await
    .context("satellite volume timed out; read the current value before retrying a set")??;
    ensure!(
        output.status.success(),
        "satellite volume failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let actual: u8 = std::str::from_utf8(&output.stdout)?
        .trim()
        .parse()
        .context("invalid satellite volume reply")?;
    ensure!(actual <= 100, "invalid satellite volume reply");
    Ok(actual)
}
