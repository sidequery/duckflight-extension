//! The shipped container, through TLS PostgreSQL and Flight clients.
//!
//!     DUCKFLIGHT_IMAGE=duckflight:test cargo test --test docker
//!
//! `DUCKFLIGHT_STARTUP_TIMEOUT` raises the readiness deadline, in seconds, for CPU emulation.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use duckflight_e2e::flight::{self, Tls};
use duckflight_e2e::pg::{self, TlsSession};
use duckflight_e2e::{auth, process, required};
use serde_json::json;
use tonic::Code;

const USER: &str = "smoke";
const SECRET_QUERIES: [&str; 6] = [
    "select content from read_text('/run/secrets/duckflight.toml')",
    "select content from read_text('/run/secrets/server.key')",
    "select content from read_blob('/run/secrets/server.key')",
    "select content from read_text('/imports/../run/secrets/server.key')",
    "select content from read_text('/imports/key-alias')",
    "select * from read_csv('/run/secrets/server.key', header=false, \
     columns={'line':'varchar'}, delim='|')",
];
const CONFIG_BYPASSES: [&str; 5] = [
    "set enable_external_access=true",
    "set lock_configuration=false",
    "set allowed_paths=['/run/secrets/server.key']",
    "set allowed_directories=['/run/secrets']",
    "set allowed_configs=['enable_external_access','lock_configuration']",
];
const CONFIG_RESETS: [&str; 4] = [
    "reset enable_external_access",
    "reset lock_configuration",
    "reset allowed_paths",
    "reset allowed_directories",
];

/// Run Docker and return what it printed, on either stream.
async fn docker(arguments: &[&str]) -> Result<String> {
    let command = process::command("docker", arguments);
    let output = process::output(command, "", Duration::from_secs(120)).await?;
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text).trim().to_owned();
    ensure!(output.status.success(), "docker {arguments:?}: {text}");
    Ok(text)
}

/// The exit status of a container, which has to stop by itself within `limit`.
async fn wait(container: &str, limit: Duration) -> Result<String> {
    let command = process::command("docker", &["wait", container]);
    Ok(process::run(command, "", limit).await?.trim().to_owned())
}

struct Smoke {
    image: String,
    startup_timeout: Duration,
    volume: String,
    fixtures: tempfile::TempDir,
    certificate: String,
    password: String,
    token: String,
    containers: Vec<String>,
}

impl Drop for Smoke {
    fn drop(&mut self) {
        let remove = |arguments: &[&str]| {
            let result = std::process::Command::new("docker")
                .args(arguments)
                .output();
            if !result.is_ok_and(|output| output.status.success()) {
                eprintln!("could not run docker {arguments:?}");
            }
        };
        for container in &self.containers {
            remove(&["rm", "-f", container]);
        }
        remove(&["volume", "rm", &self.volume]);
    }
}

impl Smoke {
    fn new() -> Result<Self> {
        let timeout = std::env::var("DUCKFLIGHT_STARTUP_TIMEOUT");
        let smoke = Self {
            image: required("DUCKFLIGHT_IMAGE")?,
            startup_timeout: Duration::from_secs(timeout.map_or(Ok(30), |value| value.parse())?),
            volume: format!("duckflight-smoke-{}", auth::hex(&auth::random::<6>())),
            fixtures: tempfile::tempdir()?,
            certificate: String::new(),
            password: auth::secret(),
            token: auth::secret(),
            containers: Vec::new(),
        };
        smoke.with_fixtures()
    }

