//! Line-delimited JSON subprocess worker used by the live call path and the Gaoming runtime.

use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const MAX_LINE: u64 = 512 * 1024;

pub(in crate::bridge) struct Worker {
    pub(in crate::bridge) child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Worker {
    pub(in crate::bridge) fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().context("worker stdin")?;
        let output = BufReader::new(child.stdout.take().context("worker stdout")?);
        Ok(Self {
            child,
            input,
            output,
        })
    }

    pub(in crate::bridge) async fn reply(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.last() == Some(&b'\n'), "missing worker response");
        Ok(serde_json::from_slice(&line)?)
    }

    pub(in crate::bridge) async fn exchange(&mut self, request: Value) -> Result<Value> {
        let mut data = serde_json::to_vec(&request)?;
        ensure!(data.len() < MAX_LINE as usize, "worker request too large");
        data.push(b'\n');
        self.input.write_all(&data).await?;
        self.input.flush().await?;
        self.reply().await
    }
}
