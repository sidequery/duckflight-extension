//! Starting, stopping and listing servers belongs to the process that owns the database.
//!
//! A session that arrives through any listener is refused, however the statement reaches the
//! function, and the host keeps full control.

use anyhow::Result;
use duckflight_e2e::{Loaded, REFUSAL, auth, http, literal, pg};

use crate::quack::QuackClient;
use crate::sessions::{USER, session};

const PROTOCOLS: [&str; 4] = ["flight", "http", "pgwire", "quack"];

/// Every server function, and the indirect routes a statement can take to one.
fn statements(config: &str, quack_address: &str) -> Vec<String> {
    // HTTP caches results by statement text, so each run asks a question it has not asked before.
    let nonce = auth::hex(&auth::random::<4>());
    let stop = format!("select * from duckflight_stop('quack', '{quack_address}')");
    let mut statements: Vec<_> = PROTOCOLS
        .iter()
        .map(|protocol| {
            format!(
                "select * from duckflight_serve('{protocol}', '127.0.0.1:0', config_file := '{config}')"
            )
        })
        .collect();
    statements.extend([
        format!("select protocol as p_{nonce} from duckflight_servers()"),
        format!("select * from query({})", literal(&stop)),
        format!("select (select count(*) from duckflight_servers()) as n_{nonce}"),
        format!("with stopped as ({stop}) select * from stopped"),
        format!("select * from listener_view where '{nonce}' <> ''"),
        format!("select * from listeners() where '{nonce}' <> ''"),
        stop,
    ]);
    statements
}

fn assert_refused(route: &str, sql: &str, outcome: &str) {
    assert!(
        outcome.contains(REFUSAL),
        "{route} did not refuse {sql}: {outcome}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn server_functions_are_refused_over_every_protocol() -> Result<()> {
    let mut loaded = Loaded::start()?;
    let (token, password) = (auth::secret(), auth::secret());
    let config = loaded.file(
        "duckflight.toml",
        &format!(
            "shutdown_grace_secs = 1\n{}{}",
            auth::token("writer", &token, "writer", auth::WRITE_SCOPES),
            auth::user(USER, &password),
        ),
    )?;
    let mut addresses = Vec::new();
    for protocol in PROTOCOLS {
        addresses.push(loaded.serve(protocol, &config)?);
    }
    let [flight_address, http_address, pg_address, quack_address] = addresses.as_slice() else {
        unreachable!("four listeners")
    };
    loaded.host.script(
        "create view listener_view as select * from duckflight_servers();
         create macro listeners() as table select * from duckflight_servers()",
    )?;
    let statements = statements(&config, quack_address);

    let pgwire = pg::connect(pg_address, USER, &password, "memory").await?;
    let mut flight = session(flight_address, &password).await?;
    let quack = QuackClient::new(quack_address, &token).await?;
    for sql in &statements {
        let (status, body) = http::sql(http_address, &token, sql).await?;
        assert_refused(
            "http",
            sql,
            &format!("{status} {}", String::from_utf8_lossy(&body)),
        );

        assert_refused("pgwire", sql, &pg::error(&pgwire, sql).await?);
        let outcome = match pgwire.query(sql.as_str(), &[]).await {
            Ok(rows) => format!("{} rows", rows.len()),
            Err(error) => format!("{:?}", pg::server_error(&error)),
        };
        assert_refused("prepared pgwire", sql, &outcome);

        let outcome = match flight.query(sql).await {
            Ok(rows) => format!("{rows:?}"),
            Err(error) => error.to_string(),
        };
        assert_refused("flight", sql, &outcome);

        let remote = format!(
            "select * from quack_query('quack:{quack_address}', {}, token := '{token}', \
             disable_ssl := true)",
            literal(sql)
        );
        let outcome = match quack.run(&remote).await {
            Ok(rows) => format!("{rows:?}"),
            Err(error) => error.to_string(),
        };
        // Quack also restricts a session to its own statement shapes.
        if !outcome.contains("outside its fixed capability") {
            assert_refused("quack", sql, &outcome);
        }
    }

    // The status function reports no listener details and stays available.
    let status = "select loaded from duckflight_core_status()";
    assert_eq!(http::sql(http_address, &token, status).await?.0, 200);

    // Nothing a listener session tried took effect, and the host is unaffected.
    let listed = loaded.host.query(
        "select protocol, address from duckflight_servers() order by protocol",
        &[],
    )?;
    let expected: Vec<_> = PROTOCOLS
        .iter()
        .zip(&addresses)
        .map(|(protocol, address)| [*protocol, address.as_str()])
        .collect();
    assert_eq!(listed, expected);
    assert_eq!(
        loaded.host.row("select count(*) from listener_view", &[])?,
        [4]
    );
    for (protocol, address) in PROTOCOLS.iter().zip(&addresses) {
        loaded.stop(protocol, address)?;
    }
    assert!(
        loaded
            .host
            .query("select * from duckflight_servers()", &[])?
            .is_empty()
    );
    Ok(())
}
