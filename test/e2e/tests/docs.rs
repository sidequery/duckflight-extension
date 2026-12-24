//! The documentation's links, and its code snippets run against a real DuckFlight host.
//!
//! A fenced block opts in through its info string:
//!
//! ````text
//! ```sql doctest=host    SQL run in the DuckDB process that loaded the extension
//! ```sql doctest=pg      SQL run as `alice` through the PostgreSQL listener
//! ```sql doctest=duckdb  SQL run in a second DuckDB process, as a client would
//! ```python doctest      a Python program
//! ```sh doctest          a shell script
//! ````
//!
//! Each documentation file is one scenario. Its tagged blocks run top to bottom in a fresh
//! directory against a fresh in-memory host, so a file must start the listeners its later snippets
//! use. Accounts live in the host's account store. Before each block, the runner makes sure the
//! administrator `alice` exists, calling `duckflight_init` itself unless the block does, and before
//! each client block that `alice` has a bearer token. It keeps `alice`'s password and token from the
//! results of `duckflight_init` and `duckflight_token_add`, whether a snippet or the runner called
//! them. Snippets read `DUCKFLIGHT_PASSWORD`, `PGPASSWORD` and `DUCKFLIGHT_TOKEN` from the
//! environment.
//!
//! One thing differs from what a reader types: the extension is already loaded, so
//! `install duckflight ...` and `load duckflight` lines in host blocks are skipped.
//!
//! `snippets` needs `DUCKDB_CLI`, and tests the published build from the Sidequery repository unless
//! `DUCKFLIGHT_EXTENSION` names an extension file. `DOCS_SKIP_MISSING_TOOLS=1` skips shell blocks
//! that need an absent tool.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use duckflight_e2e::{Host, auth, cli, cli_command, pg, process, required_path, root};
use regex::Regex;
use serde_json::{Map, Value};
use tokio::process::Command;

const PG_ADDRESS: &str = "127.0.0.1:5433";
/// The Sidequery release, so docs can cover features awaiting Community publication.
const SIDEQUERY_INSTALL: &str = "
    set allow_extension_repositories = 'allowed';
    create or replace extension repository sidequery
        with prefix 'https://extensions.sidequery.dev';
    install duckflight from sidequery;
    load duckflight from sidequery;";
const OPTIONAL_TOOLS: [&str; 3] = ["psql", "curl", "openssl"];
const PYTHON_PACKAGES: [&str; 5] = [
    "adbc-driver-flightsql",
    "psycopg[binary]",
    "psycopg2-binary",
    "pyarrow",
    "sqlalchemy",
];
const BLOCK_TIMEOUT: Duration = Duration::from_secs(300);

macro_rules! regex {
    ($pattern:literal) => {{
        static PATTERN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("a valid pattern"));
        &*PATTERN
    }};
}

#[derive(Debug)]
struct Block {
    line: usize,
    language: String,
    role: String,
    code: String,
}

struct Document {
    path: PathBuf,
    blocks: Vec<Block>,
    /// Lines outside any fence.
    prose: Vec<(usize, String)>,
}

impl Document {
    fn read(path: PathBuf) -> Result<Self> {
        let text = fs::read_to_string(&path)?;
        Self::parse(path, &text)
    }

    fn parse(path: PathBuf, text: &str) -> Result<Self> {
        let fence = regex!(r"^```(?P<language>[a-z]+)?(?P<attributes>[^`]*)$");
        let (mut blocks, mut prose) = (Vec::new(), Vec::new());
        let mut open: Option<(Block, bool)> = None;
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            match &mut open {
                Some((block, tagged)) if line.trim() == "```" => {
                    if *tagged {
                        blocks.push(std::mem::replace(
                            block,
                            Block {
                                line: 0,
                                language: String::new(),
                                role: String::new(),
                                code: String::new(),
                            },
                        ));
                    }
                    open = None;
                }
                Some((block, _)) => {
                    block.code.push_str(line);
                    block.code.push('\n');
                }
                None => {
                    let Some(captures) = fence.captures(line.trim()) else {
                        prose.push((number, line.to_owned()));
                        continue;
                    };
                    let role = captures["attributes"].split_whitespace().find_map(|item| {
                        if item == "doctest" {
                            Some("run")
                        } else {
                            item.strip_prefix("doctest=")
                        }
                    });
                    let block = Block {
                        line: number,
                        language: captures
                            .name("language")
                            .map_or("", |name| name.as_str())
                            .to_owned(),
                        role: role.unwrap_or_default().to_owned(),
                        code: String::new(),
                    };
                    open = Some((block, role.is_some()));
                }
            }
        }
        if let Some((block, _)) = open {
            bail!(
                "{}: unclosed code fence at line {}",
                path.display(),
                block.line
            );
        }
        Ok(Self {
            path,
            blocks,
            prose,
        })
    }

    /// Anchors GitHub generates for the headings.
    fn anchors(&self) -> HashSet<String> {
        let mut anchors = HashSet::new();
        for (_, line) in &self.prose {
            let Some(heading) = regex!(r"^#{1,6}\s+(.*)$").captures(line) else {
                continue;
            };
            let text = regex!(r"\[([^\]]*)\]\([^)]*\)").replace_all(&heading[1], "$1");
            let slug = regex!(r"[^\w\- ]")
                .replace_all(&text.trim().to_lowercase(), "")
                .replace(' ', "-");
            let mut candidate = slug.clone();
            let mut suffix = 0;
            while anchors.contains(&candidate) {
                suffix += 1;
                candidate = format!("{slug}-{suffix}");
            }
            anchors.insert(candidate);
        }
        anchors
    }

    fn name(&self) -> String {
        let root = root();
        let path = self.path.strip_prefix(&root).unwrap_or(&self.path);
        path.display().to_string()
    }
}

