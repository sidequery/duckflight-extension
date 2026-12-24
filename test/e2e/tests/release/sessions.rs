//! Persistent Flight sessions and listener lifetimes.

use anyhow::{Result, bail};
use duckflight_e2e::flight::{self, Client};
use duckflight_e2e::{Loaded, auth, pg};
use serde_json::{Value, json};
use tonic::Code;

pub const USER: &str = "host_session_test";
const SESSION_COUNT: usize = 128;

struct Fixture {
    loaded: Loaded,
    password: String,
    config: String,
}

impl Fixture {
    fn start() -> Result<Self> {
        let mut loaded = Loaded::start()?;
        loaded.host.script(
            "create table host_session_values as select 1::bigint as value;
             create table host_session_rollback(id integer primary key, value integer);
             insert into host_session_rollback values (1, 0)",
        )?;
        let password = auth::secret();
        let config = loaded.file("auth.toml", &auth::user(USER, &password))?;
        Ok(Self {
            loaded,
            password,
            config,
        })
    }

    async fn session(&self, address: &str) -> Result<Client> {
        session(address, &self.password).await
    }
}

pub async fn session(address: &str, password: &str) -> Result<Client> {
    let mut client = Client::connect(address).await?;
    client.authenticate(USER, password).await?;
    Ok(client)
}

async fn assert_rows(client: &mut Client, sql: &str, expected: Value) -> Result<()> {
    assert_eq!(json!(client.query(sql).await?), expected, "{sql}");
    Ok(())
}

