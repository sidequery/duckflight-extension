//! The Quack listener, driven by DuckDB's official quack extension.
//!
//! A second DuckDB process installs `quack`, attaches the DuckFlight host as a catalog and runs the
//! statements a user would type. Each one reaches the listener in the SQL the client renders, which
//! is the part hand-written protocol tests do not exercise.

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use duckflight_e2e::{Host, Loaded, auth, cli, cli_command, process};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

static INSTALLED: OnceCell<()> = OnceCell::const_new();

/// One-shot DuckDB CLI sessions that attach the listener as catalog `remote`.
pub struct QuackClient {
    cli: PathBuf,
    attach: String,
}

impl QuackClient {
    pub async fn new(address: &str, token: &str) -> Result<Self> {
        let cli = cli()?;
        INSTALLED
            .get_or_try_init(|| async {
                let mut command = cli_command(&cli);
                command.args(["-no-init", "-batch", ":memory:"]);
                let limit = Duration::from_secs(300);
                process::run(command.into(), "install quack;\n", limit).await?;
                anyhow::Ok(())
            })
            .await?;
        Ok(Self {
            cli,
            attach: format!(
                "load quack;\nattach 'quack:{address}' as remote \
                 (type quack, token '{token}', disable_ssl true);\n"
            ),
        })
    }

    /// Run `sql` in one CLI session after attaching.
    async fn session(&self, sql: &str, bail: bool) -> Result<Output> {
        let mut command = cli_command(&self.cli);
        command.args(["-no-init", "-batch", ":memory:"]);
        let bail = if bail { ".bail on" } else { "" };
        let input = format!("{bail}\n{}.mode json\n{sql};\n", self.attach);
        process::output(command.into(), &input, Duration::from_secs(120)).await
    }

    /// Run `sql` after attaching and return the rows of its last statement, or the error the
    /// client printed.
    pub async fn run(&self, sql: &str) -> Result<Vec<Value>> {
        let output = self.session(sql, true).await?;
        let stdout = String::from_utf8(output.stdout)?;
        if !output.status.success() {
            bail!("{}{stdout}", String::from_utf8_lossy(&output.stderr));
        }
        // Each statement prints one JSON array; the last one is the answer.
        let results = serde_json::Deserializer::from_str(&stdout)
            .into_iter::<Vec<Value>>()
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("unexpected client output: {stdout}"))?;
        Ok(results.into_iter().next_back().unwrap_or_default())
    }

    async fn rejects(&self, sql: &str, expected: &str) -> Result<()> {
        match self.run(sql).await {
            Ok(rows) => bail!("statement was not rejected: {sql}: {rows:?}"),
            Err(error) => ensure!(
                error.to_string().contains(expected),
                "expected {expected:?} for {sql:?}, got: {error}"
            ),
        }
        Ok(())
    }
}

async fn check_read_only(client: &QuackClient) -> Result<()> {
    for (sql, expected) in [
        (
            "select * from remote.main.trips order by id",
            json!([{"id": 1, "city": "Lisbon"}, {"id": 2, "city": "Osaka"}]),
        ),
        (
            "select count(*) as n from remote.main.trips",
            json!([{"n": 2}]),
        ),
        (
            "select city, count(*) as n from remote.main.trips where id > 1 group by city order by 1",
            json!([{"city": "Osaka", "n": 1}]),
        ),
        (
            "select t.id, l.label from remote.main.trips t join remote.main.labels l using (id) \
             order by t.id limit 5",
            json!([{"id": 1, "label": "first"}]),
        ),
        (
            "select upper(city) as city from remote.main.trips where city like 'L%' and id in (1, 2)",
            json!([{"city": "LISBON"}]),
        ),
    ] {
        assert_eq!(json!(client.run(sql).await?), expected, "{sql}");
    }
    client
        .rejects(
            "insert into remote.main.trips values (9, 'Nope')",
            "outside its fixed capability",
        )
        .await
}

