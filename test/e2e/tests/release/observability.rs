//! Telemetry exported by a loaded extension while real clients query it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::body::Bytes;
use axum::http::Uri;
use duckflight_e2e::flight::Client;
use duckflight_e2e::{Loaded, auth, http, pg};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message;
use serde_json::json;

const USER: &str = "testuser";
const PASSWORD: &str = "testpass";
const SERVICE: &str = "extension-observability-test";

fn attributes(items: &[KeyValue]) -> HashMap<&str, &Value> {
    items
        .iter()
        .filter_map(|item| Some((item.key.as_str(), item.value.as_ref()?.value.as_ref()?)))
        .collect()
}

fn string(attributes: &HashMap<&str, &Value>, key: &str) -> String {
    match attributes.get(key) {
        Some(Value::StringValue(value)) => value.clone(),
        value => panic!("{key} is {value:?}"),
    }
}

async fn flight(address: &str) -> Result<Client> {
    let mut client = Client::connect(address).await?;
    client.authenticate(USER, PASSWORD).await?;
    Ok(client)
}

/// Query over both protocols, then again after a restart, and return what reached the collector.
async fn exported() -> Result<Vec<(String, Bytes)>> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&requests);
    let collector = http::serve(axum::Router::new().fallback(move |uri: Uri, body: Bytes| {
        received
            .lock()
            .expect("collector")
            .push((uri.path().to_owned(), body));
        std::future::ready(([("content-type", "application/x-protobuf")], ""))
    }))
    .await?;
    let endpoint = format!("http://{collector}");
    let mut loaded = Loaded::start_in(
        tempfile::tempdir()?,
        &[
            ("DUCKFLIGHT_TELEMETRY_ENABLED", "true"),
            ("DUCKFLIGHT_TELEMETRY_TRACES", "true"),
            ("DUCKFLIGHT_TELEMETRY_METRICS", "true"),
            ("DUCKFLIGHT_TELEMETRY_LOGS", "true"),
            ("DUCKFLIGHT_SAMPLE_RATIO", "1"),
            ("DUCKFLIGHT_TELEMETRY_LOG_LEVEL", "info"),
            ("DUCKFLIGHT_OTLP_PROTOCOL", "http/protobuf"),
            ("DUCKFLIGHT_OTLP_ENDPOINT", &endpoint),
            ("DUCKFLIGHT_SERVICE_NAME", SERVICE),
            ("DUCKFLIGHT_METRICS_INTERVAL_MS", "60000"),
            ("DUCKFLIGHT_PROFILE_MODE", "detailed"),
            ("DUCKFLIGHT_PROFILE_SAMPLE_RATIO", "1"),
        ],
    )?;
    let config = loaded.file("auth.toml", &auth::user(USER, PASSWORD))?;
    loaded
        .host
        .script("create table host_visible as select * from range(17)")?;
    let profiling = "select value from duckdb_settings() where name = 'enable_profiling'";
    let before = loaded.host.query(profiling, &[])?;

    let pg_address = loaded.serve("pgwire", &config)?;
    let flight_address = loaded.serve("flight", &config)?;
    let client = pg::connect(&pg_address, USER, PASSWORD, "duckflight").await?;
    let sum = "select sum(range)::bigint as total from host_visible";
    let count = "select count(*) as n from host_visible";
    assert_eq!(pg::rows(&client, sum).await?, [["136"]]);
    pg::error(&client, "select missing_observability_function()").await?;
    assert_eq!(pg::rows(&client, count).await?, [["17"]]);
    drop(client);
    let mut client = flight(&flight_address).await?;
    assert_eq!(client.query(sum).await?, [json!({"total": 136})]);
    assert_eq!(loaded.host.query(profiling, &[])?, before);
    loaded.stop("pgwire", &pg_address)?;
    loaded.stop("flight", &flight_address)?;

    // A stopped service flushes but does not shut down the shared providers.
    let flight_address = loaded.serve("flight", &config)?;
    let mut client = flight(&flight_address).await?;
    assert_eq!(client.query(count).await?, [json!({"n": 17})]);
    loaded.stop("flight", &flight_address)?;
    loaded.close()?;
    let requests = std::mem::take(&mut *requests.lock().expect("collector"));
    Ok(requests)
}

#[tokio::test(flavor = "multi_thread")]
async fn traces_logs_and_metrics_cover_every_query() -> Result<()> {
    let (mut spans, mut logs, mut metrics, mut resources) = (vec![], vec![], vec![], vec![]);
    for (path, body) in exported().await? {
        match path.as_str() {
            "/v1/traces" => {
                for group in ExportTraceServiceRequest::decode(body)?.resource_spans {
                    resources.extend(group.resource);
                    spans.extend(group.scope_spans.into_iter().flat_map(|scope| scope.spans));
                }
            }
            "/v1/logs" => {
                for group in ExportLogsServiceRequest::decode(body)?.resource_logs {
                    logs.extend(
                        group
                            .scope_logs
                            .into_iter()
                            .flat_map(|scope| scope.log_records),
                    );
                }
            }
            "/v1/metrics" => {
                for group in ExportMetricsServiceRequest::decode(body)?.resource_metrics {
                    metrics.extend(
                        group
                            .scope_metrics
                            .into_iter()
                            .flat_map(|scope| scope.metrics),
                    );
                }
            }
            _ => {}
        }
    }
    let queries: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "duckflight.query")
        .map(|span| (span, attributes(&span.attributes)))
        .collect();
    assert_eq!(queries.len(), 5, "one span per query");
    // Logs also carry connection lifecycle events; count only query completions.
    let completions = logs
        .iter()
        .filter(|log| log.event_name == "duckflight.query.finished");
    assert_eq!(completions.count(), 5, "one completion log per query");

    assert!(!resources.is_empty());
    for resource in &resources {
        let resource = attributes(&resource.attributes);
        assert_eq!(string(&resource, "duckflight.surface"), "extension");
        assert_eq!(string(&resource, "service.name"), SERVICE);
    }
    let both = HashSet::from(["pgwire".to_owned(), "flight".to_owned()]);
    let protocols: HashSet<_> = queries
        .iter()
        .map(|(_, attributes)| string(attributes, "network.protocol.name"))
        .collect();
    assert!(protocols.is_superset(&both), "{protocols:?}");
    let profiled: HashSet<_> = queries
        .iter()
        .filter(|(span, _)| {
            span.events
                .iter()
                .any(|event| event.name == "duckdb.profile")
        })
        .map(|(_, attributes)| string(attributes, "network.protocol.name"))
        .collect();
    assert!(profiled.is_superset(&both), "{profiled:?}");
    assert!(
        queries
            .iter()
            .any(|(_, attributes)| string(attributes, "duckflight.outcome") == "error")
    );
    for (_, attributes) in &queries {
        assert_eq!(attributes["duckflight.attempts"], &Value::IntValue(1));
    }
    assert!(logs.iter().any(|log| {
        !log.trace_id.is_empty() && queries.iter().any(|(span, _)| span.span_id == log.span_id)
    }));
    assert!(
        metrics
            .iter()
            .any(|metric| metric.name == "duckflight.queries.total")
    );
    Ok(())
}
