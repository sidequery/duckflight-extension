//! Contract tests with the released extension. Run `./install` first, then
//! `cargo test --release --test contract -- --ignored`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use duckflight_clickbench::baseline::{ordered_validation_sql, same_rows};
use duckflight_clickbench::harness::{Harness, process_alive};
use serde_json::Value;

const ROWS: &str = "2828";

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// A state directory with the installed binaries.
fn installed(directory: &Path) -> Result<PathBuf> {
    let state = directory.join("state");
    fs::create_dir(&state)?;
    for name in ["duckdb", "duckflight.duckdb_extension"] {
        fs::copy(root().join(".state").join(name), state.join(name))
            .context("run ./install first")?;
    }
    fs::set_permissions(state.join("duckdb"), fs::Permissions::from_mode(0o755))?;
    Ok(state)
}

fn hook(state: &Path, name: &str, input: &str) -> Result<Output> {
    let mut child = Command::new(root().join(name))
        .env("DUCKFLIGHT_BENCH_STATE", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("input")?
        .write_all(input.as_bytes())?;
    Ok(child.wait_with_output()?)
}

fn succeed(state: &Path, name: &str, input: &str) -> Result<Output> {
    let output = hook(state, name, input)?;
    ensure!(output.status.success(), "{name}: {output:?}");
    Ok(output)
}

struct Server {
    harness: Harness,
    state: PathBuf,
    expected: Vec<Vec<Vec<Option<String>>>>,
    _directory: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = hook(&self.state, "stop", "");
    }
}

impl Server {
    /// Seven distinct rows with unequal frequencies avoid LIMIT-boundary ties; the full dataset
    /// still needs its own correctness validation.
    fn start() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let state = installed(directory.path())?;
        let harness = Harness::new(root(), &state)?;
        harness.direct(&fs::read_to_string(root().join("create.sql"))?)?;
        let columns = harness.direct(
            "select column_name, data_type from duckdb_columns() \
             where table_name = 'hits' order by column_index",
        )?;
        let expressions: Vec<_> = columns
            .iter()
            .map(|column| {
                let name = column[0].as_deref().unwrap_or_default();
                let value = match (column[1].as_deref().unwrap_or_default(), name) {
                    ("DATE", _) => "date '2013-07-14' + k::integer",
                    ("TIMESTAMP", _) => "timestamp '2013-07-14' + k * interval '1 minute'",
                    ("VARCHAR", _) => "'Google https://google.test/query-' || k",
                    (_, "CounterID") => "62",
                    (_, "IsRefresh" | "DontCountHits" | "IsDownload") => "0",
                    _ => "k",
                };
                format!("{value} as \"{name}\"")
            })
            .collect();
        harness.direct(&format!(
            "insert into hits select {} \
             from range(7) keys(k), lateral range((k + 1) * 101) copies(i)",
            expressions.join(", ")
        ))?;
        let expected = harness
            .queries()?
            .iter()
            .map(|sql| harness.direct(sql.trim_end_matches(';')))
            .collect::<Result<_>>()?;
        succeed(&state, "start", "")?;
        Ok(Self {
            harness,
            state,
            expected,
            _directory: directory,
        })
    }

    fn json(&self, name: &str) -> Result<Value> {
        Ok(serde_json::from_str(&fs::read_to_string(
            self.state.join(name),
        )?)?)
    }

    fn count(&self) -> Result<Output> {
        succeed(&self.state, "query", "select count(*) as n from hits")
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs ./install"]
async fn hooks_match_direct_duckdb_and_survive_restarts() -> Result<()> {
    let server = Server::start()?;
    let (state, harness) = (&server.state, &server.harness);

    let queries = harness.queries()?;
    assert_eq!(queries.len(), 43);
    let mut connection = harness.connect().await?;
    for (index, (sql, expected)) in queries.iter().zip(&server.expected).enumerate() {
        let actual = connection.query(sql).await?.rows;
        assert!(
            same_rows(expected, &actual),
            "query {}: expected {expected:?}, got {actual:?}",
            index + 1
        );
    }
    drop(connection);

    // The query hook emits the complete result and its seconds.
    let output = succeed(state, "query", "select i from range(10001) t(i) order by i")?;
    let expected: Vec<_> = std::iter::once("i".to_owned())
        .chain((0..10001).map(|i| i.to_string()))
        .collect();
    let printed = String::from_utf8(output.stdout)?;
    assert_eq!(printed.lines().collect::<Vec<_>>(), expected);
    assert!(String::from_utf8(output.stderr)?.trim().parse::<f64>()? > 0.0);

    // A failure is nonzero, without a result or a timing.
    let output = hook(state, "query", "select * from missing_clickbench_table")?;
    let errors = String::from_utf8(output.stderr)?;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(errors.contains("missing_clickbench_table"), "{errors}");
    let last = errors.lines().last().unwrap_or_default();
    assert!(last.trim().parse::<f64>().is_err(), "{errors}");

    // Ten clients at once, as in the concurrent phase.
    std::thread::scope(|scope| {
        let clients: Vec<_> = (0..10).map(|_| scope.spawn(|| server.count())).collect();
        for client in clients {
            let output = client.join().expect("a client thread")?;
            assert_eq!(output.stdout, format!("n\n{ROWS}\n").as_bytes());
        }
        anyhow::Ok(())
    })?;

    // The native CLI retains the default SIGPIPE disposition. A server write after a peer closes
    // must fail that connection, not kill DuckDB.
    let before = server.json("server.json")?;
    let address = before["address"].as_str().context("address")?;
    for attempt in 0..100 {
        let mut peer = TcpStream::connect(address)?;
        peer.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")?;
        drop(peer);
        if attempt % 10 == 0 {
            harness.check().await?;
        }
    }
    harness.check().await?;
    assert_eq!(server.json("server.json")?, before);

    // A restart replaces the host and preserves the data.
    let before = server.json("process.json")?;
    succeed(state, "stop", "")?;
    let pid = before["pid"].as_u64().context("pid")?;
    assert!(!process_alive(pid.try_into()?)?);
    // A successful stop must permit immediate direct access to the same database, not merely remove
    // the Flight discovery file.
    let count = harness.direct("select count(*) as n from hits")?;
    assert_eq!(count, [[Some(ROWS.to_owned())]]);
    assert!(!hook(state, "check", "")?.status.success());
    succeed(state, "start", "")?;
    assert_ne!(server.json("process.json")?["nonce"], before["nonce"]);
    succeed(state, "check", "")?;
    server.count()?;
    let size = String::from_utf8(succeed(state, "data-size", "")?.stdout)?;
    assert!(size.trim().parse::<u64>()? > 0);
    Ok(())
}

#[test]
#[ignore = "needs ./install"]
fn load_reopens_latest_storage_and_refuses_an_existing_table() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let state = installed(directory.path())?;
    fs::write(
        directory.path().join("create.sql"),
        "create table hits (EventDate date, EventTime timestamp, ClientEventTime timestamp, \
         LocalEventTime timestamp)",
    )?;
    let harness = Harness::with_expected_rows(directory.path(), &state, 1)?;
    harness.script(
        Path::new(":memory:"),
        &format!(
            "copy (select 15900 as EventDate, 42 as EventTime, 43 as ClientEventTime, \
             44 as LocalEventTime) to '{}' (format parquet);",
            directory.path().join("hits.parquet").display()
        ),
    )?;
    // The upstream runner starts the host before loading, so its database can already exist while
    // the hits table is still absent.
    harness.direct("select 1")?;
    harness.load()?;
    let error = harness.load().unwrap_err().to_string();
    assert!(error.contains("already exists"), "{error}");
    let loaded = harness.direct("select epoch(EventTime)::integer as t from hits")?;
    assert_eq!(loaded, [[Some("42".to_owned())]]);
    Ok(())
}

