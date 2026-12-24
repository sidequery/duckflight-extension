//! The account store, set up from the host.
//!
//! A host creates its first administrator with SQL and serves without a config file. The
//! administrator adds a user and a token over PostgreSQL, the token authenticates over HTTP, a
//! legacy config file's accounts are imported, and the config file functions refuse to add accounts
//! the store would ignore. Clients cannot call any of the setup functions.

use std::fs;

use anyhow::{Context, Result};
use duckflight_e2e::{Loaded, REFUSAL, auth, host_error, http, pg};
use serde_json::json;

const LEGACY_PASSWORD: &str = "legacy horse battery staple";

#[tokio::test(flavor = "multi_thread")]
async fn host_setup_import_and_refusals() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let legacy_token = auth::secret();
    let legacy = loaded.file(
        "legacy.toml",
        &format!(
            "shutdown_grace_secs = 1\n{}{}",
            auth::token("loader", &legacy_token, "ci", auth::WRITE_SCOPES),
            auth::user("legacy", LEGACY_PASSWORD),
        ),
    )?;
    // An in-memory host keeps its account store under its working directory.
    let store = loaded.path(".duckflight/store.duckdb");

    let created = loaded
        .host
        .row("select * from duckflight_init('alice')", &[])?;
    let admin_password = created[1].as_str().context("password")?.to_owned();
    assert!(created[0] == "alice" && admin_password.len() >= 16);
    assert!(store.exists());

    // No config file: the listeners authenticate against the store.
    let mut addresses = Vec::new();
    for protocol in ["pgwire", "http"] {
        let row = loaded.host.row(
            "select address from duckflight_serve(?, '127.0.0.1:0')",
            &[protocol],
        )?;
        addresses.push(row[0].as_str().context("address")?.to_owned());
    }
    let [pg_address, http_address] = addresses.as_slice() else {
        unreachable!("two listeners")
    };
    loaded.host.script("create table trips as select 1 as id")?;

    let admin = pg::connect(pg_address, "alice", &admin_password, "memory").await?;
    let created = pg::rows(&admin, "create user bob role writer").await?;
    let bob_password = created[0][1].clone();
    assert!(created[0][0] == "bob" && !bob_password.is_empty());
    let created = pg::rows(&admin, "create token nightly for user bob").await?;
    assert_eq!(created[0][..2], ["bob", "nightly"]);
    let token = created[0][2].clone();
    assert!(!token.is_empty());
    // A client cannot use the host's setup functions, whatever its role.
    for sql in [
        "select * from duckflight_init('mallory')",
        "select * from duckflight_user_add('mallory', role := 'admin')",
        "select * from duckflight_token_add('alice', 'mine')",
        "select * from duckflight_accounts()",
        &format!("select * from duckflight_import('{legacy}')"),
    ] {
        let message = pg::error(&admin, sql).await?;
        assert!(message.contains(REFUSAL), "{sql}: {message}");
    }
    drop(admin);

    let bob = pg::connect(pg_address, "bob", &bob_password, "memory").await?;
    assert_eq!(pg::rows(&bob, "select id from trips").await?, [["1"]]);
    let select = "select id from trips";
    let (status, body) = http::sql(http_address, &token, "insert into trips values (2)").await?;
    assert_eq!(status, 200, "{body:?}");
    let (status, _) = http::sql(http_address, &format!("{token}x"), select).await?;
    assert_eq!(status, 401);
    // A PostgreSQL client logs in with a token as `<user>~<token name>`.
    let nightly = pg::connect(pg_address, "bob~nightly", &token, "memory").await?;
    assert_eq!(pg::rows(&nightly, "select current_user").await?, [["bob"]]);
    pg::rows(&nightly, "insert into trips values (3)").await?;
    pg::rows(&nightly, "delete from trips where id = 3").await?;
    for (user, secret) in [("bob", token.clone()), ("bob~nightly", format!("{token}x"))] {
        let rejected = pg::connect(pg_address, user, &secret, "memory").await;
        assert!(rejected.is_err(), "{user} logged in with a wrong secret");
    }

    // The file's accounts are ignored until they are imported.
    let row = loaded.host.row(
        "select store_path, store_exists, store_initialized, store_users::int, \
         ignored_users::int, ignored_tokens::int from duckflight_config_check(?)",
        &[&legacy],
    )?;
    assert_eq!(
        fs::canonicalize(row[0].as_str().context("store path")?)?,
        store.canonicalize()?
    );
    assert_eq!(json!(row[1..]), json!([true, true, 2, 1, 1]));
    assert_eq!(http::sql(http_address, &legacy_token, select).await?.0, 401);

    // A token's subject becomes a user without a password that owns the token.
    assert_eq!(
        json!(loaded.host.query(
            "select kind, name, account, role from duckflight_import(?) order by kind, name",
            &[&legacy]
        )?),
        json!([
            ["token", "loader", "ci", "writer"],
            ["user", "ci", "ci", "writer"],
            ["user", "legacy", "legacy", "admin"],
        ])
    );
    let imported = pg::connect(pg_address, "legacy", LEGACY_PASSWORD, "memory").await?;
    assert_eq!(
        pg::rows(&imported, "select count(*) from trips").await?,
        [["2"]]
    );
    // Several users share one HTTP listener.
    for token in [&legacy_token, &token] {
        let (status, body) = http::sql(http_address, token, select).await?;
        assert_eq!(status, 200, "{body:?}");
    }
    assert_eq!(
        json!(loaded.host.query(
            "select user, role, has_password, tokens::int, tenant \
             from duckflight_accounts() order by user",
            &[]
        )?),
        json!([
            ["alice", "admin", true, 0, null],
            ["bob", "writer", true, 1, null],
            ["ci", "writer", false, 1, null],
            ["legacy", "admin", true, 0, null],
        ])
    );

    // The store keeps verifiers and digests, never the secrets.
    for entry in fs::read_dir(store.parent().context("store directory")?)? {
        let stored = fs::read(entry?.path())?;
        for secret in [&admin_password, &bob_password, &token, &legacy_token] {
            let found = stored
                .windows(secret.len())
                .any(|window| window == secret.as_bytes());
            assert!(!found, "the account store holds a secret");
        }
    }
    loaded.stop("pgwire", pg_address)?;
    loaded.stop("http", http_address)?;
    let directory = loaded.close()?;

    // Requests the initialized store cannot honour say why and change nothing.
    let content = fs::read_to_string(&legacy)?;
    for (sql, expected) in [
        (
            "select * from duckflight_init('mallory')".to_owned(),
            "is already initialized",
        ),
        (
            format!("select * from duckflight_user_create('{legacy}', 'mallory')"),
            "entries in",
        ),
        (
            format!("select * from duckflight_token_create('{legacy}', 'mallory')"),
            "entries in",
        ),
        (
            "select * from duckflight_token_add('nobody', 'mine')".to_owned(),
            "user does not exist: nobody",
        ),
    ] {
        let error = host_error(directory.path(), &sql, &[])?;
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(fs::read_to_string(&legacy)?, content);
    Ok(())
}
