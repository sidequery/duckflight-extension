//! The HTTP listener and the binary Quack protocol, spoken directly.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use duckflight_e2e::http::{Body, client, post};
use duckflight_e2e::{Loaded, auth, flight};
use serde_json::{Value, json};

fn uleb(mut value: usize) -> Vec<u8> {
    let mut encoded = Vec::new();
    while value >= 128 {
        encoded.push((value & 127) as u8 | 128);
        value >>= 7;
    }
    encoded.push(value as u8);
    encoded
}

fn string(value: &str) -> Vec<u8> {
    [uleb(value.len()), value.as_bytes().to_vec()].concat()
}

fn fields(values: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for (key, value) in values {
        encoded.extend(key.to_le_bytes());
        encoded.extend(value);
    }
    encoded.extend(u16::MAX.to_le_bytes());
    encoded
}

fn quack_request(kind: usize, connection: Option<&str>, body: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut header = vec![(1, uleb(kind))];
    if let Some(connection) = connection {
        header.push((2, string(connection)));
    }
    header.push((3, uleb(1)));
    [fields(&header), fields(body)].concat()
}

/// The kind and connection ID from a response header.
fn quack_header(mut raw: &[u8]) -> Result<(usize, Option<String>)> {
    fn take<'a>(raw: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
        let (head, tail) = raw.split_at_checked(length).context("truncated response")?;
        *raw = tail;
        Ok(head)
    }
    fn read_uleb(raw: &mut &[u8]) -> Result<usize> {
        let mut result = 0;
        for shift in (0..63).step_by(7) {
            let byte = take(raw, 1)?[0];
            result |= usize::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(result);
            }
        }
        bail!("invalid Quack integer")
    }
    let (mut kind, mut connection) = (None, None);
    loop {
        match u16::from_le_bytes(take(&mut raw, 2)?.try_into()?) {
            u16::MAX => return Ok((kind.context("no message kind")?, connection)),
            1 => kind = Some(read_uleb(&mut raw)?),
            2 => {
                let length = read_uleb(&mut raw)?;
                connection = Some(String::from_utf8(take(&mut raw, length)?.to_vec())?);
            }
            3 => drop(read_uleb(&mut raw)?),
            field => bail!("unexpected Quack header field {field}"),
        }
    }
}

fn connect_request(token: &str) -> Vec<u8> {
    quack_request(1, None, &[(1, string(token)), (4, uleb(1)), (5, uleb(1))])
}

fn arrow_rows(body: &[u8]) -> Result<Vec<Value>> {
    let batches =
        arrow_ipc::reader::StreamReader::try_new(body, None)?.collect::<Result<Vec<_>, _>>()?;
    Ok(flight::rows(&batches)?)
}

fn assert_closed(port: &str) -> Result<()> {
    let address: SocketAddr = format!("127.0.0.1:{port}").parse()?;
    match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
        Ok(_) => bail!("stopped listener remains reachable: {address}"),
        Err(error) => ensure!(error.kind() == ErrorKind::ConnectionRefused, "{error}"),
    }
    Ok(())
}

