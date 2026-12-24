# Kubernetes lake E2E

This suite installs the real DuckFlight Helm chart on k3s via k3d, with two
independent query workers. It uses real services, not a mock DuckFlight core:

* Iceberg: Apache's REST catalog fixture, seeded through an independent DuckDB process.
* DuckLake: PostgreSQL metadata, seeded the same way.
* Both: SeaweedFS's S3 service with credentialed requests and actual Parquet data.
  DuckLake data inlining is disabled so the test cannot pass by reading only
  PostgreSQL catalog rows.

Each catalog test validates:

1. Helm installation, Kubernetes readiness, non-root Secret mounts, and both
   protocol listeners in the shipped scratch image.
2. Exact rows and aggregates over TLS PostgreSQL/SCRAM and TLS Flight SQL/bearer
   authentication, using Service DNS and direct connections to each worker.
3. Rejection of incorrect credentials, secret-file reads, unlocked configuration,
   and writes to the read-only lake attachment.
4. A new commit by the external writer becoming visible through both protocols
   on both already-running workers.
5. Deletion/replacement of one worker, followed by new client connections and the
   same lake queries, with no PVCs created.

The CI matrix builds the current checkout's server image, rather than using an
old published release. Fixture images and the client base images are digest-pinned;
client dependencies are locked. Fixture/catalog traffic is internal HTTP
inside the isolated test cluster; DuckFlight client traffic verifies TLS and the
Service hostname. All credentials are generated per run and are not uploaded.

## Local run

Requires Docker, k3d 5.9.0, Helm, kubectl, and Rust. Initialize the pinned
build-tool submodule before building the server:

```sh
git submodule update --init extension-ci-tools
docker build --tag duckflight:e2e .
docker build --file test/kubernetes/Dockerfile --tag duckflight-e2e-client:local .
export DUCKFLIGHT_IMAGE=duckflight:e2e
cargo test --manifest-path test/e2e/Cargo.toml --test kubernetes -- --exact iceberg --nocapture
cargo test --manifest-path test/e2e/Cargo.toml --test kubernetes -- --exact ducklake --nocapture
```

Each invocation creates and deletes a uniquely named cluster. It uses a temporary
kubeconfig and never changes the user's current context. `K3D_CLUSTER=NAME` reuses
an existing **disposable k3d test cluster** and removes only its generated test
namespace afterwards. `K3D=PATH` selects an explicit k3d binary. `DUCKFLIGHT_IMAGE` is
required: CI always supplies its checkout-built image. Older published images
omit the `librt.so.1` dependency needed by Iceberg, which this suite caught.

Failures save redacted pod status, events, and logs to `E2E_ARTIFACTS` (by default
`/tmp/duckflight-e2e-artifacts`) before cleanup. CI uploads those diagnostics. The suite does not claim to test
cloud IAM refresh, production catalog availability, in-flight query migration,
or provider-specific catalog authorization.

## Idle mode

CI runs the idle suite alongside the lake catalog suites. To run it locally with
the images and `DUCKFLIGHT_IMAGE` from above:

```sh
cargo test --manifest-path test/e2e/Cargo.toml --test kubernetes -- --exact idle --nocapture
```

The separate idle suite creates its own disposable cluster and tests both TLS
protocols against the real worker. It shortens the idle interval to 10 seconds,
then verifies cold wake from zero, idle PostgreSQL session preservation, an active
backpressured PostgreSQL result, a Flight Basic-handshake session and result
ticket retained across channel closure, an active Flight stream, explicit
`CloseSession`, sleep after cleanup, and a repeated cold wake. Readiness probes
keep running throughout and must not prevent sleep. The chart default remains
3000 seconds. API timeout/restart fencing and unsupported-core refusal are also
covered by the proxy's Rust tests; detached state and orphan engine work have
core tests. The idle suite does not need an external catalog fixture.

For local testing of an unreleased core, put the built Linux payload at
`/libduckflight_core_ffi.so` in a scratch test image and pass
`--build-arg DUCKFLIGHT_CORE_TEST_IMAGE=<local-image>` and
`--build-arg DUCKFLIGHT_CORE_TEST_SHA256=<digest>` to the server build. The build
verifies the digest. Production builds use `core-assets.lock`.
