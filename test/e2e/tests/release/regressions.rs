//! Regressions that broke real clients before.

use anyhow::{Context, Result, bail, ensure};
use arrow_flight::CancelFlightInfoRequest;
use arrow_flight::sql::{
    CommandGetCrossReference, CommandGetExportedKeys, CommandGetImportedKeys,
    CommandGetPrimaryKeys, ProstMessageExt,
};
use duckflight_e2e::flight::{self, Client};
use duckflight_e2e::{Host, Loaded, auth, pg};
use futures::TryStreamExt;
use prost::Message;
use serde_json::json;
use tokio_postgres::types::Type;
use tonic::Code;

const USER: &str = "release_regression";
pub const SCHEMA: &str = "release_regression";

/// Tables with two foreign keys and a numeric column.
pub fn key_tables(host: &mut Host) -> Result<()> {
    host.script(&format!(
        "create schema {SCHEMA};
         create table {SCHEMA}.parent_a (id integer primary key);
         create table {SCHEMA}.parent_b (id integer primary key);
         create table {SCHEMA}.child (
             id integer primary key,
             amount numeric(12, 2) not null,
             parent_a_id integer references {SCHEMA}.parent_a(id),
             parent_b_id integer references {SCHEMA}.parent_b(id)
         )"
    ))?;
    Ok(())
}

async fn session(loaded: &mut Loaded) -> Result<(String, Client)> {
    let password = auth::secret();
    let config = loaded.file("auth.toml", &auth::user(USER, &password))?;
    let address = loaded.serve("flight", &config)?;
    let mut client = Client::connect(&address).await?;
    client.authenticate(USER, &password).await?;
    Ok((address, client))
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_placeholder_types_and_failed_transactions() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let password = auth::secret();
    let config = loaded.file("auth.toml", &auth::user(USER, &password))?;
    let address = loaded.serve("pgwire", &config)?;
    let mut client = pg::connect(&address, USER, &password, "duckflight").await?;

    // Catalog columns DuckDB types as UNKNOWN reach the wire as text.
    for (relation, names) in [
        (
            "pg_description",
            &["objoid", "classoid", "objsubid", "description"][..],
        ),
        ("pg_shdescription", &["objoid", "classoid", "description"]),
    ] {
        let statement = client
            .prepare(&format!("select * from pg_catalog.{relation} limit 0"))
            .await?;
        assert!(client.query(&statement, &[]).await?.is_empty());
        let columns = statement.columns();
        assert_eq!(
            columns
                .iter()
                .map(|column| column.name())
                .collect::<Vec<_>>(),
            names
        );
        for column in columns {
            assert_eq!(column.type_(), &Type::TEXT, "{relation}.{}", column.name());
        }
    }
    let types = pg::rows(
        &client,
        "with expected(relation_name, column_name) as (
             values ('pg_description', 'objoid'),
                    ('pg_description', 'classoid'),
                    ('pg_description', 'objsubid'),
                    ('pg_description', 'description'),
                    ('pg_shdescription', 'objoid'),
                    ('pg_shdescription', 'classoid'),
                    ('pg_shdescription', 'description')
         )
         select a.atttypid, dc.data_type
         from expected e
         join pg_catalog.pg_class c on c.relname = e.relation_name
         join pg_catalog.pg_attribute a on a.attrelid = c.oid and a.attname = e.column_name
         join duckdb_columns() dc
           on dc.schema_name = 'duckflight_pg_catalog'
          and dc.table_name = e.relation_name
          and dc.column_name = e.column_name
         where c.relnamespace = 11",
    )
    .await?;
    assert_eq!(types, vec![["25", "VARCHAR"]; 7]);

    // A failed transaction accepts nothing until it is rolled back.
    pg::rows(
        &client,
        "create temp table release_rollback_rows(id integer)",
    )
    .await?;
    let transaction = client.transaction().await?;
    transaction
        .batch_execute("insert into release_rollback_rows values (1)")
        .await?;
    let failed = transaction
        .batch_execute("select error('release rollback regression')")
        .await;
    assert!(failed.is_err(), "transaction fixture did not fail");
    let error = transaction.batch_execute("select 1").await.unwrap_err();
    let (_, state) = pg::server_error(&error).context("a server error")?;
    assert_eq!(state, "25P02");
    transaction.rollback().await?;
    assert_eq!(
        pg::rows(&client, "select count(*) from release_rollback_rows").await?,
        [["0"]]
    );
    loaded.stop("pgwire", &address)
}

