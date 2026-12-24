//! The SQL functions that write a config file.
//!
//! The generated secrets must authenticate and must not be stored, and the config the functions
//! write must be one the listeners accept.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, Result};
use duckflight_e2e::{Loaded, REFUSAL, host_error, http, pg};
use serde_json::{Value, json};

const PASSWORD: &str = "correct horse battery staple";

fn text(value: &Value) -> Result<String> {
    Ok(value.as_str().context("text")?.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_credentials_authenticate_and_are_never_stored() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let password_file = loaded.file("bob.password", &format!("{PASSWORD}\n"))?;
    // Operator-written content the functions must leave alone.
    let preface = "# analytics listeners\nshutdown_grace_secs = 1\n";
    let config = loaded.file("duckflight.toml", preface)?;
    let host = &mut loaded.host;

    let created = host.row(
        "select * from duckflight_token_create(?, 'reader')",
        &[&config],
    )?;
    let reader = text(&created[1])?;
    assert!(created[0] == "reader" && reader.len() >= 40);
    let created = host.row(
        "select * from duckflight_token_create(?, 'writer', \
         scopes := 'query:execute, query:mutate, transaction:manage')",
        &[&config],
    )?;
    let writer = text(&created[1])?;
    let created = host.row(
        "select * from duckflight_user_create(?, 'alice')",
        &[&config],
    )?;
    let alice = text(&created[1])?;
    assert_eq!(
        json!(host.row(
            "select * from duckflight_user_create(?, 'bob', password_file := ?)",
            &[&config, &password_file]
        )?),
        json!(["bob", null])
    );
    assert_eq!(
        json!(host.row(
            "select users::int, tokens::int, oidc_providers::int, tls, acl \
             from duckflight_config_check(?)",
            &[&config]
        )?),
        json!([2, 2, 0, false, false])
    );

    // Only verifiers are stored, in a file nobody else can read.
    let content = fs::read_to_string(&config)?;
    assert!(content.starts_with(preface), "{content}");
    for secret in [reader.as_str(), &writer, &alice, PASSWORD] {
        assert!(!content.contains(secret));
    }
    assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o600);
    let parsed: toml::Table = content.parse()?;
    assert_eq!(
        json!(parsed["tokens"]["reader"]["scopes"]),
        json!(["query:execute", "transaction:manage"])
    );
    let users: Vec<_> = parsed["users"]
        .as_table()
        .context("users")?
        .keys()
        .collect();
    assert_eq!(users, ["alice", "bob"]);

    // HTTP serves one identity per listener, so each token gets its own.
    let reader_address = loaded.serve("http", &config)?;
    let writer_address = loaded.serve("http", &config)?;
    let pg_address = loaded.serve("pgwire", &config)?;
    loaded.host.script("create table trips as select 1 as id")?;
    let select = "select id from trips";
    for (address, token, sql, expected) in [
        (&reader_address, reader.clone(), select, 200),
        (
            &reader_address,
            reader.clone(),
            "insert into trips values (2)",
            403,
        ),
        (&writer_address, writer, "insert into trips values (3)", 200),
        (&reader_address, format!("{reader}x"), select, 401),
    ] {
        let (status, body) = http::sql(address, &token, sql).await?;
        assert_eq!(status, expected, "{sql}: {body:?}");
    }
    for (user, password) in [("alice", alice.as_str()), ("bob", PASSWORD)] {
        let client = pg::connect(&pg_address, user, password, "memory").await?;
        let rows = pg::rows(&client, "select id from trips order by id").await?;
        assert_eq!(rows, [["1"], ["3"]]);
    }
    let rejected = pg::connect(&pg_address, "alice", PASSWORD, "memory").await;
    assert!(
        rejected.is_err(),
        "alice authenticated with another user's password"
    );

    // A client cannot mint credentials for itself.
    let client = pg::connect(&pg_address, "alice", &alice, "memory").await?;
    for sql in [
        format!("select * from duckflight_token_create('{config}', 'mine')"),
        format!("select * from duckflight_user_create('{config}', 'mine')"),
        format!("select * from duckflight_config_check('{config}')"),
    ] {
        let message = pg::error(&client, &sql).await?;
        assert!(message.contains(REFUSAL), "{sql}: {message}");
    }
    assert_eq!(fs::read_to_string(&config)?, content);
    for (protocol, address) in [
        ("http", &reader_address),
        ("http", &writer_address),
        ("pgwire", &pg_address),
    ] {
        loaded.stop(protocol, address)?;
    }

    // Requests that cannot be honoured say why and change nothing.
    let missing = loaded.path("missing.toml");
    let missing = missing.to_str().context("path")?;
    for (sql, path, expected) in [
        (
            "select * from duckflight_token_create(?, 'reader')",
            config.as_str(),
            "tokens.reader already exists",
        ),
        (
            "select * from duckflight_user_create(?, 'alice')",
            &config,
            "users.alice already exists",
        ),
        (
            "select * from duckflight_token_create(?, 'other', scopes := 'query:everything')",
            &config,
            "unsupported scope",
        ),
        (
            "select * from duckflight_config_check(?)",
            missing,
            "Failed to read DuckFlight config",
        ),
    ] {
        let directory = tempfile::tempdir()?;
        let error = host_error(directory.path(), sql, &[path])?;
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(fs::read_to_string(&config)?, content);
    Ok(())
}