async fn assert_fresh(client: &mut Client) -> Result<()> {
    assert_rows(
        client,
        "select count(*) as n from duckdb_tables() \
         where temporary and table_name = 'session_private'",
        json!([{"n": 0}]),
    )
    .await?;
    assert_rows(
        client,
        "select count(*) as n from duckdb_functions() \
         where function_name = 'session_private_macro'",
        json!([{"n": 0}]),
    )
    .await?;
    assert_rows(
        client,
        "select getvariable('session_private_value') is null as cleared, \
         current_setting('TimeZone') as timezone",
        json!([{"cleared": true, "timezone": "UTC"}]),
    )
    .await?;
    let (_, message) = flight::error(client, "execute session_private_statement").await?;
    let message = message.to_lowercase();
    assert!(
        message.contains("prepared statement") && message.contains("does not exist"),
        "{message}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_start_fresh_keep_state_and_roll_back_on_close() -> Result<()> {
    let mut fixture = Fixture::start()?;
    let address = fixture.loaded.serve("flight", &fixture.config)?;
    for index in 0..SESSION_COUNT {
        let mut session = fixture.session(&address).await?;
        assert_fresh(&mut session).await?;
        // The session sees the host's table and its later changes.
        assert_rows(
            &mut session,
            "select sum(value)::bigint as total from host_session_values",
            json!([{"total": index + 1}]),
        )
        .await?;
        for sql in [
            "create temp table session_private as select 42 as value",
            "create temp macro session_private_macro() as 7",
            "set variable session_private_value = 13",
            "set TimeZone='Pacific/Honolulu'",
            "prepare session_private_statement as select 19 as value",
        ] {
            session.query(sql).await?;
        }
        assert_rows(
            &mut session,
            "select value, session_private_macro() as macro_value, \
             getvariable('session_private_value') as variable_value, \
             current_setting('TimeZone') as timezone from session_private",
            json!([{
                "value": 42,
                "macro_value": 7,
                "variable_value": 13,
                "timezone": "Pacific/Honolulu",
            }]),
        )
        .await?;
        assert_rows(
            &mut session,
            "execute session_private_statement",
            json!([{"value": 19}]),
        )
        .await?;
        session.query("begin").await?;
        session
            .query("update host_session_rollback set value = -1 where id = 1")
            .await?;
        session.close_session().await?;
        if index == 0 {
            let (code, message) = flight::error(&mut session, "select 42").await?;
            assert_eq!(code, Code::Unauthenticated, "{message}");
        }

        // Reading alone cannot prove rollback: uncommitted changes are invisible. Updating the same
        // row also proves the closed transaction released its write conflict instead of retaining a
        // hidden live connection forever.
        let host = &mut fixture.loaded.host;
        host.script(&format!(
            "update host_session_rollback set value = {index} where id = 1"
        ))?;
        let stored = host.row("select value from host_session_rollback where id = 1", &[])?;
        assert_eq!(stored, [index]);
        host.script("insert into host_session_values values (1)")?;
    }

    fixture.loaded.stop("flight", &address)?;
    let address = fixture.loaded.serve("flight", &fixture.config)?;
    let mut session = fixture.session(&address).await?;
    assert_fresh(&mut session).await?;
    assert_rows(
        &mut session,
        "select sum(value)::bigint as total from host_session_values",
        json!([{"total": SESSION_COUNT + 1}]),
    )
    .await?;
    session.close_session().await?;
    fixture.loaded.stop("flight", &address)
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_sessions_are_independent() -> Result<()> {
    let mut fixture = Fixture::start()?;
    let address = fixture.loaded.serve("flight", &fixture.config)?;
    let mut first = fixture.session(&address).await?;
    let mut second = fixture.session(&address).await?;
    first
        .query("create temp table session_private as select 101 as value")
        .await?;
    first.query("set TimeZone='Pacific/Honolulu'").await?;
    assert_fresh(&mut second).await?;
    second
        .query("create temp table session_private as select 202 as value")
        .await?;
    let value = "select value from session_private";
    assert_rows(&mut first, value, json!([{"value": 101}])).await?;
    assert_rows(&mut second, value, json!([{"value": 202}])).await?;
    first.close_session().await?;
    second.close_session().await?;
    fixture.loaded.stop("flight", &address)
}

#[tokio::test(flavor = "multi_thread")]
async fn named_statements_have_pure_metadata_and_eager_writes() -> Result<()> {
    let mut fixture = Fixture::start()?;
    let address = fixture.loaded.serve("flight", &fixture.config)?;
    let mut session = fixture.session(&address).await?;
    for sql in [
        "create temp sequence metadata_sequence start 1",
        "prepare metadata_statement as select $1::bigint as value",
    ] {
        session.query(sql).await?;
    }
    let inspected = session
        .schema(&flight::query(
            "explain execute metadata_statement(nextval('metadata_sequence'))",
        ))
        .await;
    match inspected {
        Ok(schema) => bail!("metadata preparation accepted an EXECUTE expression: {schema}"),
        Err(error) => assert!(
            error.to_string().to_lowercase().contains("literal"),
            "{error}"
        ),
    }
    // The rejected inspection neither advanced the sequence nor broke the session.
    assert_rows(
        &mut session,
        "select nextval('metadata_sequence') as value",
        json!([{"value": 1}]),
    )
    .await?;
    assert_rows(
        &mut session,
        "execute metadata_statement(42)",
        json!([{"value": 42}]),
    )
    .await?;
    for sql in [
        "create temp table eager_named_write(value bigint)",
        "prepare named_insert as insert into eager_named_write values ($1)",
    ] {
        session.query(sql).await?;
    }
    // A named write completes without fetching its receipt.
    session
        .info(&flight::query("execute named_insert(7)"))
        .await?;
    assert_rows(
        &mut session,
        "select value from eager_named_write",
        json!([{"value": 7}]),
    )
    .await?;
    session.close_session().await?;
    fixture.loaded.stop("flight", &address)
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_deadline_ends_a_query_but_not_its_session() -> Result<()> {
    let mut fixture = Fixture::start()?;
    let user = auth::user(USER, &fixture.password);
    let config = fixture.loaded.file(
        "deadline.toml",
        &format!("{user}\n[flight]\nquery_timeout_ms = 25\n"),
    )?;
    let address = fixture.loaded.serve("flight", &config)?;
    let mut session = fixture.session(&address).await?;
    let slow = "select sum(a.i * b.i) from range(1000000) a(i), range(1000000) b(i)";
    let (code, message) = flight::error(&mut session, slow).await?;
    assert_eq!(code, Code::DeadlineExceeded, "{message}");
    assert!(
        message.contains("Flight SQL execution deadline exceeded"),
        "{message}"
    );
    session.query("set query_timeout = 0").await?;
    assert_rows(&mut session, "select 42 as value", json!([{"value": 42}])).await?;
    session.close_session().await?;
    fixture.loaded.stop("flight", &address)
}

#[tokio::test(flavor = "multi_thread")]
async fn listeners_stop_and_restart_independently() -> Result<()> {
    let mut fixture = Fixture::start()?;
    let config = fixture.config.clone();
    let password = fixture.password.clone();
    let connect_pg =
        async |address: &str| pg::connect(address, USER, &password, "duckflight").await;
    let mut flight_address = fixture.loaded.serve("flight", &config)?;
    let pg_address = fixture.loaded.serve("pgwire", &config)?;

    let client = connect_pg(&pg_address).await?;
    pg::rows(
        &client,
        "create temp table pg_survivor as select 31 as value",
    )
    .await?;
    fixture.loaded.stop("flight", &flight_address)?;
    assert_eq!(
        pg::rows(&client, "select value from pg_survivor").await?,
        [["31"]]
    );
    flight_address = fixture.loaded.serve("flight", &config)?;
    let mut session = session(&flight_address, &password).await?;
    assert_rows(&mut session, "select 42 as value", json!([{"value": 42}])).await?;
    drop(client);

    session
        .query("create temp table flight_survivor as select 37 as value")
        .await?;
    fixture.loaded.stop("pgwire", &pg_address)?;
    assert_rows(
        &mut session,
        "select value from flight_survivor",
        json!([{"value": 37}]),
    )
    .await?;
    let pg_address = fixture.loaded.serve("pgwire", &config)?;
    let client = connect_pg(&pg_address).await?;
    assert_eq!(pg::rows(&client, "select 43").await?, [["43"]]);
    session.close_session().await?;
    fixture.loaded.stop("pgwire", &pg_address)?;
    fixture.loaded.stop("flight", &flight_address)
}