async fn check_writes(client: &QuackClient, host: &mut Host) -> Result<()> {
    for statement in [
        "insert into remote.main.trips values (3, 'Quito')",
        "insert into remote.main.trips values (4, 'Oslo'), (5, 'Rome')",
        "insert into remote.main.trips (city, id) values ('Bern', 6)",
        "insert into remote.main.trips by name select 7 as id, 'Lima' as city",
        "insert into remote.main.trips select 8, 'Riga'",
        "insert into remote.main.labels values (1, 'duplicate') on conflict do nothing",
        "insert or replace into remote.main.labels values (2, 'second')",
        "update remote.main.trips set city = 'Kyoto' where id = 2",
        "delete from remote.main.trips where id = 5",
        "create table remote.main.copied as select 1 as x",
    ] {
        client.run(statement).await.context(statement)?;
    }
    let returned = client
        .run("insert into remote.main.trips values (9, 'Cork') returning id")
        .await?;
    assert_eq!(returned, [json!({"id": 9})]);

    assert_eq!(
        json!(host.query("select id, city from trips order by id", &[])?),
        json!([
            [1, "Lisbon"],
            [2, "Kyoto"],
            [3, "Quito"],
            [4, "Oslo"],
            [6, "Bern"],
            [7, "Lima"],
            [8, "Riga"],
            [9, "Cork"],
        ])
    );
    assert_eq!(
        json!(host.query("select id, label from labels order by id", &[])?),
        json!([[1, "first"], [2, "second"]])
    );
    assert_eq!(host.query("select x from copied", &[])?, [[1]]);
    Ok(())
}

/// Rows that exist only on the client, so the insert has to stream them to the server.
const STAGED: &str = "create temp table staged as select i::integer as id, 'city ' || i as city, \
     (i / 4)::decimal(10, 2) as amount, [i::varchar, 'tag'] as tags from range(5000) t(i)";
/// Small batches sent with random delays reach the server out of order.
const MANY_BATCHES: &str =
    "set quack_target_batch_bytes = 16384; set quack_debug_send_delay_ms = 20";
const LOAD: &str = "insert into remote.main.loaded select * from staged";

fn loaded_rows(host: &mut Host) -> Result<Value> {
    Ok(host.row("select count(*) from loaded", &[])?.remove(0))
}

fn assert_in_order(host: &mut Host) -> Result<()> {
    // Each load holds ids 0..n in order, so an id below its predecessor either starts the next load
    // or is a row out of place.
    let misplaced = host.row(
        "select count(*) from (select id, lag(id) over (order by rowid) as previous from loaded) \
         where id < previous and id <> 0",
        &[],
    )?;
    assert_eq!(misplaced, [0]);
    Ok(())
}

