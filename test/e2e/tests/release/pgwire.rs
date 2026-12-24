//! PostgreSQL sessions connected to an attached database.

use anyhow::Result;
use duckflight_e2e::{Loaded, auth, pg};
use tokio_postgres::Client;
use tokio_postgres::types::Type;

const USER: &str = "attached_test";
const DATABASES: &str = "
    create schema analytics;
    create table analytics.revenue as select 7 as id;
    attach ':memory:' as lake_atm;
    create schema lake_atm.analytics;
    create table lake_atm.analytics.revenue as select 42 as id;
    attach ':memory:' as lake_atm_views;
    create schema lake_atm_views.events;
    create view lake_atm_views.events.revenue_view as select id from lake_atm.analytics.revenue";
const CROSS_CATALOG_JOIN: &str = "select v.id, t.id from lake_atm_views.events.revenue_view v \
     join analytics.revenue t on true";

async fn connect(address: &str, password: &str) -> Result<Client> {
    Ok(pg::connect(address, USER, password, "lake_atm").await?)
}

/// Run a query with one integer parameter through the extended protocol.
async fn prepared(client: &Client, sql: &str, parameter: i32) -> Result<Vec<Vec<i32>>> {
    let statement = client.prepare_typed(sql, &[Type::INT4]).await?;
    let rows = client.query(&statement, &[&parameter]).await?;
    Ok(rows
        .iter()
        .map(|row| (0..row.len()).map(|index| row.get(index)).collect())
        .collect())
}

async fn assert_rejected(client: &Client, sql: &str) {
    let error = pg::rows(client, sql).await.expect_err(sql);
    let (message, state) = pg::server_error(&error).expect("a server error");
    assert_eq!(state, "3D000", "{sql}: {message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn attached_database_resolves_two_part_names_and_metadata() -> Result<()> {
    let mut loaded = Loaded::start()?;
    assert_eq!(
        loaded.host.row(
            "select loaded, abi_version::bigint from duckflight_core_status()",
            &[]
        )?,
        [serde_json::json!(true), serde_json::json!(1)]
    );
    loaded.host.script(DATABASES)?;
    let password = auth::secret();
    let config = loaded.file("auth.toml", &auth::user(USER, &password))?;
    let address = loaded.serve("pgwire", &config)?;
    let client = connect(&address, &password).await?;

    pg::rows(&client, "set statement_timeout = 10000").await?;
    pg::rows(&client, "set search_path = pg_catalog").await?;
    for sql in [
        r#"select id from "analytics"."revenue" limit 100"#,
        "select analytics.revenue.id from analytics.revenue",
        "with sample as (select id from analytics.revenue) select id from sample",
    ] {
        assert_eq!(pg::rows(&client, sql).await?, [["42"]], "{sql}");
    }
    assert_eq!(
        prepared(
            &client,
            "select id from analytics.revenue where id = $1",
            42
        )
        .await?,
        [[42]]
    );
    assert_eq!(
        pg::rows(
            &client,
            "select column_name from information_schema.columns \
             where table_schema = 'analytics' and table_name = 'revenue' order by ordinal_position"
        )
        .await?,
        [["id"]]
    );
    assert_eq!(
        pg::rows(
            &client,
            r#"select array_upper(array[1, 2], 1), pg_catalog.array_lower(array[1, 2], 1),
               quote_nullable(null), quote_nullable('hi'), btrim(' x ')
               where quote_ident('order') in (select '"order"')"#
        )
        .await?,
        [["2", "1", "NULL", "'hi'", "x"]]
    );
    assert_eq!(
        pg::rows(
            &client,
            "select n from generate_series(array_lower(array[1, 2], 1), \
             array_upper(array[1, 2], 1)) as series(n)"
        )
        .await?,
        [["1"], ["2"]]
    );
    assert_eq!(pg::rows(&client, "select 1").await?, [["1"]]);
    loaded.stop("pgwire", &address)
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_catalog_reads_are_opt_in() -> Result<()> {
    let mut loaded = Loaded::start()?;
    loaded.host.script(DATABASES)?;
    let password = auth::secret();
    let user = auth::user(USER, &password);

    let config = loaded.file(
        "enabled.toml",
        &format!("[pgwire]\ncross_catalog_reads = true\n{user}"),
    )?;
    let address = loaded.serve("pgwire", &config)?;
    let client = connect(&address, &password).await?;
    assert_eq!(pg::rows(&client, CROSS_CATALOG_JOIN).await?, [["42", "42"]]);
    assert_eq!(
        prepared(
            &client,
            &format!("{CROSS_CATALOG_JOIN} where v.id = $1"),
            42
        )
        .await?,
        [[42, 42]]
    );
    // Two-part names still resolve in the connected database, not the host's.
    let own = "select id from analytics.revenue";
    assert_eq!(pg::rows(&client, own).await?, [["42"]]);
    assert_rejected(&client, "select id from not_attached.events.revenue_view").await;
    assert_rejected(
        &client,
        "create table analytics.copied as select id from lake_atm_views.events.revenue_view",
    )
    .await;
    loaded.stop("pgwire", &address)?;

    let config = loaded.file("disabled.toml", &user)?;
    let address = loaded.serve("pgwire", &config)?;
    let client = connect(&address, &password).await?;
    assert_rejected(&client, CROSS_CATALOG_JOIN).await;
    assert_eq!(pg::rows(&client, own).await?, [["42"]]);
    loaded.stop("pgwire", &address)
}