fn documents() -> Result<Vec<Document>> {
    let output = StdCommand::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "*.md",
        ])
        .current_dir(root())
        .output()?;
    ensure!(output.status.success(), "git ls-files failed: {output:?}");
    let mut paths: Vec<_> = String::from_utf8(output.stdout)?
        .lines()
        .filter(|name| !name.starts_with("extension-ci-tools/"))
        .map(|name| root().join(name))
        .filter(|path| path.exists())
        .collect();
    paths.sort();
    ensure!(!paths.is_empty(), "no documentation files");
    paths.into_iter().map(Document::read).collect()
}

fn broken_links(document: &Document) -> Result<Vec<String>> {
    let link = regex!(r"(^|[^!])\[[^\]]*\]\((?P<target>[^)\s]+)\)");
    let mut problems = Vec::new();
    for (number, line) in &document.prose {
        for captures in link.captures_iter(line) {
            let target = &captures["target"];
            if regex!(r"^[a-z][a-z0-9+.-]*:").is_match(target) {
                continue;
            }
            let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
            let destination = if file.is_empty() {
                document.path.clone()
            } else {
                document.path.parent().context("a directory")?.join(file)
            };
            let place = format!("{}:{number}", document.name());
            if !destination.exists() {
                problems.push(format!("{place}: missing link target {target}"));
            } else if !anchor.is_empty()
                && destination.extension().is_some_and(|name| name == "md")
                && !Document::read(destination)?.anchors().contains(anchor)
            {
                problems.push(format!("{place}: missing anchor {target}"));
            }
        }
    }
    Ok(problems)
}

#[test]
fn links_and_anchors_resolve() -> Result<()> {
    let mut problems = Vec::new();
    for document in documents()? {
        problems.extend(broken_links(&document)?);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

#[test]
fn broken_links_are_found() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("example.md");
    fs::write(
        &path,
        "# One\n# One\n[a](#one-1) [b](#two) [c](https://x.test) [d](no.md)\n\
         ```sh\n[e](skipped.md)\n```\n",
    )?;
    let problems = broken_links(&Document::read(path)?)?;
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].ends_with("missing anchor #two"), "{problems:?}");
    assert!(
        problems[1].ends_with("missing link target no.md"),
        "{problems:?}"
    );
    Ok(())
}

fn is_missing(tool: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    !std::env::split_paths(&path).any(|directory| directory.join(tool).is_file())
}

struct Scenario {
    host: Host,
    directory: tempfile::TempDir,
    password: String,
    token: Option<String>,
    initialized: bool,
}

