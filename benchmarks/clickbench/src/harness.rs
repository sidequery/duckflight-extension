//! Installing, serving, loading and querying the benchmark's database.

use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use arrow_array::{Array, RecordBatch};
use arrow_cast::display::{ArrayFormatter, FormatOptions};
use arrow_flight::sql::client::FlightSqlServiceClient;
use futures::TryStreamExt;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use signal_hook::consts::{SIGINT, SIGTERM};
use tonic::transport::{Channel, Endpoint};

pub const RELEASE: &str = "v0.1.12";
pub const DUCKDB_VERSION: &str = "1.5.6";
pub const EXPECTED_ROWS: u64 = 99_997_497;
const USER: &str = "clickbench";

struct Assets {
    platform: &'static str,
    extension_sha256: &'static str,
    cli: &'static str,
    cli_sha256: &'static str,
}

const OSX_CLI_SHA256: &str = "80a80c68736bd7dea53e8b02447e9759db0c8596ea156476ba396c44f54c5810";

fn assets() -> Result<Assets> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Assets {
            platform: "linux_amd64",
            extension_sha256: "c274636b29671a5453c12d169003da8dc21c0b01f64f62074406acdfdc9f3eaf",
            cli: "linux-amd64",
            cli_sha256: "6e89deac1ebbc36eed0291caf8b567b030c7b86ac35998f71854e22b3c5d5e2f",
        },
        ("linux", "aarch64") => Assets {
            platform: "linux_arm64",
            extension_sha256: "8bfe1c78195498fe36166e0b434d0639cd02d19fd02455228ff8481a18947ea7",
            cli: "linux-arm64",
            cli_sha256: "c544e92c9b7c31fc53c2139802cabd8e2d1b2b3e3f933117f31611239c1402db",
        },
        ("macos", "x86_64") => Assets {
            platform: "osx_amd64",
            extension_sha256: "696f332d663d2b6c8338cb4b5218b145912a8aec29889cd41dda0c915c88a4bb",
            cli: "osx-universal",
            cli_sha256: OSX_CLI_SHA256,
        },
        ("macos", "aarch64") => Assets {
            platform: "osx_arm64",
            extension_sha256: "5a6b7b11dc2a862e8b213a5ce3c9627997b399495b7ec7fa973a88b8f7678bef",
            cli: "osx-universal",
            cli_sha256: OSX_CLI_SHA256,
        },
        (os, arch) => bail!("no release artifacts for {os} {arch}"),
    })
}

/// A result row. Values are text, as a client prints them; null is `None`.
pub type Row = Vec<Option<String>>;

pub struct Harness {
    /// The directory of the schema, queries and dataset.
    root: PathBuf,
    state: PathBuf,
    expected_rows: u64,
}

fn literal(value: impl AsRef<Path>) -> String {
    let value = value.as_ref().to_string_lossy();
    format!("'{}'", value.replace('\'', "''"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("system randomness: {error}"))?;
    Ok(bytes)
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents)?;
    Ok(fs::set_permissions(
        path,
        fs::Permissions::from_mode(0o600),
    )?)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Download a release asset unless `path` already holds it.
fn download(url: &str, sha256: &str, path: &Path) -> Result<()> {
    let digest = |path: &Path| anyhow::Ok(hex(&Sha256::digest(fs::read(path)?)));
    if path.exists() && digest(path)? == sha256 {
        return Ok(());
    }
    let partial = path.with_extension("download");
    let status = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--retry",
            "3",
            "-o",
        ])
        .arg(&partial)
        .arg(url)
        .status()
        .context("run curl")?;
    ensure!(status.success(), "could not download {url}");
    ensure!(digest(&partial)? == sha256, "checksum mismatch: {url}");
    Ok(fs::rename(partial, path)?)
}

fn process_arguments(pid: u32) -> Result<Option<String>> {
    let output = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "stat=,args="])
        .output()
        .context("run ps")?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let alive = output.status.success() && !text.is_empty() && !text.starts_with('Z');
    Ok(alive.then_some(text))
}

