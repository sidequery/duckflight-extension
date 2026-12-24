//! The chart's rendered workload and its protocol and storage contracts. Needs Helm.

use std::collections::BTreeMap;
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use duckflight_e2e::root;
use serde::Deserialize;
use serde_json::{Value, json};

const REQUIRED: [&str; 3] = [
    "image.tag=e2e",
    "auth.existingSecret=auth",
    "bootstrap.existingSecret=bootstrap",
];
const IDLE: [&str; 2] = ["idleScale.enabled=true", "idleScale.existingSecret=idle"];

fn render(settings: &[&str]) -> Result<Output> {
    let mut command = Command::new("helm");
    command
        .args(["template", "lake"])
        .arg(root().join("charts/duckflight"));
    for setting in settings {
        command.args(["--set", setting]);
    }
    command.output().context("run helm")
}

/// The rendered objects, by kind and name.
struct Objects(BTreeMap<(String, String), Value>);

impl Objects {
    fn render(settings: &[&str]) -> Result<Self> {
        let output = render(&[&REQUIRED, settings].concat())?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut objects = BTreeMap::new();
        for document in serde_yaml_ng::Deserializer::from_slice(&output.stdout) {
            let object = Value::deserialize(document)?;
            if object.is_null() {
                continue;
            }
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let key = (text(&object["kind"]), text(&object["metadata"]["name"]));
            objects.insert(key, object);
        }
        Ok(Self(objects))
    }

    fn get(&self, kind: &str, name: &str) -> &Value {
        self.0
            .get(&(kind.to_owned(), name.to_owned()))
            .unwrap_or_else(|| panic!("no {kind} {name} in {:?}", self.0.keys()))
    }

    fn worker(&self) -> &Value {
        self.get("Deployment", "lake-duckflight")
    }

    fn service(&self) -> &Value {
        self.get("Service", "lake-duckflight")
    }
}

fn pod(deployment: &Value) -> &Value {
    &deployment["spec"]["template"]["spec"]
}

/// Items of an array by their `name`.
fn named(items: &Value) -> BTreeMap<&str, &Value> {
    let items = items.as_array().expect("an array");
    items
        .iter()
        .map(|item| (item["name"].as_str().expect("a name"), item))
        .collect()
}

fn environment(deployment: &Value) -> BTreeMap<&str, &Value> {
    named(&pod(deployment)["containers"][0]["env"])
        .into_iter()
        .map(|(name, item)| (name, &item["value"]))
        .collect()
}

#[test]
fn stateless_workers_have_ephemeral_storage_and_restricted_secrets() -> Result<()> {
    let objects = Objects::render(&[])?;
    let kinds: Vec<_> = objects.0.keys().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["Deployment", "Service", "ServiceAccount"]);
    let deployment = objects.worker();
    assert_eq!(deployment["spec"]["replicas"], 2);
    let environment = environment(deployment);
    assert_eq!(environment["DUCKFLIGHT_DATABASE"], ":memory:");
    assert_eq!(environment["DUCKFLIGHT_TEMP_DIRECTORY"], "/data/spill");
    let pod = pod(deployment);
    let volumes = named(&pod["volumes"]);
    assert!(volumes["data"].get("emptyDir").is_some());
    assert!(volumes["tmp"].get("emptyDir").is_some());
    // Kubernetes reads YAML 1.1, where this is octal; the parser here keeps it as text.
    assert_eq!(volumes["auth"]["secret"]["defaultMode"], "0440");
    assert_eq!(pod["securityContext"]["fsGroup"], 10001);
    assert_eq!(
        pod["containers"][0]["securityContext"]["readOnlyRootFilesystem"],
        true
    );
    assert_eq!(pod["automountServiceAccountToken"], false);
    let service = objects.service();
    assert_eq!(service["spec"]["type"], "ClusterIP");
    assert_eq!(
        service["spec"]["selector"],
        deployment["spec"]["template"]["metadata"]["labels"]
    );
    Ok(())
}

#[test]
fn protocol_selection_keeps_service_environment_and_probe_consistent() -> Result<()> {
    for (postgres, flight, probe) in [
        (true, true, "flight"),
        (true, false, "postgres"),
        (false, true, "flight"),
    ] {
        let objects = Objects::render(&[
            &format!("postgres.enabled={postgres}"),
            &format!("flight.enabled={flight}"),
            "postgres.port=5544",
            "flight.port=34444",
        ])?;
        let environment = environment(objects.worker());
        let worker = &pod(objects.worker())["containers"][0];
        let ports = named(&worker["ports"]);
        let service_ports = named(&objects.service()["spec"]["ports"]);
        for (protocol, active, port, variable) in [
            ("postgres", postgres, 5544, "DUCKFLIGHT_PG_ADDRESS"),
            ("flight", flight, 34444, "DUCKFLIGHT_FLIGHT_ADDRESS"),
        ] {
            let address = if active {
                format!("0.0.0.0:{port}")
            } else {
                String::new()
            };
            assert_eq!(*environment[variable], address);
            assert_eq!(ports.contains_key(protocol), active);
            assert_eq!(service_ports.contains_key(protocol), active);
        }
        for name in ["startupProbe", "readinessProbe"] {
            assert_eq!(worker[name]["tcpSocket"]["port"], probe, "{name}");
        }
    }
    Ok(())
}

