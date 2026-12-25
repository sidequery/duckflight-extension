//! The client the Kubernetes tests run inside the cluster: an external lake writer, and PostgreSQL
//! and Flight SQL assertions against the workers.
//!
//!     lake-client seed|append|verify|verify-updated|idle

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use duckflight_e2e::flight::{self, Tls};
use duckflight_e2e::pg::{self, TlsSession};
use duckflight_e2e::{Host, http, literal, required};
use futures::TryStreamExt;
use rusty_s3::actions::S3Action;
use rusty_s3::{Bucket, Credentials, UrlStyle};
use serde_json::{Value, json};
use tonic::Code;

const QUERY: &str = "select id, amount from lake.analytics.events order by id";
const SERVICE_ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
const WORKERS: &str = "lake-duckflight";

fn certificate() -> Result<String> {
    Ok(std::fs::read_to_string("/run/test/server.crt")?)
}

/// Attach the lake for writing in a DuckDB process of its own, which knows nothing of DuckFlight.
fn lake(catalog: &str) -> Result<Host> {
    let directory = std::env::temp_dir();
    let mut host = Host::start(Path::new("duckdb"), &directory)?;
    host.script(&format!(
        "install httpfs; load httpfs;
         create secret storage (
             type s3, key_id {}, secret {}, region 'us-east-1',
             endpoint 'object-store:8333', url_style 'path', use_ssl false,
             scope 's3://warehouse/{catalog}/'
         )",
        literal(&required("S3_ACCESS_KEY")?),
        literal(&required("S3_SECRET_KEY")?),
    ))?;
    if catalog == "ducklake" {
        host.script(&format!(
            "install postgres; load postgres; install ducklake; load ducklake;
             attach 'ducklake:postgres:host=postgres dbname=ducklake_catalog user=postgres \
             password={}' as lake (data_path 's3://warehouse/ducklake/')",
            required("POSTGRES_PASSWORD")?
        ))?;
        // Force small test rows out of PostgreSQL's inlining optimization: the test must actually
        // exercise S3 Parquet reads, not just catalog metadata reads.
        host.script("call lake.set_option('data_inlining_row_limit', 0)")?;
    } else {
        host.script(
            "install iceberg; load iceberg;
             attach '' as lake (type iceberg, endpoint 'http://iceberg:8181',
                 authorization_type 'none', access_delegation_mode 'none')",
        )?;
    }
    Ok(host)
}

async fn seed(append: bool) -> Result<()> {
    let catalog = required("TEST_CATALOG")?;
    let bucket = Bucket::new(
        "http://object-store:8333".parse()?,
        UrlStyle::Path,
        "warehouse",
        "us-east-1",
    )?;
    let credentials = Credentials::new(required("S3_ACCESS_KEY")?, required("S3_SECRET_KEY")?);
    let storage = http::client(None)?;
    let expiry = Duration::from_secs(60);
    if !append {
        let url = bucket.create_bucket(&credentials).sign(expiry);
        storage.put(url).send().await?.error_for_status()?;
    }
    let mut host = lake(&catalog)?;
    if append {
        host.script("insert into lake.analytics.events values (4, 40)")?;
    } else {
        host.script(
            "create schema lake.analytics;
             create table lake.analytics.events(id bigint, amount bigint);
             insert into lake.analytics.events values (1, 10), (2, 20), (3, 30)",
        )?;
    }
    host.close()?;
    let mut list = bucket.list_objects_v2(Some(&credentials));
    list.with_prefix(format!("{catalog}/"));
    let response = storage.get(list.sign(expiry)).send().await?;
    let objects = response.error_for_status()?.text().await?;
    ensure!(
        objects.contains(".parquet</Key>"),
        "no Parquet objects: {objects}"
    );
    println!("PASS {catalog} external writer committed rows and stored Parquet in S3");
    Ok(())
}