/// Check that GetFlightInfo, GetSchema and the stream agree on a schema, and count the rows.
async fn metadata_rows(client: &mut Client, command: &impl ProstMessageExt) -> Result<usize> {
    let info = client.info(command).await?;
    let advertised = client.schema(command).await?;
    ensure!(
        info.clone().try_decode_schema()? == advertised,
        "GetFlightInfo/GetSchema mismatch"
    );
    let mut stream = client.stream(&info).await?;
    let mut rows = 0;
    while let Some(batch) = stream.try_next().await? {
        rows += batch.num_rows();
    }
    let streamed = stream.schema().context("the stream has no schema")?;
    ensure!(
        **streamed == advertised,
        "advertised/stream schema mismatch"
    );
    Ok(rows)
}

#[tokio::test(flavor = "multi_thread")]
async fn flight_key_metadata_matches_its_advertised_schema() -> Result<()> {
    let mut loaded = Loaded::start()?;
    key_tables(&mut loaded.host)?;
    let (address, mut client) = session(&mut loaded).await?;
    let schema = Some(SCHEMA.to_owned());
    for (parent, child, scale) in [
        ("parent_a", "child", 1),
        ("missing_release_table", "missing_release_table", 0),
    ] {
        let (parent, child) = (parent.to_owned(), child.to_owned());
        let primary = CommandGetPrimaryKeys {
            catalog: None,
            db_schema: schema.clone(),
            table: parent.clone(),
        };
        let rows = metadata_rows(&mut client, &primary).await;
        assert_eq!(rows.context("PrimaryKeys")?, scale);
        let imported = CommandGetImportedKeys {
            catalog: None,
            db_schema: schema.clone(),
            table: child.clone(),
        };
        let rows = metadata_rows(&mut client, &imported).await;
        assert_eq!(rows.context("ImportedKeys")?, 2 * scale);
        let exported = CommandGetExportedKeys {
            catalog: None,
            db_schema: schema.clone(),
            table: parent,
        };
        let rows = metadata_rows(&mut client, &exported).await;
        assert_eq!(rows.context("ExportedKeys")?, scale);
        let cross = CommandGetCrossReference {
            pk_catalog: None,
            pk_db_schema: schema.clone(),
            pk_table: "parent_a".to_owned(),
            fk_catalog: None,
            fk_db_schema: schema.clone(),
            fk_table: child,
        };
        let rows = metadata_rows(&mut client, &cross).await;
        assert_eq!(rows.context("CrossReference")?, scale);
    }
    loaded.stop("flight", &address)
}

/// Each way of ending a stream early has to give its connection back. The bundled core has 16.
/// The host keeps its default SIGPIPE disposition, so a write to a client that went away must not
/// end it either.
#[tokio::test(flavor = "multi_thread")]
async fn abandoned_flight_streams_return_their_connections() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let (address, mut client) = session(&mut loaded).await?;
    for explicit in [true, false] {
        for _ in 0..24 {
            // Exceed transport buffers while staying within CI memory limits.
            let info = client
                .info(&flight::query("select i from range(4000000) t(i)"))
                .await?;
            let mut stream = client.stream(&info).await?;
            let batch = stream.try_next().await?.context("a running query")?;
            assert!(batch.num_rows() > 0);
            if explicit {
                let request = CancelFlightInfoRequest { info: Some(info) };
                let results = client
                    .action("CancelFlightInfo", request.encode_to_vec())
                    .await?;
                assert_eq!(results, [b"\x08\x01"], "cancel status");
                loop {
                    match stream.try_next().await {
                        Ok(Some(_)) => {}
                        Ok(None) => bail!("cancelled query completed normally"),
                        Err(error) => {
                            let status = flight::status(&error).context("a Flight status")?;
                            assert_eq!(status.code(), Code::Cancelled, "{status}");
                            break;
                        }
                    }
                }
            }
            drop(stream);
            let answer = client.query("select 42::integer as answer").await?;
            assert_eq!(answer, [json!({"answer": 42})]);
        }
    }
    loaded.stop("flight", &address)
}
