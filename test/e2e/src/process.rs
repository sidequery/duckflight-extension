//! Child processes with a deadline.

use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Run a command to completion, whatever its exit status.
pub async fn output(command: Command, input: &str, limit: Duration) -> Result<Output> {
    let mut command = command;
    let description = format!("{:?}", command.as_std());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {description}"))?;
    let mut stdin = child.stdin.take().context("child stdin")?;
    let input = input.as_bytes().to_vec();
    // The child may exit without reading everything; its status says whether that matters.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .with_context(|| format!("timed out: {description}"))??;
    writer.await?;
    Ok(output)
}

/// Run a command that has to succeed and return its standard output.
pub async fn run(command: Command, input: &str, limit: Duration) -> Result<String> {
    let description = format!("{:?}", command.as_std());
    let output = output(command, input, limit).await?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        bail!(
            "{description} failed with {}:\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(stdout)
}

pub fn command(program: impl AsRef<std::ffi::OsStr>, arguments: &[&str]) -> Command {
    let mut command = Command::new(program);
    command.args(arguments);
    command
}
