//! The Helm chart installed on disposable k3s clusters. See `test/kubernetes/README.md`.
//!
//!     DUCKFLIGHT_IMAGE=duckflight:e2e cargo test --test kubernetes -- --exact iceberg

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use duckflight_e2e::{auth, literal, process, required, root};
use serde_json::{Value, json};

const K3S_IMAGE: &str = "rancher/k3s:v1.33.6-k3s1@sha256:d7119ab9e0054692a86a8eda454f2d3370dafc1c3a96b3ace5c5599f0c1e9f15";
const SERVICE: &str = "lake-duckflight";

struct Credentials {
    s3_access: String,
    s3_secret: String,
    postgres: String,
    password: String,
    token: String,
}

struct Suite {
    catalog: &'static str,
    image: String,
    client_image: String,
    k3d: String,
    /// A cluster to reuse, of which only the generated namespace is removed.
    reused_cluster: bool,
    cluster: String,
    namespace: String,
    directory: tempfile::TempDir,
    credentials: Credentials,
}

fn variable(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

impl Suite {
    fn new(catalog: &'static str) -> Result<Self> {
        let suffix = || auth::hex(&auth::random::<4>());
        let secret = || auth::hex(&auth::random::<20>());
        let cluster = std::env::var("K3D_CLUSTER").ok();
        Ok(Self {
            catalog,
            image: required("DUCKFLIGHT_IMAGE")?,
            client_image: variable("DUCKFLIGHT_CLIENT_IMAGE", "duckflight-e2e-client:local"),
            k3d: variable("K3D", "k3d"),
            reused_cluster: cluster.is_some(),
            cluster: cluster.unwrap_or_else(|| format!("duckflight-e2e-{}", suffix())),
            namespace: format!("lake-e2e-{}", suffix()),
            directory: tempfile::tempdir()?,
            credentials: Credentials {
                s3_access: secret(),
                s3_secret: secret(),
                postgres: secret(),
                password: secret(),
                token: secret(),
            },
        })
    }

    fn redact(&self, text: &str) -> String {
        let credentials = &self.credentials;
        [
            &credentials.s3_access,
            &credentials.s3_secret,
            &credentials.postgres,
            &credentials.password,
            &credentials.token,
        ]
        .iter()
        .fold(text.to_owned(), |text, secret| {
            text.replace(secret.as_str(), "<ephemeral-test-credential>")
        })
    }

    async fn command(&self, program: &str, arguments: &[&str], input: &str) -> Result<String> {
        let mut command = process::command(program, arguments);
        command.env("KUBECONFIG", self.directory.path().join("kubeconfig"));
        process::run(command, input, Duration::from_secs(900))
            .await
            .map_err(|error| anyhow::anyhow!(self.redact(&format!("{error:#}"))))
    }

    async fn kubectl(&self, arguments: &[&str]) -> Result<String> {
        let arguments = [&["-n", &self.namespace], arguments].concat();
        self.command("kubectl", &arguments, "").await
    }

    async fn get(&self, arguments: &[&str]) -> Result<Value> {
        let output = self
            .kubectl(&[&["get"], arguments, &["-o", "json"]].concat())
            .await?;
        Ok(serde_json::from_str(&output)?)
    }

    async fn apply(&self, objects: &[Value]) -> Result<()> {
        let list = json!({"apiVersion": "v1", "kind": "List", "items": objects});
        let arguments = ["-n", &self.namespace, "apply", "-f", "-"];
        self.command("kubectl", &arguments, &list.to_string())
            .await?;
        Ok(())
    }

    async fn secret(&self, name: &str, data: &[(&str, &str)]) -> Result<()> {
        let data: serde_json::Map<_, _> = data
            .iter()
            .map(|(key, value)| ((*key).to_owned(), json!(BASE64_STANDARD.encode(value))))
            .collect();
        self.apply(&[json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": name},
            "data": data,
        })])
        .await
    }

    async fn create_cluster(&self) -> Result<()> {
        println!(
            "Starting {} E2E on k3s cluster {}",
            self.catalog, self.cluster
        );
        if !self.reused_cluster {
            let arguments = [
                "cluster",
                "create",
                &self.cluster,
                "--image",
                K3S_IMAGE,
                "--agents",
                "1",
                "--kubeconfig-update-default=false",
                "--kubeconfig-switch-context=false",
                "--k3s-arg",
                "--disable=traefik@server:0",
                "--k3s-arg",
                "--disable=servicelb@server:0",
                "--wait",
                "--timeout",
                "180s",
            ];
            self.command(&self.k3d, &arguments, "").await?;
        }
        let config = self
            .command(&self.k3d, &["kubeconfig", "get", &self.cluster], "")
            .await?;
        auth::write_private(&self.directory.path().join("kubeconfig"), &config)?;
        self.command("kubectl", &["create", "namespace", &self.namespace], "")
            .await?;
        let images = [
            "image",
            "import",
            &self.image,
            &self.client_image,
            "--cluster",
            &self.cluster,
        ];
        self.command(&self.k3d, &images, "").await?;
        let credentials = &self.credentials;
        self.secret(
            "test-credentials",
            &[
                ("S3_ACCESS_KEY", &credentials.s3_access),
                ("S3_SECRET_KEY", &credentials.s3_secret),
                ("POSTGRES_PASSWORD", &credentials.postgres),
                ("CLIENT_PASSWORD", &credentials.password),
                ("CLIENT_TOKEN", &credentials.token),
            ],
        )
        .await
    }

    /// Create the workers' Secrets and return their certificate.
    async fn worker_secrets(&self, init: &str) -> Result<String> {
        let certificate = auth::certificate(&[
            SERVICE,
            &format!("{SERVICE}.{}.svc", self.namespace),
            &format!("{SERVICE}.{}.svc.cluster.local", self.namespace),
        ])?;
        let config = format!(
            "{}{}{}",
            auth::user("e2e", &self.credentials.password),
            auth::token(
                "reader",
                &self.credentials.token,
                "reader",
                auth::READ_SCOPES
            ),
            auth::TLS
        );
        self.secret(
            "worker-auth",
            &[
                ("duckflight.toml", &config),
                ("server.crt", &certificate.certificate),
                ("server.key", &certificate.key),
            ],
        )
        .await?;
        self.secret("client-tls", &[("server.crt", &certificate.certificate)])
            .await?;
        self.secret("worker-bootstrap", &[("init.sql", init)])
            .await?;
        Ok(certificate.certificate)
    }

    async fn install(&self, extra: Value) -> Result<()> {
        let (repository, tag) = self.image.rsplit_once(':').context("an image tag")?;
        let mut values = json!({
            "image": {"repository": repository, "tag": tag, "pullPolicy": "Never"},
            "auth": {"existingSecret": "worker-auth"},
            "bootstrap": {"existingSecret": "worker-bootstrap"},
            "duckdb": {"memoryLimit": "512MB", "threads": 1},
            "resources": {
                "requests": {"cpu": "100m", "memory": "512Mi", "ephemeral-storage": "256Mi"},
                "limits": {"cpu": "1", "memory": "1Gi", "ephemeral-storage": "2Gi"},
            },
        });
        for (key, value) in extra.as_object().context("chart values")? {
            values[key] = value.clone();
        }
        let file = self.directory.path().join("values.json");
        fs::write(&file, values.to_string())?;
        let chart = root().join("charts/duckflight");
        let arguments = [
            "upgrade",
            "--install",
            "lake",
            chart.to_str().context("a UTF-8 path")?,
            "--namespace",
            &self.namespace,
            "--values",
            file.to_str().context("a UTF-8 path")?,
            "--wait",
            "--timeout",
            "5m",
        ];
        self.command("helm", &arguments, "").await?;
        Ok(())
    }

    /// Run the client in the cluster, against the Service or one worker.
    async fn job(&self, mode: &str, pod: &str, account: &str, limit: Duration) -> Result<()> {
        let name = format!("{mode}-{}", auth::hex(&auth::random::<3>()));
        let seeding = matches!(mode, "seed" | "append");
        self.apply(&[json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": name},
            "spec": {
                "backoffLimit": 0,
                "activeDeadlineSeconds": limit.as_secs(),
                "template": {"spec": {
                    "serviceAccountName": account,
                    "restartPolicy": "Never",
                    "containers": [{
                        "name": "client",
                        "image": self.client_image,
                        "imagePullPolicy": "Never",
                        "args": [mode],
                        "envFrom": [{"secretRef": {"name": "test-credentials"}}],
                        "env": [
                            {"name": "TEST_CATALOG", "value": self.catalog},
                            {"name": "TEST_HOST", "value": SERVICE},
                            {"name": "TEST_POD_IP", "value": pod},
                        ],
                        "volumeMounts": [
                            {"name": "tls", "mountPath": "/run/test", "readOnly": true},
                        ],
                    }],
                    "volumes": [{
                        "name": "tls",
                        "secret": {"secretName": "client-tls", "optional": seeding},
                    }],
                }},
            },
        })])
        .await?;
        let logs = format!("job/{name}");
        let deadline = Instant::now() + limit + Duration::from_secs(30);
        while Instant::now() < deadline {
            let job = self.get(&["job", &name]).await?;
            let count = |state: &str| job["status"][state].as_u64().unwrap_or_default();
            if count("succeeded") > 0 {
                print!("{}", self.redact(&self.kubectl(&["logs", &logs]).await?));
                return Ok(());
            }
            if count("failed") > 0 {
                bail!(
                    "{mode}: {}",
                    self.redact(&self.kubectl(&["logs", &logs]).await?)
                );
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        bail!("E2E client job {name} exceeded its deadline")
    }

    async fn lake_job(&self, mode: &str, pod: &str) -> Result<()> {
        self.job(mode, pod, "default", Duration::from_secs(240))
            .await
    }

    /// The name, UID and address of each worker.
    async fn workers(&self) -> Result<Vec<[String; 3]>> {
        let pods = self
            .get(&["pods", "-l", "app.kubernetes.io/instance=lake"])
            .await?;
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        Ok(pods["items"]
            .as_array()
            .context("pods")?
            .iter()
            .map(|pod| {
                [
                    text(&pod["metadata"]["name"]),
                    text(&pod["metadata"]["uid"]),
                    text(&pod["status"]["podIP"]),
                ]
            })
            .collect())
    }

    async fn rollout(&self, deployment: &str) -> Result<()> {
        let deployment = format!("deployment/{deployment}");
        self.kubectl(&["rollout", "status", &deployment, "--timeout=300s"])
            .await?;
        Ok(())
    }

    fn bootstrap(&self) -> String {
        let catalog = self.catalog;
        let credentials = &self.credentials;
        let mut allowed = vec![format!("s3://warehouse/{catalog}/")];
        let attach = if catalog == "ducklake" {
            format!(
                "install postgres; load postgres; install ducklake; load ducklake;
                 attach 'ducklake:postgres:host=postgres dbname=ducklake_catalog user=postgres \
                 password={}' as lake (data_path 's3://warehouse/ducklake/', read_only);",
                credentials.postgres
            )
        } else {
            // DuckDB 2.0 checks Iceberg REST catalog requests against the same policy.
            allowed.push("http://iceberg:8181/".to_owned());
            "install iceberg; load iceberg;
             attach '' as lake (type iceberg, endpoint 'http://iceberg:8181',
                 authorization_type 'none', read_only);"
                .to_owned()
        };
        let allowed: Vec<_> = allowed.iter().map(|path| literal(path)).collect();
        format!(
            "install httpfs; load httpfs;
             create secret storage (type s3, key_id '{}', secret '{}',
                 endpoint 'object-store:8333', url_style 'path', use_ssl false,
                 scope 's3://warehouse/{catalog}/');
             {attach}
             set allowed_directories=[{}];
             set max_temp_directory_size='256MiB';\n",
            credentials.s3_access,
            credentials.s3_secret,
            allowed.join(", ")
        )
    }

    async fn lake(&self) -> Result<()> {
        self.create_cluster().await?;
        let storage = json!({"identities": [{
            "name": "e2e",
            "credentials": [{
                "accessKey": self.credentials.s3_access,
                "secretKey": self.credentials.s3_secret,
            }],
            "actions": ["Admin", "Read", "Write", "List", "Tagging"],
        }]});
        self.secret("storage-auth", &[("s3.json", &storage.to_string())])
            .await?;
        let fixtures = root().join("test/kubernetes/fixtures");
        for name in ["storage", self.catalog] {
            let fixture = fixtures.join(format!("{name}.yaml"));
            self.kubectl(&["apply", "-f", fixture.to_str().context("a UTF-8 path")?])
                .await?;
        }
        self.rollout("object-store").await?;
        self.rollout(if self.catalog == "ducklake" {
            "postgres"
        } else {
            "iceberg"
        })
        .await?;
        println!("Catalog and S3 fixtures ready; seeding external lake data");
        self.lake_job("seed", "").await?;
        println!("Installing the chart with two query workers");
        self.worker_secrets(&self.bootstrap()).await?;
        self.install(json!({"spill": {"sizeLimit": "512Mi"}}))
            .await?;

        let workers = self.workers().await?;
        ensure!(workers.len() == 2, "{workers:?}");
        self.lake_job("verify", "").await?; // Service DNS and actual load-balancing path.
        for [_, _, address] in &workers {
            self.lake_job("verify", address).await?;
        }
        self.lake_job("append", "").await?; // The external writer creates a new catalog snapshot.
        for [_, _, address] in &workers {
            self.lake_job("verify-updated", address).await?;
        }
        let removed = &workers[0][0];
        self.kubectl(&["delete", "pod", removed, "--wait=true", "--timeout=120s"])
            .await?;
        self.rollout(SERVICE).await?;
        let replacements = self.workers().await?;
        let fresh: Vec<_> = replacements
            .iter()
            .filter(|[_, uid, _]| workers.iter().all(|[_, previous, _]| previous != uid))
            .collect();
        ensure!(
            replacements.len() == 2 && fresh.len() == 1,
            "{workers:?} became {replacements:?}"
        );
        self.lake_job("verify-updated", &fresh[0][2]).await?;
        self.lake_job("verify-updated", "").await?;
        let claims = self.get(&["pvc"]).await?;
        ensure!(claims["items"] == json!([]), "{claims}");
        println!(
            "PASS {}: Helm install, both replicas/protocols, live catalog update, worker \
             replacement/reconnect, no PVCs",
            self.catalog
        );
        Ok(())
    }

    async fn idle(&self) -> Result<()> {
        self.create_cluster().await?;
        let certificate = self.worker_secrets("select 1;\n").await?;
        let token = auth::hex(&auth::random::<32>());
        self.secret(
            "idle-control",
            &[("token", &token), ("ca.crt", &certificate)],
        )
        .await?;
        let metadata = json!({"name": "idle-client"});
        let rbac = "rbac.authorization.k8s.io";
        self.apply(&[
            json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": metadata}),
            json!({
                "apiVersion": format!("{rbac}/v1"),
                "kind": "Role",
                "metadata": metadata,
                "rules": [{
                    "apiGroups": ["apps"],
                    "resources": ["deployments"],
                    "resourceNames": [SERVICE],
                    "verbs": ["get"],
                }],
            }),
            json!({
                "apiVersion": format!("{rbac}/v1"),
                "kind": "RoleBinding",
                "metadata": metadata,
                "roleRef": {"apiGroup": rbac, "kind": "Role", "name": "idle-client"},
                "subjects": [{
                    "kind": "ServiceAccount",
                    "name": "idle-client",
                    "namespace": self.namespace,
                }],
            }),
        ])
        .await?;
        self.install(json!({"idleScale": {
            "enabled": true,
            "existingSecret": "idle-control",
            "idleTimeoutSeconds": 10,
        }}))
        .await?;
        self.job("idle", "", "idle-client", Duration::from_secs(600))
            .await
    }

    /// Save redacted status, events and logs.
    async fn diagnose(&self) -> Result<()> {
        let directory = PathBuf::from(variable("E2E_ARTIFACTS", "/tmp/duckflight-e2e-artifacts"));
        fs::create_dir_all(&directory)?;
        let logs = |label: &'static str| {
            vec![
                "logs",
                "-l",
                label,
                "--all-containers",
                "--prefix",
                "--tail=100",
            ]
        };
        for (file, arguments) in [
            ("pods.txt", vec!["get", "pods", "-o", "wide"]),
            (
                "events.txt",
                vec!["get", "events", "--sort-by=.lastTimestamp"],
            ),
            ("workers.txt", logs("app.kubernetes.io/instance=lake")),
            ("clients.txt", logs("job-name")),
            ("catalog-storage.txt", logs("fixture")),
        ] {
            let output = match self.kubectl(&arguments).await {
                Ok(output) => output,
                Err(error) => error.to_string(),
            };
            fs::write(directory.join(file), self.redact(&output))?;
        }
        eprintln!("Saved diagnostics to {}", directory.display());
        Ok(())
    }

    async fn finish(self, result: Result<()>) -> Result<()> {
        if result.is_err()
            && let Err(error) = self.diagnose().await
        {
            eprintln!("could not save diagnostics: {error:#}");
        }
        let removed = if self.reused_cluster {
            let arguments = ["delete", "namespace", &self.namespace, "--wait=false"];
            self.command("kubectl", &arguments, "").await
        } else {
            let arguments = ["cluster", "delete", &self.cluster];
            self.command(&self.k3d, &arguments, "").await
        };
        result.and(removed.map(drop))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn iceberg() -> Result<()> {
    let suite = Suite::new("iceberg")?;
    let result = suite.lake().await;
    suite.finish(result).await
}

#[tokio::test(flavor = "multi_thread")]
async fn ducklake() -> Result<()> {
    let suite = Suite::new("ducklake")?;
    let result = suite.lake().await;
    suite.finish(result).await
}

#[tokio::test(flavor = "multi_thread")]
async fn idle() -> Result<()> {
    let suite = Suite::new("idle")?;
    let result = suite.idle().await;
    suite.finish(result).await
}