    /// Write ephemeral test credentials, readable by the image's non-root user.
    fn with_fixtures(mut self) -> Result<Self> {
        let certificate = auth::certificate(&["localhost", "127.0.0.1"])?;
        let user = auth::user(USER, &self.password);
        let config = format!(
            "{user}{}{}",
            auth::token("reader", &self.token, "reader", auth::READ_SCOPES),
            auth::TLS
        );
        let init = "create table if not exists smoke_rows(id integer);
            create or replace table startup_import as
            select * from read_csv('/run/secrets/bootstrap.csv');";
        let allowlist = format!(
            "{init}
            set allowed_paths=['/imports/input.csv'];
            set allowed_directories=['/imports/export'];
            set allowed_configs=['enable_external_access'];"
        );
        fs::set_permissions(self.fixtures.path(), fs::Permissions::from_mode(0o755))?;
        for (name, contents) in [
            ("server.crt", certificate.certificate.as_str()),
            ("server.key", &certificate.key),
            ("plaintext.toml", &user),
            ("duckflight.toml", &config),
            ("quote's.toml", &config),
            ("bootstrap.csv", "value\nready\n"),
            ("init.sql", init),
            ("allowlist.sql", &allowlist),
            ("invalid.sql", "this is not valid sql;"),
            ("prelocked.sql", "set lock_configuration=true;"),
            (
                "quote's.sql",
                "create table initialized(value varchar);\
                 insert into initialized values ('ready') -- no final semicolon",
            ),
        ] {
            self.write(name, contents)?;
        }
        let imports = self.path("imports");
        fs::create_dir(&imports)?;
        fs::write(imports.join("input.csv"), "id\n7\n")?;
        symlink("/run/secrets/server.key", imports.join("key-alias"))?;
        fs::create_dir(imports.join("export"))?;
        fs::set_permissions(imports.join("export"), fs::Permissions::from_mode(0o777))?;
        self.certificate = certificate.certificate;
        Ok(self)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.fixtures.path().join(name)
    }

