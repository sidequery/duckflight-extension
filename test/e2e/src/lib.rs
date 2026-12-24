//! Clients and fixtures shared by the end-to-end tests.

pub mod auth;
pub mod flight;
pub mod http;
pub mod pg;
pub mod process;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
pub use duckflight_test_host::{Host, cli_command, literal};

pub const REFUSAL: &str = "only be called from the process that owns the database";

/// The repository root.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is two directories below the root")
        .to_owned()
}

/// A path the caller must supply; relative paths start from the repository root, because Cargo
/// runs tests from the package directory.
pub fn required_path(name: &str) -> Result<PathBuf> {
    let value = std::env::var_os(name).with_context(|| format!("set {name}"))?;
    let path = root().join(value);
    path.canonicalize()
        .with_context(|| format!("{name}={}", path.display()))
}

pub fn required(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("set {name}"))
}

/// A DuckDB host with the extension under test loaded, and a private directory for its files.
///
/// `DUCKDB_CLI` names the DuckDB executable. `DUCKFLIGHT_EXTENSION` names an extension file, or
/// `DUCKFLIGHT_REPOSITORY` a repository prefix to test a signed installation, with unsigned
/// extensions disabled.
pub struct Loaded {
    // Fields drop in this order: the host has to exit before its directory disappears.
    pub host: Host,
    _repository: Option<Repository>,
    pub directory: tempfile::TempDir,
}

/// The CLI cannot set the startup-only repository trust directory, so a signed installation
/// registers a unique repository name and removes it even when the test fails.
struct Repository {
    cli: PathBuf,
    name: String,
}

impl Drop for Repository {
    fn drop(&mut self) {
        let removed = Host::spawn(cli_command(&self.cli), false).and_then(|mut host| {
            host.script(&format!(
                "drop extension repository if exists {}",
                self.name
            ))
        });
        if let Err(error) = removed {
            eprintln!(
                "could not remove extension repository {}: {error}",
                self.name
            );
        }
    }
}

pub fn cli() -> Result<PathBuf> {
    required_path("DUCKDB_CLI")
}

impl Loaded {
    pub fn start() -> Result<Self> {
        Self::start_in(tempfile::tempdir()?, &[])
    }

    pub fn start_in(directory: tempfile::TempDir, environment: &[(&str, &str)]) -> Result<Self> {
        let (host, repository) = load(directory.path(), environment)?;
        Ok(Self {
            host,
            _repository: repository,
            directory,
        })
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// Write a private file, such as a config, and return its path as text.
    pub fn file(&self, name: &str, contents: &str) -> Result<String> {
        auth::write_private(&self.path(name), contents)
    }

    /// Start a listener on a free loopback port and return its address.
    pub fn serve(&mut self, protocol: &str, config: &str) -> Result<String> {
        serve(&mut self.host, protocol, config)
    }

    /// Close the host with everything it still runs, keeping its directory.
    pub fn close(self) -> Result<tempfile::TempDir> {
        let Self {
            host,
            _repository,
            directory,
        } = self;
        host.close()?;
        Ok(directory)
    }

    pub fn stop(&mut self, protocol: &str, address: &str) -> Result<()> {
        let result = self
            .host
            .row("select * from duckflight_stop(?, ?)", &[protocol, address])?;
        ensure!(
            result == [format!("stopped {protocol} server on {address}")],
            "unexpected stop result: {result:?}"
        );
        Ok(())
    }
}

fn load(directory: &Path, environment: &[(&str, &str)]) -> Result<(Host, Option<Repository>)> {
    let cli = cli()?;
    let mut command = cli_command(&cli);
    command
        .current_dir(directory)
        .envs(environment.iter().copied());
    if let Ok(prefix) = std::env::var("DUCKFLIGHT_REPOSITORY") {
        let name = format!("duckflight_e2e_{}", auth::hex(&auth::random::<8>()));
        let mut host = Host::spawn(command, false)?;
        let repository = Repository {
            cli,
            name: name.clone(),
        };
        let installed = literal(&directory.join("installed").to_string_lossy());
        host.script(&format!(
            "set allow_extension_repositories = 'allowed'; \
             set extension_directories = [{installed}]; \
             create extension repository {name} with prefix {}; \
             install duckflight from {name}; load duckflight from {name}",
            literal(&prefix)
        ))?;
        ensure!(
            host.row("select current_setting('allow_unsigned_extensions')", &[])? == [false],
            "a signed installation must not allow unsigned extensions"
        );
        return Ok((host, Some(repository)));
    }
    let extension = required_path("DUCKFLIGHT_EXTENSION")?;
    let mut host = Host::spawn(command, true)?;
    host.load(&extension)?;
    Ok((host, None))
}

/// Load a host in an existing directory, run one statement and return the error that ends it.
/// The CLI stops at the first error, so each failing statement needs its own host.
pub fn host_error(directory: &Path, sql: &str, parameters: &[&str]) -> Result<String> {
    let (mut host, _repository) = load(directory, &[])?;
    match host.query(sql, parameters) {
        Ok(rows) => anyhow::bail!("expected an error from {sql}, got {rows:?}"),
        Err(error) => Ok(format!("{error:#}")),
    }
}

pub fn serve(host: &mut Host, protocol: &str, config: &str) -> Result<String> {
    let row = host.row(
        "select address from duckflight_serve(?, '127.0.0.1:0', config_file := ?)",
        &[protocol, config],
    )?;
    Ok(row[0].as_str().context("listener address")?.to_owned())
}