async fn check_local_rows(
    client: &QuackClient,
    reader: &QuackClient,
    host: &mut Host,
) -> Result<()> {
    host.script(
        "create table loaded (id integer, city varchar, amount decimal(10, 2), tags varchar[])",
    )?;
    client.run(&format!("{STAGED}; {LOAD}")).await?;
    assert_eq!(loaded_rows(host)?, 5000);
    assert_eq!(
        json!(host.row("select city, amount, tags from loaded where id = 4999", &[])?),
        json!(["city 4999", "1249.75", ["4999", "tag"]])
    );

    client.run(&format!("{STAGED}; {LOAD} where false")).await?;
    assert_eq!(loaded_rows(host)?, 5000);

    client
        .run(&format!("{STAGED}; {MANY_BATCHES}; {LOAD}"))
        .await?;
    assert_eq!(loaded_rows(host)?, 10000);
    assert_in_order(host)?;

    // A retried batch is applied once, and a lost batch fails the whole statement.
    let duplicate = "set quack_debug_duplicate_sends = 1";
    client
        .run(&format!("{STAGED}; {MANY_BATCHES}; {duplicate}; {LOAD}"))
        .await?;
    assert_eq!(loaded_rows(host)?, 15000);
    let drop_batch = "set quack_debug_drop_batch = 2";
    client
        .rejects(
            &format!("{STAGED}; {MANY_BATCHES}; {drop_batch}; {LOAD}"),
            "batches",
        )
        .await?;
    assert_eq!(loaded_rows(host)?, 15000);

    client
        .run(&format!("{STAGED}; begin; {LOAD}; rollback"))
        .await?;
    assert_eq!(loaded_rows(host)?, 15000);
    client
        .run(&format!("{STAGED}; begin; {LOAD}; commit"))
        .await?;
    assert_eq!(loaded_rows(host)?, 20000);
    assert_in_order(host)?;

    client
        .run(&format!(
            "{STAGED}; create table remote.main.from_local as select * from staged"
        ))
        .await?;
    assert_eq!(
        host.row("select count(*), max(id) from from_local", &[])?,
        [5000, 4999]
    );

    // Constant, null and row-id columns leave the client as compressed vectors.
    host.script(
        "create table shapes (id bigint, label varchar, price decimal(10, 2), seen timestamp, \
         flag boolean, tags bigint[])",
    )?;
    client
        .run(&format!(
            "{STAGED}; insert into remote.main.shapes select rowid, 'fixed', \
             9.99::decimal(10, 2), timestamp '2026-01-02 03:04:05', true, [id, 1] from staged; \
             insert into remote.main.shapes select id, null, null, null, null, null from staged"
        ))
        .await?;
    assert_eq!(
        json!(host.row(
            "select count(*), count(label), sum(id)::bigint, count(distinct label), \
             min(price)::varchar, max(seen)::varchar, bool_and(flag), sum(tags[1])::bigint \
             from shapes",
            &[]
        )?),
        json!([
            10000,
            5000,
            24995000,
            1,
            "9.99",
            "2026-01-02 03:04:05",
            true,
            12497500
        ])
    );

    // A failed stream leaves nothing behind and the attachment stays usable.
    host.script("create table keyed (id integer primary key)")?;
    client
        .rejects(
            "create temp table repeated as select 1 as id from range(10); \
             insert into remote.main.keyed select * from repeated",
            "constraint violation",
        )
        .await?;
    assert_eq!(host.row("select count(*) from keyed", &[])?, [0]);
    client
        .run("insert into remote.main.keyed values (1)")
        .await?;
    assert_eq!(host.row("select count(*) from keyed", &[])?, [1]);

    // Inside the client's transaction the failure leaves the rollback to the client, and the same
    // session carries on afterwards. The CLI drops the rest of a line after an error, so each
    // statement has its own.
    let session = client
        .session(
            "create temp table repeated as select 3 as id from range(10);\nbegin;\n\
             insert into remote.main.keyed select * from repeated;\nrollback;\n\
             insert into remote.main.keyed values (2)",
            false,
        )
        .await?;
    let errors = String::from_utf8(session.stderr)?;
    assert!(errors.contains("constraint violation"), "{errors}");
    assert!(!errors.to_lowercase().contains("transaction"), "{errors}");
    let keyed = host.row("select list(id order by id) from keyed", &[])?;
    assert_eq!(keyed, [json!([1, 2])], "{errors}");

    reader
        .rejects(&format!("{STAGED}; {LOAD}"), "read-only")
        .await?;
    assert_eq!(loaded_rows(host)?, 20000);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn official_client_reads_writes_and_streams_local_rows() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let (read_token, write_token) = (auth::secret(), auth::secret());
    let config = loaded.file(
        "duckflight.toml",
        &format!(
            "shutdown_grace_secs = 1\n{}{}",
            auth::token("reader", &read_token, "reader", auth::READ_SCOPES),
            auth::token("writer", &write_token, "writer", auth::WRITE_SCOPES),
        ),
    )?;
    loaded.host.script(
        "create table trips as select * from (values (1, 'Lisbon'), (2, 'Osaka')) t(id, city);
         create table labels (id integer primary key, label varchar);
         insert into labels values (1, 'first')",
    )?;
    let address = loaded.serve("quack", &config)?;
    // A read-only token must be enough to attach and query.
    let reader = QuackClient::new(&address, &read_token).await?;
    let writer = QuackClient::new(&address, &write_token).await?;
    check_read_only(&reader).await?;
    check_writes(&writer, &mut loaded.host).await?;
    check_local_rows(&writer, &reader, &mut loaded.host).await?;
    loaded.stop("quack", &address)
}