#[test]
fn existing_service_account_and_digest() -> Result<()> {
    let digest = format!("sha256:{}", "a".repeat(64));
    let objects = Objects::render(&[
        "serviceAccount.create=false",
        "serviceAccount.name=lake-identity",
        "automountServiceAccountToken=true",
        &format!("image.digest={digest}"),
    ])?;
    assert!(objects.0.keys().all(|(kind, _)| kind != "ServiceAccount"));
    let pod = pod(objects.worker());
    assert_eq!(pod["serviceAccountName"], "lake-identity");
    assert_eq!(pod["automountServiceAccountToken"], true);
    assert_eq!(
        pod["containers"][0]["image"],
        format!("ghcr.io/sidequery/duckflight-extension@{digest}")
    );
    Ok(())
}

#[test]
fn idle_mode_routes_both_protocols_through_one_controller() -> Result<()> {
    let objects = Objects::render(&IDLE)?;
    let worker = objects.worker();
    let proxy = objects.get("Deployment", "lake-duckflight-idle-proxy");
    assert_eq!(worker["spec"]["replicas"], 0);
    assert_eq!(proxy["spec"]["replicas"], 1);
    assert_eq!(proxy["spec"]["strategy"], json!({"type": "Recreate"}));
    let settings = environment(proxy);
    assert_eq!(settings["DUCKFLIGHT_PROXY_IDLE_TIMEOUT_SECONDS"], "3000");
    assert_eq!(settings["DUCKFLIGHT_PROXY_POSTGRES_PORT"], "5433");
    assert_eq!(settings["DUCKFLIGHT_PROXY_FLIGHT_PORT"], "31337");
    let service = objects.service();
    let backend = objects.get("Service", "lake-duckflight-workers");
    assert_eq!(
        service["spec"]["selector"],
        proxy["spec"]["template"]["metadata"]["labels"]
    );
    assert_eq!(
        backend["spec"]["selector"],
        worker["spec"]["selector"]["matchLabels"]
    );
    let rules = &objects.get("Role", "lake-duckflight-idle-proxy")["rules"];
    assert_eq!(rules[0]["resourceNames"], json!(["lake-duckflight"]));
    assert_eq!(rules[0]["verbs"], json!(["get", "patch"]));
    assert_eq!(rules[1]["verbs"], json!(["list"]));
    assert_eq!(pod(proxy)["automountServiceAccountToken"], true);
    assert_eq!(pod(worker)["automountServiceAccountToken"], false);
    assert_eq!(
        environment(worker)["DUCKFLIGHT_IDLE_EXPECTED_LISTENERS"],
        "2"
    );
    let policy = &objects.get("NetworkPolicy", "lake-duckflight-workers")["spec"];
    assert_eq!(
        policy["podSelector"]["matchLabels"],
        backend["spec"]["selector"]
    );
    let ingress = &policy["ingress"][0];
    assert_eq!(
        ingress["from"][0]["podSelector"]["matchLabels"],
        service["spec"]["selector"]
    );
    let mut ports: Vec<_> = ingress["ports"]
        .as_array()
        .context("ports")?
        .iter()
        .filter_map(|port| port["port"].as_u64())
        .collect();
    ports.sort_unstable();
    assert_eq!(ports, [4091, 5433, 31337]);
    Ok(())
}

#[test]
fn idle_mode_supports_either_protocol_independently() -> Result<()> {
    for (disabled, remaining) in [("postgres", "flight"), ("flight", "postgres")] {
        let disable = format!("{disabled}.enabled=false");
        let objects = Objects::render(&[&IDLE[..], &[&disable]].concat())?;
        let settings = environment(objects.get("Deployment", "lake-duckflight-idle-proxy"));
        let port = |protocol: &str| format!("DUCKFLIGHT_PROXY_{}_PORT", protocol.to_uppercase());
        assert!(!settings.contains_key(port(disabled).as_str()));
        assert!(settings.contains_key(port(remaining).as_str()));
    }
    Ok(())
}

#[test]
fn invalid_runtime_configuration_fails_before_install() -> Result<()> {
    let with_required = |settings: &[&'static str]| [&REQUIRED[..], settings].concat();
    for (settings, message) in [
        (
            with_required(&["idleScale.enabled=true"]),
            "idleScale.existingSecret",
        ),
        (
            with_required(&["idleScale.idleTimeoutSeconds=0"]),
            "idleTimeoutSeconds",
        ),
        (
            with_required(&[IDLE[0], IDLE[1], "idleScale.controlPort=5433"]),
            "must differ",
        ),
        (
            with_required(&[IDLE[0], IDLE[1], "flight.port=4090"]),
            "health port",
        ),
        (
            with_required(&["postgres.enabled=false", "flight.enabled=false"]),
            "at least one",
        ),
        (with_required(&["image.tag="]), "image.tag or image.digest"),
        (with_required(&["replicaCount=-1"]), "replicaCount"),
        (with_required(&["flight.port=70000"]), "port"),
        (with_required(&["flight.port=5433"]), "must differ"),
        (
            with_required(&["serviceAccount.create=false"]),
            "serviceAccount.name",
        ),
        (
            with_required(&[
                "extraEnv[0].name=DUCKFLIGHT_DATABASE",
                "extraEnv[0].value=/data/db",
            ]),
            "must not override",
        ),
        (vec![], "auth.existingSecret"),
        (vec!["auth.existingSecret=auth"], "bootstrap.existingSecret"),
    ] {
        let output = render(&settings)?;
        assert!(!output.status.success(), "{settings:?} rendered");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(errors.contains(message), "{settings:?}: {errors}");
    }
    Ok(())
}