pub fn process_alive(pid: u32) -> Result<bool> {
    Ok(process_arguments(pid)?.is_some())
}

/// Convert a complete result to rows of text.
pub fn rows(batches: &[RecordBatch]) -> Result<Vec<Row>> {
    // The formats of DuckDB's own text output.
    let options = FormatOptions::new()
        .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_date_format(Some("%Y-%m-%d"));
    let mut rows = Vec::with_capacity(batches.iter().map(RecordBatch::num_rows).sum());
    for batch in batches {
        let columns: Vec<_> = batch
            .columns()
            .iter()
            .map(|column| Ok((column, ArrayFormatter::try_new(column, &options)?)))
            .collect::<Result<_>>()?;
        for index in 0..batch.num_rows() {
            rows.push(
                columns
                    .iter()
                    .map(|(column, format)| {
                        (!column.is_null(index)).then(|| format.value(index).to_string())
                    })
                    .collect(),
            );
        }
    }
    Ok(rows)
}

pub struct Connection(FlightSqlServiceClient<Channel>);

pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

impl Connection {
    /// Execute a statement directly, transfer its complete result and convert it to rows. The
    /// statements have no parameters, so preparing them first would only add a round trip.
    pub async fn query(&mut self, sql: &str) -> Result<QueryResult> {
        let info = self.0.execute(sql.to_owned(), None).await?;
        let mut columns = Vec::new();
        let mut batches = Vec::new();
        for endpoint in info.endpoint {
            let ticket = endpoint.ticket.context("the endpoint has no ticket")?;
            let mut stream = self.0.do_get(ticket).await?;
            while let Some(batch) = stream.try_next().await? {
                batches.push(batch);
            }
            if let Some(schema) = stream.schema() {
                columns = schema
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect();
            }
        }
        Ok(QueryResult {
            columns,
            rows: rows(&batches)?,
        })
    }
}

impl Harness {
    pub fn new(root: &Path, state: &Path) -> Result<Self> {
        Self::with_expected_rows(root, state, EXPECTED_ROWS)
    }