async fn verify(updated: bool) -> Result<()> {
    let catalog = required("TEST_CATALOG")?;
    let host = required("TEST_HOST")?;
    let address = std::env::var("TEST_POD_IP").unwrap_or_default();
    let certificate = certificate()?;
    let amounts: &[i64] = if updated {
        &[10, 20, 30, 40]
    } else {
        &[10, 20, 30]
    };
    let rows = || (1_i64..).zip(amounts);
    let total: i64 = amounts.iter().sum();

    let pod = if address.is_empty() {
        None
    } else {
        Some(address.parse()?)
    };
    let connect = async |password: &str| {
        let config = pg::config(&format!("{host}:5433"), "e2e", password, "lake");
        pg::connect_tls(config, pod, &certificate).await
    };
    let session = connect(&required("CLIENT_PASSWORD")?).await?;
    for (sql, expected) in [
        (
            "select duckflight_visible_database()",
            vec![vec!["lake".to_owned()]],
        ),
        (
            QUERY,
            rows()
                .map(|(id, amount)| vec![id.to_string(), amount.to_string()])
                .collect(),
        ),
        (
            "select sum(amount) from lake.analytics.events",
            vec![vec![total.to_string()]],
        ),
        (
            "select current_setting('enable_external_access')::boolean, \
             current_setting('lock_configuration')::boolean",
            vec![vec!["f".to_owned(), "t".to_owned()]],
        ),
    ] {
        let actual = pg::rows(&session.client, sql).await?;
        ensure!(
            actual == expected,
            "{sql}: expected {expected:?}, got {actual:?}"
        );
    }
    let secrets = [
        "select content from read_text('/run/secrets/duckflight.toml')",
        "select content from read_text('/run/bootstrap/init.sql')",
    ];
    for sql in secrets.into_iter().chain([
        "set enable_external_access=true",
        "insert into lake.analytics.events values (99, 99)",
    ]) {
        pg::error(&session.client, sql).await?;
    }
    ensure!(
        connect("incorrect-password").await.is_err(),
        "PostgreSQL accepted incorrect credentials"
    );

    let endpoint = if address.is_empty() { &host } else { &address };
    let anonymous = flight::Client::connect_tls(&Tls {
        address: format!("{endpoint}:31337"),
        certificate: &certificate,
        name: &host,
    })?;
    let mut client = anonymous.clone().bearer(&required("CLIENT_TOKEN")?);
    let expected: Vec<_> = rows()
        .map(|(id, amount)| json!({"id": id, "amount": amount}))
        .collect();
    let actual = client.query(QUERY).await?;
    ensure!(actual == expected, "expected {expected:?}, got {actual:?}");
    let actual = client
        .query("select sum(amount)::bigint as total from lake.analytics.events")
        .await?;
    ensure!(actual == [json!({"total": total})], "{actual:?}");
    for sql in secrets {
        flight::error(&mut client, sql).await?;
    }
    let mut rejected = anonymous.bearer("incorrect-token");
    let (code, message) = flight::error(&mut rejected, QUERY).await?;
    ensure!(code == Code::Unauthenticated, "{code}: {message}");
    println!(
        "PASS {catalog} TLS PgWire + Flight rows/aggregate, locked policy, secret isolation, \
         readonly catalog and authentication at {endpoint}"
    );
    Ok(())
}

/// The number of worker replicas the idle controller asks for.
async fn replicas() -> Result<u64> {
    let account = |name: &str| std::fs::read_to_string(Path::new(SERVICE_ACCOUNT).join(name));
    let host = required("KUBERNETES_SERVICE_HOST")?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = required("KUBERNETES_SERVICE_PORT_HTTPS")?;
    let namespace = account("namespace")?;
    let deployment: Value = http::client(Some(&account("ca.crt")?))?
        .get(format!(
            "https://{host}:{port}/apis/apps/v1/namespaces/{}/deployments/{WORKERS}",
            namespace.trim()
        ))
        .bearer_auth(account("token")?.trim())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    deployment["spec"]["replicas"]
        .as_u64()
        .context("the deployment's replicas")
}

