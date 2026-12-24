//! HTTP requests to the listeners, and small local servers for them to call.

use anyhow::Result;
use serde_json::Value;

pub enum Body<'a> {
    Json(Value),
    Quack(&'a [u8]),
}

pub fn client(certificate: Option<&str>) -> Result<reqwest::Client> {
    // Fails when another client installed it already, which is just as good.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(15));
    if let Some(certificate) = certificate {
        let certificate = reqwest::Certificate::from_pem(certificate.as_bytes())?;
        builder = builder.add_root_certificate(certificate);
    }
    Ok(builder.build()?)
}

pub async fn post(
    client: &reqwest::Client,
    url: &str,
    body: Body<'_>,
    token: Option<&str>,
) -> Result<(u16, Vec<u8>)> {
    let mut request = client.post(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let request = match body {
        Body::Json(value) => request.json(&value),
        Body::Quack(bytes) => request
            .header("content-type", "application/vnd.duckdb")
            .body(bytes.to_vec()),
    };
    let response = request.send().await?;
    Ok((response.status().as_u16(), response.bytes().await?.to_vec()))
}

/// Run SQL through an HTTP listener.
pub async fn sql(address: &str, token: &str, query: &str) -> Result<(u16, Vec<u8>)> {
    post(
        &client(None)?,
        &format!("http://{address}/streaming-query"),
        Body::Json(serde_json::json!({"query": query, "useCache": false})),
        Some(token),
    )
    .await
}

/// Serve `router` on a free loopback port for as long as the runtime lives.
pub async fn serve(router: axum::Router) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(address)
}
