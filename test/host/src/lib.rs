//! A persistent DuckDB CLI process, for tests that need a real host.
//!
//! The standard library starts children with the default SIGPIPE disposition, so a client that
//! abandons its connection exercises the host the way a native program would.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};

const MARKER: &str = "duckflight_cli_query_complete";
/// Cold core initialization binds the compatibility catalog and can exceed 30 seconds on a busy
/// build host.
const QUERY_TIMEOUT: Duration = Duration::from_secs(120);

pub fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A CLI command with agent mode off: it plans statements a second time for cost estimates, which
/// runs remote DDL twice, and it changes the output format.
pub fn cli_command(cli: &Path) -> Command {
    let mut command = Command::new(cli);
    command.env("DUCKDB_AGENT_MODE", "0");
    command
}

/// Skip whitespace and terminal colors.
fn unstyled(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        match text
            .strip_prefix("\x1b[")
            .and_then(|rest| rest.split_once('m'))
        {
            Some((_, rest)) => text = rest,
            None => return text,
        }
    }
}

/// The rows of JSON mode's output: one array per result, one after another. The CLI also prints
/// warnings there, each ending with an empty line.
fn rows(output: &str) -> Result<Vec<Map<String, Value>>> {
    let mut rows = Vec::new();
    let mut rest = unstyled(output);
    while !rest.is_empty() {
        if rest.starts_with("WARNING:") {
            let (_, after) = rest.split_once("\n\n").context("an unfinished warning")?;
            rest = unstyled(after);
            continue;
        }
        let mut results = serde_json::Deserializer::from_str(rest).into_iter::<Vec<_>>();
        rows.extend(results.next().context("no result")??);
        rest = unstyled(&rest[results.byte_offset()..]);
    }
    Ok(rows)
}

pub struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: File,
}

impl Host {
    /// Start an in-memory host that accepts unsigned extensions. It keeps its account store, if
    /// any, under `directory`.
    pub fn start(cli: &Path, directory: &Path) -> Result<Self> {
        let mut command = cli_command(cli);
        command.current_dir(directory);
        Self::spawn(command, true)
    }

    pub fn spawn(mut command: Command, allow_unsigned: bool) -> Result<Self> {
        let stderr = tempfile::tempfile()?;
        command.arg("-no-init");
        if allow_unsigned {
            command.arg("-unsigned");
        }
        let mut child = command
            .args(["-batch", ":memory:"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr.try_clone()?)
            .spawn()
            .with_context(|| format!("start {command:?}"))?;
        let stdout = child.stdout.take().context("DuckDB CLI stdout")?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut host = Self {
            stdin: child.stdin.take(),
            child,
            lines,
            stderr,
        };
        host.write(".bail on\n.mode json\n")?;
        Ok(host)
    }

    pub fn load(&mut self, extension: &Path) -> Result<()> {
        let extension = extension
            .canonicalize()
            .with_context(|| format!("extension {}", extension.display()))?;
        self.script(&format!("load {}", literal(&extension.to_string_lossy())))?;
        Ok(())
    }

    fn write(&mut self, commands: &str) -> Result<()> {
        let stdin = self.stdin.as_mut().context("DuckDB CLI is closed")?;
        if let Err(error) = stdin
            .write_all(commands.as_bytes())
            .and_then(|()| stdin.flush())
        {
            bail!("DuckDB CLI exited ({error}): {}", self.errors());
        }
        Ok(())
    }

    fn errors(&mut self) -> String {
        // The process may still be reporting the error that ended it.
        let _ = self.wait(Duration::from_secs(10));
        let mut text = String::new();
        let _ = self
            .stderr
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.stderr.read_to_string(&mut text));
        text
    }

    /// Run statements and return the rows of all their results, by column name.
    pub fn script(&mut self, sql: &str) -> Result<Vec<Map<String, Value>>> {
        // The separate `;` line ends SQL that finishes with a comment.
        self.write(&format!("{sql}\n;\n.print {MARKER}\n"))?;
        let mut output = String::new();
        loop {
            match self.lines.recv_timeout(QUERY_TIMEOUT) {
                // A warning's color reset can precede the marker.
                Ok(line) if unstyled(&line).trim_end() == MARKER => break,
                Ok(line) => {
                    output.push_str(&line);
                    output.push('\n');
                }
                Err(RecvTimeoutError::Timeout) => bail!("DuckDB CLI query timed out: {sql}"),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("DuckDB CLI exited: {}", self.errors()));
                }
            }
        }
        rows(&output).with_context(|| format!("unexpected CLI output: {output}"))
    }

    /// Run one statement, letting DuckDB bind `parameters` to its `?` placeholders.
    pub fn query(&mut self, sql: &str, parameters: &[&str]) -> Result<Vec<Vec<Value>>> {
        let rows = if parameters.is_empty() {
            self.script(sql)?
        } else {
            let values: Vec<_> = parameters.iter().map(|value| literal(value)).collect();
            self.script(&format!(
                "prepare duckflight_cli_test as {sql};\n\
                 execute duckflight_cli_test({});\n\
                 deallocate duckflight_cli_test",
                values.join(", ")
            ))?
        };
        Ok(rows
            .into_iter()
            .map(|row| row.into_iter().map(|(_, value)| value).collect())
            .collect())
    }

    /// The first row of a statement's result.
    pub fn row(&mut self, sql: &str, parameters: &[&str]) -> Result<Vec<Value>> {
        self.query(sql, parameters)?
            .into_iter()
            .next()
            .with_context(|| format!("no rows from: {sql}"))
    }

    fn wait(&mut self, limit: Duration) -> Result<Option<ExitStatus>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Close the database with everything it still runs, and fail unless the process exits cleanly.
    pub fn close(mut self) -> Result<()> {
        self.stdin = None;
        match self.wait(Duration::from_secs(10))? {
            Some(status) if status.success() => Ok(()),
            Some(status) => bail!("DuckDB host exited with {status}: {}", self.errors()),
            None => bail!("DuckDB host needed forced termination"),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stdin = None;
        if !matches!(self.wait(Duration::from_secs(10)), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::rows;

    #[test]
    fn warnings_between_results_are_skipped_and_other_text_is_not() {
        let warning = "\x1b[90mWARNING:\n\x1b[00m\x1b[90mdeprecated\n\n\x1b[00m";
        let output = format!("{warning}[{{\"a\":1}}]\n{warning}[{{\"a\":2}},\n{{\"a\":3}}]\n");
        assert_eq!(rows(&output).unwrap().len(), 3);
        assert!(rows("").unwrap().is_empty());
        assert!(rows(warning).unwrap().is_empty());
        assert!(rows("[{\"a\":1}]\nsomething else").is_err());
    }
}