    pub fn with_expected_rows(root: &Path, state: &Path, expected_rows: u64) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state)?;
        Ok(Self {
            root: root.to_owned(),
            state: state.canonicalize()?,
            expected_rows,
        })
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }

    pub fn queries(&self) -> Result<Vec<String>> {
        let text = fs::read_to_string(self.root.join("queries.sql"))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    pub fn install(&self) -> Result<()> {
        let assets = assets()?;
        download(
            &format!(
                "https://github.com/sidequery/duckflight-extension/releases/download/{RELEASE}/\
                 duckflight-v{DUCKDB_VERSION}-{}.duckdb_extension",
                assets.platform
            ),
            assets.extension_sha256,
            &self.path("duckflight.duckdb_extension"),
        )?;
        let archive = self.path("duckdb-cli.zip");
        download(
            &format!(
                "https://github.com/duckdb/duckdb/releases/download/v{DUCKDB_VERSION}/\
                 duckdb_cli-{}.zip",
                assets.cli
            ),
            assets.cli_sha256,
            &archive,
        )?;
        let mut archive = zip::ZipArchive::new(Cursor::new(fs::read(archive)?))?;
        let mut cli = Vec::new();
        archive.by_name("duckdb")?.read_to_end(&mut cli)?;
        fs::write(self.path("duckdb"), cli)?;
        fs::set_permissions(self.path("duckdb"), fs::Permissions::from_mode(0o755))?;
        println!(
            "DuckDB {DUCKDB_VERSION}, DuckFlight {RELEASE}, {}",
            assets.platform
        );
        Ok(())
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(self.path("duckdb"));
        command
            .args(["-unsigned", "-bail", "-init", "/dev/null"])
            .env("DUCKDB_AGENT_MODE", "0");
        command
    }

    /// Run a script in the DuckDB CLI, without DuckFlight, and return what it printed.
    pub fn script(&self, database: &Path, sql: &str) -> Result<String> {
        let mut child = self
            .cli()
            .arg("-json")
            .arg(database)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("run the DuckDB CLI; is it installed?")?;
        let mut stdin = child.stdin.take().context("CLI input")?;
        let sql = sql.to_owned();
        let writer = std::thread::spawn(move || stdin.write_all(sql.as_bytes()));
        let output = child.wait_with_output()?;
        let written = writer.join().expect("the writer does not panic");
        ensure!(
            output.status.success(),
            "DuckDB: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        written?;
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Query the benchmark database directly.
    pub fn direct(&self, sql: &str) -> Result<Vec<Row>> {
        json_rows(&self.script(&self.path("hits.db"), &format!("{sql}\n;\n"))?)
    }

    /// Query the benchmark database directly and return DuckDB's own timing, in seconds.
    pub fn timed_direct(&self, sql: &str) -> Result<(Vec<Row>, f64)> {
        let script = format!(".timer on\n{sql}\n");
        let output = self.script(&self.path("hits.db"), &script)?;
        let (result, timing) = output
            .split_once("Run Time (s): real ")
            .with_context(|| format!("no timing in: {output}"))?;
        let seconds = timing.split_whitespace().next().context("a timing")?;
        Ok((json_rows(result)?, seconds.parse()?))
    }

    pub async fn connect(&self) -> Result<Connection> {
        let server: Value = serde_json::from_str(&fs::read_to_string(self.path("server.json"))?)?;
        let address = server["address"].as_str().context("the server's address")?;
        let channel = Endpoint::from_shared(format!("http://{address}"))?
            .connect()
            .await?;
        let mut client = FlightSqlServiceClient::new_from_inner(
            arrow_flight::flight_service_client::FlightServiceClient::new(channel)
                .max_decoding_message_size(usize::MAX),
        );
        let password = fs::read_to_string(self.path("password"))?;
        client.handshake(USER, &password).await?;
        Ok(Connection(client))
    }

    pub async fn check(&self) -> Result<()> {
        let result = self.connect().await?.query("select 1").await?;
        ensure!(
            result.rows == [[Some("1".to_owned())]],
            "unexpected readiness response"
        );
        Ok(())
    }

    /// Host the database in the DuckDB CLI until a signal arrives.
    pub fn serve(&self, nonce: &str) -> Result<()> {
        let stopped = Arc::new(AtomicBool::new(false));
        for signal in [SIGTERM, SIGINT] {
            signal_hook::flag::register(signal, Arc::clone(&stopped))?;
        }
        remove_if_present(&self.path("listener.csv"))?;
        let mut child = self
            .cli()
            .arg(self.path("hits.db"))
            .stdin(Stdio::piped())
            .spawn()?;
        let mut address = None;
        let served = self.supervise(&mut child, nonce, &stopped, &mut address);
        let ended = end_host(&mut child, address.as_deref());
        remove_if_present(&self.path("listener.csv"))?;
        remove_if_present(&self.path("server.json"))?;
        served.and(ended)
    }

    fn supervise(
        &self,
        child: &mut Child,
        nonce: &str,
        stopped: &AtomicBool,
        address: &mut Option<String>,
    ) -> Result<()> {
        let listener = self.path("listener.csv");
        let stdin = child.stdin.as_mut().context("CLI input")?;
        writeln!(
            stdin,
            "load {};\ncopy (select address from duckflight_flight_serve('127.0.0.1:0', {})) \
             to {} (format csv, header false);",
            literal(self.path("duckflight.duckdb_extension")),
            literal(self.path("auth.toml")),
            literal(&listener)
        )?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let bound = loop {
            if let Some(status) = child.try_wait()? {
                bail!("DuckDB CLI exited with {status}");
            }
            ensure!(
                !stopped.load(Ordering::Relaxed) && Instant::now() < deadline,
                "DuckDB CLI listener startup interrupted or timed out"
            );
            match fs::read_to_string(&listener) {
                Ok(text) if text.ends_with('\n') => break text.trim().trim_matches('"').to_owned(),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        *address = Some(bound.clone());
        // Readers must never see a partial file.
        let partial = self.path("server.json.partial");
        fs::write(
            &partial,
            json!({"address": bound, "nonce": nonce}).to_string(),
        )?;
        fs::rename(partial, self.path("server.json"))?;
        while !stopped.load(Ordering::Relaxed) {
            if let Some(status) = child.try_wait()? {
                bail!("DuckDB CLI exited with {status}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// The recorded host process and the nonce that identifies it.
    fn process(&self) -> Result<Option<(u32, String)>> {
        let path = self.path("process.json");
        if !path.exists() {
            return Ok(None);
        }
        let process: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
        let pid = process["pid"].as_u64().context("the host's PID")?;
        let nonce = process["nonce"].as_str().context("the host's nonce")?;
        Ok(Some((pid.try_into()?, nonce.to_owned())))
    }

    pub async fn start(&self) -> Result<()> {
        if let Some((pid, nonce)) = self.process()?
            && process_arguments(pid)?.is_some_and(|arguments| arguments.contains(&nonce))
        {
            return self.check().await;
        }
        remove_if_present(&self.path("server.json"))?;
        if !self.path("password").exists() {
            self.create_password()?;
        }
        let nonce = hex(&random::<16>()?);
        let log: File = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("server.log"))?;
        let mut host = Command::new(std::env::current_exe()?)
            .args(["serve", "--state"])
            .arg(&self.state)
            .args(["--nonce", &nonce])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .spawn()?;
        fs::write(
            self.path("process.json"),
            json!({"pid": host.id(), "nonce": nonce}).to_string(),
        )?;
        let started = self.wait_ready(&mut host).await;
        if started.is_err() {
            self.stop()?;
        }
        started
    }

    async fn wait_ready(&self, host: &mut Child) -> Result<()> {
        let log = self.path("server.log");
        for _ in 0..120 {
            if let Some(status) = host.try_wait()? {
                bail!("host exited with {status}: see {}", log.display());
            }
            if self.path("server.json").exists() {
                return self.check().await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        bail!("host did not start: see {}", log.display())
    }

    fn create_password(&self) -> Result<()> {
        let password = hex(&random::<32>()?);
        let salt = random::<16>()?;
        let hash = pbkdf2::pbkdf2_hmac_array::<Sha256, 32>(password.as_bytes(), &salt, 10_000);
        write_private(&self.path("password"), &password)?;
        write_private(
            &self.path("auth.toml"),
            &format!(
                "[users.{USER}]\npassword_hash = \"{}\"\nsalt = {salt:?}\niterations = 10000\n",
                hex(&hash)
            ),
        )
    }

    pub fn stop(&self) -> Result<()> {
        let Some((pid, nonce)) = self.process()? else {
            return self.wait_database_released();
        };
        if let Some(arguments) = process_arguments(pid)? {
            ensure!(
                arguments.contains(&nonce),
                "PID is alive but ownership is unverified; refusing to stop"
            );
            let status = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()?;
            ensure!(status.success(), "could not signal host {pid}");
            // Command-line ownership can disappear during exit before kernel file cleanup finishes.
            // Wait for process exit, not missing arguments.
            let deadline = Instant::now() + Duration::from_secs(60);
            while process_alive(pid)? {
                ensure!(
                    Instant::now() < deadline,
                    "host {pid} did not stop; refusing a cold restart"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        self.wait_database_released()?;
        remove_if_present(&self.path("process.json"))?;
        remove_if_present(&self.path("server.json"))
    }

    /// Process status alone is insufficient during final native-thread teardown. Verify that the
    /// next host can actually acquire the database.
    fn wait_database_released(&self) -> Result<()> {
        if !self.path("hits.db").exists() {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.direct("select 1") {
                Err(error)
                    if error.to_string().contains("Could not set lock")
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                result => return result.map(drop),
            }
        }
    }

    /// Run the query on standard input, print its result as CSV and its seconds on standard error.
    pub async fn query_hook(&self) -> Result<()> {
        let sql = std::io::read_to_string(std::io::stdin())?;
        // Exclude process startup and authentication, as with a connected SQL client. Include
        // execution, complete transfer and row conversion.
        let mut connection = self.connect().await?;
        let began = Instant::now();
        let result = connection.query(&sql).await?;
        let elapsed = began.elapsed();
        let mut writer = csv::Writer::from_writer(std::io::stdout().lock());
        writer.write_record(&result.columns)?;
        for row in &result.rows {
            writer.write_record(row.iter().map(|value| value.as_deref().unwrap_or_default()))?;
        }
        writer.flush()?;
        eprintln!("{:.9}", elapsed.as_secs_f64());
        Ok(())
    }

    /// Load the dataset into a new `hits` table with the host stopped. An existing table is an
    /// error: use a fresh state directory.
    pub fn load(&self) -> Result<()> {
        let parquet = self.root.join("hits.parquet");
        ensure!(
            parquet.is_file(),
            "download the standard hits.parquet before loading"
        );
        self.stop()?;
        // Match the storage version of the native DuckDB and GizmoSQL ClickBench entries.
        let output = self.script(
            Path::new(":memory:"),
            &format!(
                "attach {} as clickbench (storage_version 'latest');
                 use clickbench;
                 {}
                 ;
                 insert into hits select * replace (
                     make_date(EventDate) as EventDate,
                     epoch_ms(EventTime * 1000) as EventTime,
                     epoch_ms(ClientEventTime * 1000) as ClientEventTime,
                     epoch_ms(LocalEventTime * 1000) as LocalEventTime
                 ) from read_parquet({}, binary_as_string=true);
                 select count(*) as n from hits;
                 checkpoint;\n",
                literal(self.path("hits.db")),
                fs::read_to_string(self.root.join("create.sql"))?,
                literal(&parquet)
            ),
        )?;
        self.require_rows(&json_rows(&output)?)
    }

    pub fn require_full_dataset(&self) -> Result<()> {
        self.require_rows(&self.direct("select count(*) as n from hits")?)
    }

    fn require_rows(&self, count: &[Row]) -> Result<()> {
        let expected = self.expected_rows.to_string();
        ensure!(
            count == [[Some(expected.clone())]],
            "partial dataset: {count:?} rows, expected {expected}"
        );
        Ok(())
    }

    pub fn data_size(&self) -> Result<u64> {
        let mut size = 0;
        for name in ["hits.db", "hits.db.wal"] {
            let path = self.path(name);
            if path.exists() {
                size += path.metadata()?.len();
            }
        }
        Ok(size)
    }
}

/// Stop the listener and close the database, by force if it does not end in time.
fn end_host(child: &mut Child, address: Option<&str>) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Some(mut stdin) = child.stdin.take() {
        // A host that exits meanwhile needs no more input.
        if let Some(address) = address {
            let _ = writeln!(
                stdin,
                "select * from duckflight_stop('flight', '{address}');"
            );
        }
        let _ = writeln!(stdin, ".quit");
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!("DuckDB CLI did not exit in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Rows of the CLI's JSON output. Numbers keep the digits DuckDB printed.
fn json_rows(output: &str) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for result in serde_json::Deserializer::from_str(output).into_iter::<Vec<Map<String, Value>>>()
    {
        for row in result.with_context(|| format!("unexpected CLI output: {output}"))? {
            rows.push(
                row.into_iter()
                    .map(|(_, value)| match value {
                        Value::Null => None,
                        Value::String(text) => Some(text),
                        value => Some(value.to_string()),
                    })
                    .collect(),
            );
        }
    }
    Ok(rows)
}