#[test]
#[ignore = "needs ./install"]
fn validation_order_and_timing_run_in_duckdb() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let harness = Harness::new(root(), &installed(directory.path())?)?;
    for (sql, columns, expected) in [
        (
            "select a, count(*) as c from (values (3), (2), (1), (3)) t(a) \
             group by a order by c desc limit 2;",
            2,
            vec![["3", "2"].as_slice(), &["1", "1"]],
        ),
        (
            "select a from (values (3), (2), (1)) t(a) limit 1 offset 1;",
            1,
            vec![["2"].as_slice()],
        ),
    ] {
        let (rows, seconds) = harness.timed_direct(&ordered_validation_sql(sql, columns)?)?;
        let rows: Vec<Vec<_>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| value.as_deref().unwrap_or("null"))
                    .collect()
            })
            .collect();
        assert_eq!(rows, expected);
        assert!(seconds >= 0.0);
    }
    Ok(())
}

#[test]
#[ignore = "needs ./install"]
fn stop_waits_for_the_database_lock_without_a_process_file() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let state = installed(directory.path())?;
    let harness = Harness::new(root(), &state)?;
    let mut owner = Command::new(state.join("duckdb"))
        .args(["-init", "/dev/null", "-noheader", "-list"])
        .arg(state.join("hits.db"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = owner.stdin.take().context("input")?;
    writeln!(
        input,
        "create table probe as select 42 as answer;\n.print ready"
    )?;
    let mut output = BufReader::new(owner.stdout.take().context("output")?).lines();
    while output.next().context("the owner exited")?? != "ready" {}
    std::thread::scope(|scope| {
        let stopping = scope.spawn(|| harness.stop());
        std::thread::sleep(Duration::from_millis(500));
        assert!(!stopping.is_finished(), "stop did not wait for the lock");
        drop(input);
        stopping.join().expect("the stop thread")
    })?;
    owner.wait()?;
    let probe = harness.direct("select * from probe")?;
    assert_eq!(probe, [[Some("42".to_owned())]]);
    Ok(())
}