async fn listeners(tls: bool) -> Result<()> {
    let mut loaded = Loaded::start()?;
    let token = auth::secret();
    let mut config = String::from("shutdown_grace_secs = 1\n");
    config += &auth::token("smoke", &token, "smoke", auth::WRITE_SCOPES);
    let mut certificate = None;
    if tls {
        config += auth::TLS;
        let generated = auth::certificate(&["localhost", "127.0.0.1"])?;
        generated.write(loaded.directory.path())?;
        certificate = Some(generated.certificate);
    }
    let config = loaded.file("duckflight.toml", &config)?;
    let client = client(certificate.as_deref())?;
    loaded
        .host
        .script("create table shared_rows(id integer); insert into shared_rows values (41)")?;

    let bind = if tls { "0.0.0.0:0" } else { "127.0.0.1:0" };
    let mut addresses = Vec::new();
    for protocol in ["http", "quack"] {
        let row = loaded.host.row(
            "select * from duckflight_serve(?, ?, config_file := ?)",
            &[protocol, bind, &config],
        )?;
        assert_eq!(row[0], protocol);
        addresses.push((protocol, row[1].as_str().context("address")?.to_owned()));
    }
    let listed = "select protocol from duckflight_servers() order by protocol";
    assert_eq!(loaded.host.query(listed, &[])?, [["http"], ["quack"]]);

    let port = |index: usize| addresses[index].1.rsplit(':').next().unwrap_or_default();
    let scheme = if tls { "https" } else { "http" };
    let url = |index, path| format!("{scheme}://127.0.0.1:{}{path}", port(index));
    let query = json!({"query": "select id from shared_rows order by id", "useCache": false});
    let read = async |token| {
        let url = url(0, "/streaming-query");
        post(&client, &url, Body::Json(query.clone()), token).await
    };
    let quack = async |message: &[u8]| {
        let (status, body) = post(&client, &url(1, "/quack"), Body::Quack(message), None).await?;
        ensure!(status == 200, "Quack answered {status}: {body:?}");
        quack_header(&body)
    };

    for credential in [None, Some("incorrect")] {
        assert_eq!(read(credential).await?.0, 401);
    }
    let (status, body) = read(Some(&token)).await?;
    assert_eq!(status, 200, "{body:?}");
    assert_eq!(arrow_rows(&body)?, [json!({"id": 41})]);

    // Negotiate binary Quack v1, execute a mutation, and observe it from both the SQL host and
    // the independent HTTP listener.
    assert_eq!(quack(&connect_request("incorrect")).await?.0, 100);
    let (kind, connection) = quack(&connect_request(&token)).await?;
    assert_eq!(kind, 2);
    let connection = connection.context("a connection ID")?;
    let mutation = quack_request(
        3,
        Some(&connection),
        &[
            (1, string("insert into shared_rows values (42)")),
            (2, vec![0, 1]),
        ],
    );
    assert_eq!(quack(&mutation).await?.0, 4);
    let stored = "select id from shared_rows order by id";
    assert_eq!(loaded.host.query(stored, &[])?, [[41], [42]]);
    let (status, body) = read(Some(&token)).await?;
    assert_eq!(status, 200, "{body:?}");
    assert_eq!(arrow_rows(&body)?, [json!({"id": 41}), json!({"id": 42})]);

    // Leave an HTTP transaction and a Quack session alive while stopping.
    let begin = async || {
        let body = Body::Json(json!({}));
        post(&client, &url(0, "/tx/begin"), body, Some(&token)).await
    };
    let (status, body) = begin().await?;
    assert_eq!(status, 200, "{body:?}");
    let transaction: Value = serde_json::from_slice(&body)?;
    let insert = Body::Json(json!({
        "operation": "insert",
        "statement": "insert into shared_rows values (99)",
        "txId": transaction["tx_id"],
    }));
    let (status, body) = post(&client, &url(0, "/streaming-mutate"), insert, Some(&token)).await?;
    assert_eq!(status, 200, "{body:?}");
    for (index, (protocol, address)) in addresses.iter().enumerate() {
        loaded.stop(protocol, address)?;
        assert_closed(port(index))?;
        let remaining: Vec<_> = addresses[index + 1..]
            .iter()
            .map(|(name, _)| [*name])
            .collect();
        assert_eq!(loaded.host.query(listed, &[])?, remaining);
    }
    assert_eq!(loaded.host.query(stored, &[])?, [[41], [42]]);

    // Each restart gets a fresh listener lifetime and can reuse its port.
    for (protocol, address) in &addresses {
        let row = loaded.host.row(
            "select * from duckflight_serve(?, ?, config_file := ?)",
            &[protocol, address, &config],
        )?;
        assert_eq!(row, [*protocol, address.as_str()]);
    }
    assert_eq!(begin().await?.0, 200);
    assert_eq!(quack(&connect_request(&token)).await?.0, 2);
    // Closing the host exercises runtime destruction with both listeners and sessions alive,
    // rather than relying only on explicit SQL stop.
    loaded.close()?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn loopback_listeners_share_the_database_stop_and_restart() -> Result<()> {
    listeners(false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_listeners_share_the_database_stop_and_restart() -> Result<()> {
    listeners(true).await
}