async fn remains_awake() -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        ensure!(
            replicas().await? == 1,
            "idle controller killed protected activity"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

async fn sleeps() -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if replicas().await? == 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!("worker did not sleep after sessions/results were closed")
}

async fn idle() -> Result<()> {
    let password = required("CLIENT_PASSWORD")?;
    let certificate = certificate()?;
    let wake = Duration::from_secs(120);
    let postgres = async || -> Result<TlsSession> {
        let mut config = pg::config(&format!("{WORKERS}:5433"), "e2e", &password, "duckflight");
        config.connect_timeout(wake);
        tokio::time::timeout(wake, pg::connect_tls(config, None, &certificate)).await?
    };
    ensure!(
        replicas().await? == 0,
        "idle installation must start asleep"
    );

    let TlsSession { client, connection } = postgres().await?;
    ensure!(pg::rows(&client, "select 42").await? == [["42"]]);
    pg::rows(&client, "create temp table retained as select 17 as value").await?;
    remains_awake().await?;
    ensure!(pg::rows(&client, "select value from retained").await? == [["17"]]);
    // Exceed socket buffers without exhausting a 1GiB test worker.
    let parameters: [i64; 0] = [];
    let stream = client
        .query_raw("select range from range(1000000)", parameters)
        .await?;
    let mut stream = Box::pin(stream);
    let first = stream.try_next().await?.context("a first row")?;
    ensure!(first.get::<_, i64>(0) == 0);
    remains_awake().await?;
    let second = stream.try_next().await?.context("a second row")?;
    ensure!(second.get::<_, i64>(0) == 1);
    // An abrupt disconnect ends the pending result.
    connection.abort();
    drop((stream, client));
    sleeps().await?;
    println!("PASS PostgreSQL: cold wake, idle session and active result survive, then sleep");

    let connect = || {
        let client = flight::Client::connect_tls(&Tls {
            address: format!("{WORKERS}:31337"),
            certificate: &certificate,
            name: WORKERS,
        })?;
        anyhow::Ok(client.timeout(wake))
    };
    let mut first = connect()?;
    first.authenticate("e2e", &password).await?;
    first
        .execute("create temp table retained as select 23 as value")
        .await?;
    let retained = "select value from retained";
    let pending = first.info(&flight::query(retained)).await?;
    // Closing a channel does not close the handshake session or its ticket.
    let mut client = connect()?.session_of(&first);
    drop(first);
    remains_awake().await?;
    let batches: Vec<_> = client.stream(&pending).await?.try_collect().await?;
    ensure!(flight::rows(&batches)? == [json!({"value": 23})]);
    ensure!(client.query(retained).await? == [json!({"value": 23})]);
    let info = client
        .info(&flight::query("select range from range(1000000)"))
        .await?;
    let mut stream = client.stream(&info).await?;
    for wait in [true, false] {
        let batch = stream.try_next().await?.context("an active stream")?;
        ensure!(batch.num_rows() > 0);
        if wait {
            remains_awake().await?;
        }
    }
    drop(stream);
    client.close_session().await?;
    drop(client);
    sleeps().await?;
    println!(
        "PASS Flight: cold wake, detached session/ticket and active stream survive, \
         CloseSession allows sleep"
    );

    let session = postgres().await?;
    ensure!(pg::rows(&session.client, "select 77").await? == [["77"]]);
    drop(session);
    sleeps().await?;
    println!("PASS repeated wake after zero workers; idle probes did not prevent sleep");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("seed") => seed(false).await,
        Some("append") => seed(true).await,
        Some("verify") => verify(false).await,
        Some("verify-updated") => verify(true).await,
        Some("idle") => idle().await,
        _ => bail!("usage: lake-client seed|append|verify|verify-updated|idle"),
    }
}
