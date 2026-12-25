//! OIDC tokens checked against a JWKS endpoint, and the standard gRPC health service.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use duckflight_e2e::flight::{self, Client};
use duckflight_e2e::{Loaded, http};
use serde_json::{Value, json};
use tonic::Code;
use tonic::transport::Endpoint;
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::health_check_response::ServingStatus;
use tonic_health::pb::health_client::HealthClient;

const SERVICE: &str = "arrow.flight.protocol.FlightService";

struct Issuer {
    key: EcdsaKeyPair,
    url: String,
}

impl Issuer {
    async fn start() -> Result<Self> {
        let random = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let document = EcdsaKeyPair::generate_pkcs8(algorithm, &random)?;
        let key = EcdsaKeyPair::from_pkcs8(algorithm, document.as_ref())?;
        // An uncompressed point: a tag byte, then the two coordinates.
        let (x, y) = key.public_key().as_ref()[1..].split_at(32);
        let jwks = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "test", "alg": "ES256", "use": "sig",
            "x": BASE64_URL_SAFE_NO_PAD.encode(x), "y": BASE64_URL_SAFE_NO_PAD.encode(y),
        }]});
        let router = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || std::future::ready(axum::Json(jwks.clone()))),
        );
        Ok(Self {
            key,
            url: format!("http://{}", http::serve(router).await?),
        })
    }

    fn token(&self, group: &str, audience: &str) -> Result<String> {
        let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 300;
        let encode = |value: Value| BASE64_URL_SAFE_NO_PAD.encode(value.to_string());
        let signed = format!(
            "{}.{}",
            encode(json!({"alg": "ES256", "typ": "JWT", "kid": "test"})),
            encode(json!({
                "iss": self.url,
                "aud": audience,
                "sub": "alice",
                "groups": [group],
                "scope": "query:admin query:execute",
                "exp": expiry,
            })),
        );
        let signature = self.key.sign(&SystemRandom::new(), signed.as_bytes())?;
        Ok(format!(
            "{signed}.{}",
            BASE64_URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_tokens_follow_policy_and_health_follows_the_listener() -> Result<()> {
    let issuer = Issuer::start().await?;
    // Standalone compatibility flags must never weaken an explicit extension config.
    let environment = [("DUCKFLIGHT_FLIGHT_ALLOW_LEGACY_UNAUTHENTICATED", "1")];
    let mut loaded = Loaded::start_in(tempfile::tempdir()?, &environment)?;
    let url = &issuer.url;
    let config = loaded.file(
        "auth.toml",
        &format!(
            r#"[[oidc]]
name = "test"
issuer = "{url}"
audience = "flight"
jwks_url = "{url}/keys"
allow_http = true
algorithms = ["ES256"]
[[authorization.rules]]
provider = "oidc:test"
group = "readers"
scopes = ["query:execute"]
"#
        ),
    )?;
    let address = loaded.serve("flight", &config)?;
    let client = Client::connect(&address).await?;
    let anonymous = client.clone().list_flights().await;
    assert_eq!(anonymous.unwrap_err().code(), Code::Unauthenticated);

    let sql = "select 42 as answer";
    let mut allowed = client.clone().bearer(&issuer.token("readers", "flight")?);
    assert_eq!(allowed.query(sql).await?, [json!({"answer": 42})]);
    for token in [
        issuer.token("outsiders", "flight")?,
        issuer.token("readers", "wrong")?,
    ] {
        let (code, message) = flight::error(&mut client.clone().bearer(&token), sql).await?;
        assert!(
            matches!(code, Code::Unauthenticated | Code::PermissionDenied),
            "{code}: {message}"
        );
    }

    let channel = Endpoint::from_shared(format!("http://{address}"))?;
    let mut health = HealthClient::new(channel.connect().await?);
    let request = |service: &str| HealthCheckRequest {
        service: service.to_owned(),
    };
    for service in ["", SERVICE] {
        let status = health.check(request(service)).await?.into_inner().status();
        assert_eq!(status, ServingStatus::Serving, "{service}");
    }
    let mut watch = health.watch(request(SERVICE)).await?.into_inner();
    let status = watch.message().await?.context("a first status")?.status();
    assert_eq!(status, ServingStatus::Serving);
    let stopped = tokio::spawn(async move { watch.message().await });
    loaded.stop("flight", &address)?;
    let status = tokio::time::timeout(Duration::from_secs(5), stopped).await???;
    assert_eq!(
        status.context("a status on stop")?.status(),
        ServingStatus::NotServing
    );
    Ok(())
}