impl Scenario {
    fn start() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let mut command = cli_command(&cli()?);
        command.current_dir(directory.path());
        let published = std::env::var_os("DUCKFLIGHT_EXTENSION").is_none();
        let mut host = Host::spawn(command, !published)?;
        if published {
            host.script(SIDEQUERY_INSTALL)?;
        } else {
            host.load(&required_path("DUCKFLIGHT_EXTENSION")?)?;
        }
        let status = host.row("select loaded, detail from duckflight_core_status()", &[])?;
        ensure!(
            status[0] == true,
            "DuckFlight core did not load: {status:?}"
        );
        Ok(Self {
            host,
            directory,
            password: auth::secret(),
            token: None,
            initialized: false,
        })
    }

    fn redact(&self, text: &str) -> String {
        let text = text.replace(&self.password, "<redacted>");
        match &self.token {
            Some(token) => text.replace(token, "<redacted>"),
            None => text,
        }
    }

    /// Keep `alice`'s password and token from account function results.
    fn remember(&mut self, rows: &[Map<String, Value>]) {
        for row in rows {
            if row.get("user").and_then(Value::as_str) != Some("alice") {
                continue;
            }
            // `duckflight_init` returns a null password when it read a file.
            if let Some(password) = row.get("password").and_then(Value::as_str) {
                password.clone_into(&mut self.password);
            }
            if let Some(token) = row.get("token").and_then(Value::as_str) {
                self.token = Some(token.to_owned());
            }
        }
    }

    fn ensure_credentials(&mut self, block: &Block) -> Result<()> {
        let creates = block.role == "host" && block.code.contains("duckflight_init(");
        if !self.initialized && !creates {
            let path = self.directory.path().join("docs-runner.password");
            let file = auth::write_private(&path, &self.password)?;
            self.host.query(
                "select * from duckflight_init('alice', password_file := ?)",
                &[&file],
            )?;
        }
        self.initialized = true;
        if self.token.is_none() && block.role != "host" {
            let rows = self
                .host
                .script("select * from duckflight_token_add('alice', 'docs-runner')")?;
            self.remember(&rows);
        }
        Ok(())
    }

    async fn run_pg(&mut self, code: &str) -> Result<()> {
        let listening = self.host.query(
            "select 1 from duckflight_servers() where protocol = 'pgwire'",
            &[],
        )?;
        if listening.is_empty() {
            self.host.query(
                "select * from duckflight_serve('postgres', ?)",
                &[PG_ADDRESS],
            )?;
        }
        let client = pg::connect(PG_ADDRESS, "alice", &self.password, "memory").await?;
        // Documentation SQL keeps one statement per `;` at the end of a line.
        for statement in regex!(r";[ \t]*(?:--[^\n]*)?(?:\n|$)").split(code) {
            if !statement.trim().is_empty() {
                pg::rows(&client, statement)
                    .await
                    .with_context(|| statement.to_owned())?;
            }
        }
        Ok(())
    }

    async fn run_program(&self, mut command: Command, input: &str) -> Result<()> {
        command
            .current_dir(self.directory.path())
            .env("DUCKFLIGHT_PASSWORD", &self.password)
            .env("PGPASSWORD", &self.password)
            .env(
                "DUCKFLIGHT_TOKEN",
                self.token.as_deref().unwrap_or_default(),
            );
        process::run(command, input, BLOCK_TIMEOUT).await?;
        Ok(())
    }

    /// Run one block and say why if it was skipped.
    async fn run(&mut self, block: &Block) -> Result<Option<String>> {
        self.ensure_credentials(block)?;
        let code = &block.code;
        match (block.language.as_str(), block.role.as_str()) {
            ("sql", "host") => {
                let load = regex!(r"(?i)^\s*(install|load)\s+duckflight\b");
                let kept: Vec<_> = code.lines().filter(|line| !load.is_match(line)).collect();
                let rows = self.host.script(&kept.join("\n"))?;
                self.remember(&rows);
            }
            ("sql", "pg") => self.run_pg(code).await?,
            ("sql", "duckdb") => {
                let mut command = cli_command(&cli()?);
                command.args(["-no-init", "-batch", ":memory:"]);
                self.run_program(command.into(), &format!(".bail on\n{code}\n"))
                    .await?;
            }
            ("python", "run") => {
                let mut command = process::command("uv", &["run", "--no-project"]);
                for package in PYTHON_PACKAGES {
                    command.args(["--with", package]);
                }
                command.args(["python", "-c", code]);
                self.run_program(command, "").await?;
            }
            ("sh", "run") => {
                let missing: Vec<_> = OPTIONAL_TOOLS
                    .into_iter()
                    .filter(|tool| {
                        code.split_whitespace().any(|word| word == *tool) && is_missing(tool)
                    })
                    .collect();
                if !missing.is_empty() && std::env::var_os("DOCS_SKIP_MISSING_TOOLS").is_some() {
                    return Ok(Some(format!("no {}", missing.join(", "))));
                }
                let script = format!("set -euo pipefail\n{code}");
                self.run_program(process::command("bash", &["-c", &script]), "")
                    .await?;
            }
            (language, role) => bail!("unsupported doctest block: {language} {role}"),
        }
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn snippets_run() -> Result<()> {
    let (mut passed, mut failures) = (0, Vec::new());
    for document in documents()? {
        if document.blocks.is_empty() {
            continue;
        }
        let mut scenario = Scenario::start()?;
        for block in &document.blocks {
            let label = format!(
                "{}:{} ({} {})",
                document.name(),
                block.line,
                block.language,
                block.role
            );
            match scenario.run(block).await {
                Ok(None) => {
                    println!("PASS {label}");
                    passed += 1;
                }
                Ok(Some(reason)) => println!("SKIP {label}: {reason}"),
                Err(error) => {
                    let message = format!("{label}\n{}", scenario.redact(&format!("{error:#}")));
                    println!("FAIL {message}");
                    failures.push(message);
                    // Later blocks in the file depend on this one.
                    break;
                }
            }
        }
    }
    println!("{passed} snippets passed, {} failures", failures.len());
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    assert!(passed > 0, "no snippets ran");
    Ok(())
}
