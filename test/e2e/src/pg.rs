//! PostgreSQL clients.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::task::JoinHandle;
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, Config, Error, NoTls, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

pub fn config(address: &str, user: &str, password: &str, database: &str) -> Config {
    let (host, port) = address.rsplit_once(':').expect("host:port");
    let mut config = Config::new();
    config
        .host(host)
        .port(port.parse().expect("a port"))
        .user(user)
        .password(password)
        .dbname(database)
        .connect_timeout(Duration::from_secs(10));
    config
}

pub async fn connect(
    address: &str,
    user: &str,
    password: &str,
    database: &str,
) -> Result<Client, Error> {
    let (client, connection) = config(address, user, password, database)
        .connect(NoTls)
        .await?;
    // The connection ends when the client is dropped.
    tokio::spawn(connection);
    Ok(client)
}

/// A client and the task that owns its socket. Aborting the task disconnects abruptly.
pub struct TlsSession {
    pub client: Client,
    pub connection: JoinHandle<Result<(), Error>>,
}

/// Connect over TLS, verifying the certificate and the host name in `config`. `address` replaces
/// name resolution.
pub async fn connect_tls(
    mut config: Config,
    address: Option<IpAddr>,
    certificate: &str,
) -> Result<TlsSession> {
    config.ssl_mode(SslMode::Require);
    if let Some(address) = address {
        config.hostaddr(address);
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(certificate.as_bytes())?)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let (client, connection) = config.connect(MakeRustlsConnect::new(tls)).await?;
    Ok(TlsSession {
        client,
        connection: tokio::spawn(connection),
    })
}

/// Run SQL with the simple protocol and return its rows as text.
pub async fn rows(client: &Client, sql: &str) -> Result<Vec<Vec<String>>, Error> {
    let messages = client.simple_query(sql).await?;
    Ok(messages
        .iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(
                (0..row.len())
                    .map(|index| row.get(index).unwrap_or("NULL").to_owned())
                    .collect(),
            ),
            _ => None,
        })
        .collect())
}

/// The message and SQLSTATE the server answered with.
pub fn server_error(error: &Error) -> Option<(&str, &str)> {
    error
        .as_db_error()
        .map(|error| (error.message(), error.code().code()))
}

/// The server's message for SQL that has to fail.
pub async fn error(client: &Client, sql: &str) -> Result<String> {
    match rows(client, sql).await {
        Ok(rows) => anyhow::bail!("expected an error from {sql}, got {rows:?}"),
        Err(error) => {
            let (message, _) = server_error(&error)
                .with_context(|| format!("expected a server error from {sql}, got {error}"))?;
            Ok(message.to_owned())
        }
    }
}