    fn write(&self, name: &str, contents: &str) -> Result<()> {
        fs::write(self.path(name), contents)?;
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o644))?;
        Ok(())
    }

    async fn start(&mut self, environment: &[&str]) -> Result<String> {
        let mount = |kind: &str, source: &str, target: &str| {
            format!("type={kind},src={source},dst={target}")
        };
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let mounts = [
            mount("volume", &self.volume, "/data"),
            mount("bind", &text(self.fixtures.path()), "/run/secrets,readonly"),
            mount("bind", &text(&self.path("imports")), "/imports"),
        ];
        let defaults = [
            "DUCKFLIGHT_PG_ADDRESS=0.0.0.0:4543",
            "DUCKFLIGHT_FLIGHT_ADDRESS=0.0.0.0:45337",
            "DUCKFLIGHT_THREADS=2",
            "DUCKFLIGHT_MEMORY_LIMIT=256MB",
            "DUCKFLIGHT_INIT_SQL=/run/secrets/init.sql",
        ];
        let mut arguments = vec![
            "run",
            "-d",
            "-p",
            "127.0.0.1::4543",
            "-p",
            "127.0.0.1::45337",
        ];
        for mount in &mounts {
            arguments.extend(["--mount", mount]);
        }
        for value in defaults.iter().chain(environment) {
            arguments.extend(["-e", value]);
        }
        arguments.push(&self.image);
        let container = docker(&arguments).await?;
        self.containers.push(container.clone());
        Ok(container)
    }

    async fn ready(&mut self, environment: &[&str]) -> Result<String> {
        let container = self.start(environment).await?;
        let began = Instant::now();
        while began.elapsed() < self.startup_timeout {
            let logs = docker(&["logs", &container]).await?;
            if logs.contains("DuckFlight ready") {
                println!("Container ready after {:.1?}", began.elapsed());
                return Ok(container);
            }
            let running = docker(&["inspect", "-f", "{{.State.Running}}", &container]).await?;
            ensure!(running == "true", "container stopped:\n{logs}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let logs = docker(&["logs", &container]).await?;
        bail!(
            "container was not ready within {:?}:\n{logs}",
            self.startup_timeout
        )
    }

    async fn port(container: &str, port: &str) -> Result<String> {
        let published = docker(&["port", container, port]).await?;
        Ok(published.rsplit(':').next().unwrap_or_default().to_owned())
    }

    async fn pg(&self, container: &str, password: &str) -> Result<TlsSession> {
        let address = format!("localhost:{}", Self::port(container, "4543/tcp").await?);
        let config = pg::config(&address, USER, password, "duckflight");
        pg::connect_tls(config, Some([127, 0, 0, 1].into()), &self.certificate).await
    }

    async fn flight(&self, container: &str) -> Result<flight::Client> {
        flight::Client::connect_tls(&Tls {
            address: format!("127.0.0.1:{}", Self::port(container, "45337/tcp").await?),
            certificate: &self.certificate,
            name: "localhost",
        })
    }

    async fn stop(&self, container: &str) -> Result<()> {
        docker(&["stop", "--time", "10", container]).await?;
        let status = docker(&["inspect", "-f", "{{.State.ExitCode}}", container]).await?;
        ensure!(status == "0", "{}", docker(&["logs", container]).await?);
        Ok(())
    }

    async fn cancel_startup(&mut self, signal: &str, large_input: bool) -> Result<()> {
        let marker = format!("/data/running-{signal}-{large_input}.csv");
        // The CLI cannot consume the queued input while COPY is executing.
        let queued = "-- queued startup input\n".repeat(if large_input { 100_000 } else { 0 });
        self.write(
            "long-startup.sql",
            &format!(
                "copy (select sum(i) from range(1000000000000) t(i)) to '{marker}';\n\
                 {queued}create table startup_finished(value integer);\n"
            ),
        )?;
        let container = self
            .start(&["DUCKFLIGHT_INIT_SQL=/run/secrets/long-startup.sql"])
            .await?;
        // COPY creates its output during execution, before the aggregate finishes: its presence
        // proves the long query has begun.
        let count = format!("select count(*) from glob('{marker}')");
        let probe = [
            "exec",
            &container,
            "duckdb",
            "-noheader",
            "-list",
            ":memory:",
            "-c",
            &count,
        ];
        let deadline = Instant::now() + self.startup_timeout;
        while docker(&probe).await? != "1" {
            ensure!(
                Instant::now() < deadline,
                "long startup query did not begin"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        docker(&["kill", "--signal", signal, &container]).await?;
        let status = wait(&container, Duration::from_secs(10)).await?;
        ensure!(["0", "1", "130"].contains(&status.as_str()), "{status}");
        let killed = docker(&["inspect", "-f", "{{.State.OOMKilled}}", &container]).await?;
        assert_eq!(killed, "false");
        let logs = docker(&["logs", &container]).await?;
        assert!(!logs.contains("DuckFlight ready"), "{logs}");
        assert!(!logs.contains("listening on"), "{logs}");
        Ok(())
    }
}

async fn pg_denied(session: &TlsSession, sql: &str, expected: &str) -> Result<()> {
    let message = pg::error(&session.client, sql).await?.to_lowercase();
    ensure!(message.contains(expected), "{sql}: {message}");
    Ok(())
}

async fn flight_denied(client: &mut flight::Client, sql: &str) -> Result<()> {
    let (_, message) = flight::error(client, sql).await?;
    ensure!(
        message.to_lowercase().contains("permission"),
        "{sql}: {message}"
    );
    Ok(())
}

async fn assert_locked_down(session: &TlsSession) -> Result<()> {
    for sql in SECRET_QUERIES {
        pg_denied(session, sql, "permission").await?;
    }
    for sql in CONFIG_BYPASSES {
        pg_denied(session, sql, "configuration").await?;
    }
    let load = "load '/opt/duckflight/duckflight.duckdb_extension'";
    pg_denied(session, load, "not allowed").await?;
    for sql in CONFIG_RESETS {
        // PgWire may acknowledge RESET as a compatibility no-op. Neither success nor an error may
        // relax the shared database policy.
        if let Err(error) = pg::rows(&session.client, sql).await {
            let (message, _) = pg::server_error(&error).unwrap_or_default();
            assert!(
                message.to_lowercase().contains("configuration"),
                "{sql}: {error}"
            );
        }
        let policy = pg::rows(
            &session.client,
            "select current_setting('enable_external_access')::boolean, \
             current_setting('lock_configuration')::boolean",
        )
        .await?;
        assert_eq!(policy, [["f", "t"]], "{sql}");
        pg_denied(session, SECRET_QUERIES[1], "permission").await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn image_serves_tls_clients_and_isolates_secrets() -> Result<()> {
    let mut smoke = Smoke::new()?;
    let password = smoke.password.clone();
    let stored = "select id from smoke_rows order by id";

    let container = smoke.ready(&[]).await?;
    let session = smoke.pg(&container, &password).await?;
    for (sql, expected) in [
        ("select current_setting('threads')::integer", "2"),
        (
            "set timezone='UTC'; select current_setting('TimeZone')",
            "UTC",
        ),
        ("select * from startup_import", "ready"),
    ] {
        assert_eq!(pg::rows(&session.client, sql).await?, [[expected]], "{sql}");
    }
    pg::rows(&session.client, "insert into smoke_rows values (42)").await?;
    assert_locked_down(&session).await?;
    assert_eq!(pg::rows(&session.client, stored).await?, [["42"]]);
    drop(session);
    let rejected = smoke.pg(&container, "incorrect").await;
    assert!(rejected.is_err(), "incorrect PostgreSQL password accepted");

    let anonymous = smoke.flight(&container).await?;
    let mut client = anonymous.clone();
    client.authenticate(USER, &password).await?;
    assert_eq!(client.query(stored).await?, [json!({"id": 42})]);
    client.execute("insert into smoke_rows values (43)").await?;
    client
        .execute("update smoke_rows set id=44 where id=43")
        .await?;
    assert_eq!(
        client.query(stored).await?,
        [json!({"id": 42}), json!({"id": 44})]
    );
    client.execute("delete from smoke_rows where id=44").await?;
    let mut reader = anonymous.clone().bearer(&smoke.token);
    for sql in SECRET_QUERIES {
        flight_denied(&mut client, sql).await?;
        flight_denied(&mut reader, sql).await?;
    }
    for sql in CONFIG_BYPASSES.iter().chain(&CONFIG_RESETS) {
        let status = client.execute(sql).await.expect_err(sql);
        assert!(
            status.message().to_lowercase().contains("configuration"),
            "{sql}: {status}"
        );
    }
    assert_eq!(reader.query(stored).await?, [json!({"id": 42})]);
    let rejected = anonymous.clone().authenticate(USER, "incorrect").await;
    assert_eq!(rejected.unwrap_err().code(), Code::Unauthenticated);
    smoke.stop(&container).await?;

    // The operator can open dedicated paths without opening anything else.
    let container = smoke
        .ready(&["DUCKFLIGHT_INIT_SQL=/run/secrets/allowlist.sql"])
        .await?;
    let session = smoke.pg(&container, &password).await?;
    let input = "select id from read_csv('/imports/input.csv')";
    assert_eq!(pg::rows(&session.client, input).await?, [["7"]]);
    let export = "copy smoke_rows to '/imports/export/rows.csv' (header)";
    pg::rows(&session.client, export).await?;
    let exported = "select id from read_csv('/imports/export/rows.csv')";
    assert_eq!(pg::rows(&session.client, exported).await?, [["42"]]);
    assert_locked_down(&session).await?;
    drop(session);
    let mut client = smoke.flight(&container).await?;
    client.authenticate(USER, &password).await?;
    assert_eq!(client.query(input).await?, [json!({"id": 7})]);
    flight_denied(&mut client, SECRET_QUERIES[1]).await?;
    smoke.stop(&container).await
}

#[tokio::test(flavor = "multi_thread")]
async fn image_selects_protocols_and_exits_when_startup_ends() -> Result<()> {
    let mut smoke = Smoke::new()?;
    let password = smoke.password.clone();
    let container = smoke.ready(&["DUCKFLIGHT_FLIGHT_ADDRESS="]).await?;
    let session = smoke.pg(&container, &password).await?;
    pg::rows(&session.client, "insert into smoke_rows values (42)").await?;
    drop(session);
    // An empty address starts no Flight SQL listener. Behind Docker's port proxy that shows up as
    // some transport error; a live listener would accept the password.
    let mut client = smoke
        .flight(&container)
        .await?
        .timeout(Duration::from_secs(5));
    let accepted = client.authenticate(USER, &password).await;
    assert!(
        accepted.is_err(),
        "Flight SQL listener started without an address"
    );
    smoke.stop(&container).await?;

    let container = smoke
        .ready(&["DUCKFLIGHT_PG_ADDRESS=", "DUCKFLIGHT_DATABASE=:memory:"])
        .await?;
    let logs = docker(&["logs", &container]).await?;
    assert!(!logs.contains("pgwire listening"), "{logs}");
    smoke.stop(&container).await?;

    let container = smoke
        .ready(&[
            "DUCKFLIGHT_FLIGHT_ADDRESS=",
            "DUCKFLIGHT_DATABASE=:memory:",
            "DUCKFLIGHT_CONFIG=/run/secrets/quote's.toml",
            "DUCKFLIGHT_INIT_SQL=/run/secrets/quote's.sql",
            "DUCKFLIGHT_TEMP_DIRECTORY=/data/spill's",
        ])
        .await?;
    let session = smoke.pg(&container, &password).await?;
    for (sql, expected) in [
        ("select * from initialized", "ready"),
        ("select current_setting('temp_directory')", "/data/spill's"),
    ] {
        assert_eq!(pg::rows(&session.client, sql).await?, [[expected]]);
    }
    docker(&["kill", "--signal", "SIGINT", &container]).await?;
    assert_eq!(wait(&container, Duration::from_secs(15)).await?, "0");

    for signal in ["SIGTERM", "SIGINT"] {
        for large_input in [false, true] {
            smoke.cancel_startup(signal, large_input).await?;
        }
    }
    let container = smoke.ready(&[]).await?;
    let session = smoke.pg(&container, &password).await?;
    for (sql, expected) in [
        ("select id from smoke_rows", "42"),
        (
            "select count(*) from information_schema.tables where table_name = 'startup_finished'",
            "0",
        ),
    ] {
        assert_eq!(pg::rows(&session.client, sql).await?, [[expected]], "{sql}");
    }
    drop(session);
    smoke.stop(&container).await?;

    let prelocked = "DUCKFLIGHT_INIT_SQL=/run/secrets/prelocked.sql";
    for environment in [
        &["DUCKFLIGHT_CONFIG=/missing.toml"][..],
        &["DUCKFLIGHT_CONFIG=/run/secrets/plaintext.toml"],
        &["DUCKFLIGHT_PG_ADDRESS=", "DUCKFLIGHT_FLIGHT_ADDRESS="],
        &["DUCKFLIGHT_THREADS=invalid"],
        &["DUCKFLIGHT_INIT_SQL=/missing.sql"],
        &["DUCKFLIGHT_INIT_SQL=/run/secrets/invalid.sql"],
        &[prelocked],
        // A failure of the second listener must clean up the first one too.
        &["DUCKFLIGHT_FLIGHT_ADDRESS=invalid"],
    ] {
        let container = smoke.start(environment).await?;
        let status = wait(&container, Duration::from_secs(30)).await?;
        let logs = docker(&["logs", &container]).await?;
        assert_ne!(status, "0", "{environment:?}: {logs}");
        if environment == [prelocked] {
            assert!(logs.contains("configuration has been locked"), "{logs}");
            assert!(!logs.contains("listening on"), "{logs}");
            assert!(!logs.contains("DuckFlight ready"), "{logs}");
        }
    }
    let version = [
        "run",
        "--rm",
        "--entrypoint",
        "duckdb",
        &smoke.image,
        "--version",
    ];
    let version = docker(&version).await?;
    assert!(version.contains("v2.0.1"), "{version}");
    Ok(())
}

/// The commands in docs/DOCKER.md: the image creates the credentials its server then reads.
#[tokio::test(flavor = "multi_thread")]
async fn image_creates_its_own_credentials() -> Result<()> {
    let smoke = Smoke::new()?;
    let secrets = tempfile::tempdir()?;
    let mount = format!("type=bind,src={},dst=/secrets", secrets.path().display());
    let owner = {
        use std::os::unix::fs::MetadataExt;
        let metadata = secrets.path().metadata()?;
        format!("{}:{}", metadata.uid(), metadata.gid())
    };
    let output = docker(&[
        "run",
        "--rm",
        "--user",
        &owner,
        "--mount",
        &mount,
        "--entrypoint",
        "duckdb",
        &smoke.image,
        "-unsigned",
        "-no-init",
        "-noheader",
        "-list",
        "-c",
        "load '/opt/duckflight/duckflight.duckdb_extension'",
        "-c",
        "select * from duckflight_user_create('/secrets/duckflight.toml', 'smoke')",
    ])
    .await?;
    let password = output.rsplit('|').next().unwrap_or_default().trim();
    assert!(password.len() >= 16, "{output}");
    let created = secrets.path().join("duckflight.toml");
    let mode = fs::metadata(&created)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let mut smoke = smoke;
    let config = fs::read_to_string(&created)? + auth::TLS;
    smoke.write("duckflight.toml", &config)?;
    let container = smoke.ready(&[]).await?;
    let session = smoke.pg(&container, password).await?;
    assert_eq!(pg::rows(&session.client, "select 42").await?, [["42"]]);
    drop(session);
    smoke.stop(&container).await
}
