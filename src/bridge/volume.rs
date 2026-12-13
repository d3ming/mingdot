use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

/// Use the deployment SSH account and Nura's native volume owner.
pub async fn run_volume(host: &str, percent: Option<u8>) -> Result<u8> {
    run_volume_command(
        host,
        percent.map_or(VolumeCommand::Read, VolumeCommand::Set),
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) enum VolumeCommand {
    Read,
    Set(u8),
    Step(i8),
}

pub(super) fn native_percent(percent: u8) -> u8 {
    // Nura rounds to even on ties in both directions.
    let step = (f32::from(percent) * 30.0 / 100.0).round_ties_even();
    (step * 100.0 / 30.0).round_ties_even() as u8
}

fn volume_ssh(host: &str, remote: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args([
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
        remote,
    ]);
    ssh
}

pub(super) fn volume_stream_command(host: &str) -> Command {
    let program = include_str!("volume.py").replace('\'', "'\\''");
    volume_ssh(
        host,
        &format!("sudo -n /usr/bin/python3 -I -u -c '{program}' stream"),
    )
}

pub(super) async fn run_volume_command(host: &str, action: VolumeCommand) -> Result<u8> {
    let remote = match action {
        VolumeCommand::Set(percent) => {
            ensure!(percent <= 100, "volume must be 0–100 percent");
            format!("sudo -n /usr/bin/python3 -I - {percent}")
        }
        VolumeCommand::Step(step) => {
            ensure!(matches!(step, -1 | 1), "volume adjustment must be one step");
            format!("sudo -n /usr/bin/python3 -I - step {step}")
        }
        VolumeCommand::Read => "/usr/bin/python3 -I -".into(),
    };

    let mut child = volume_ssh(host, &remote)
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
    if let VolumeCommand::Set(requested) = action {
        ensure!(
            actual == native_percent(requested),
            "satellite volume did not match request"
        );
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_native_30_step_rounding() {
        assert_eq!(
            [0, 1, 21, 25, 95, 99, 100].map(native_percent),
            [0, 0, 20, 27, 93, 100, 100]
        );
        for step in 0u8..=30 {
            let n = (f32::from(step) * 100.0 / 30.0).round_ties_even() as u8;
            assert_eq!(native_percent(n), n);
        }
    }

    #[test]
    fn native_helper_reads_then_steps_and_clamps() {
        let definitions = include_str!("volume.py")
            .split("if len(sys.argv) > 1 and sys.argv[1] == \"stream\":")
            .next()
            .unwrap();
        let cases = r#"
for baseline, delta, want in [(0,-1,0),(0,1,3),(23,-1,20),(23,1,27),(100,1,100),(100,-1,97)]:
    read_volume = lambda: (baseline, (1, 0))
    def check_set(request, before):
        assert before == (baseline, (1, 0)) and request == want
        return request
    set_volume = check_set
    assert step_volume(delta) == want
"#;
        let tested = std::process::Command::new("python3")
            .args(["-I", "-c", &format!("{definitions}\n{cases}")])
            .status()
            .expect("Python 3 for native volume adapter test");
        assert!(tested.success());
    }
}
