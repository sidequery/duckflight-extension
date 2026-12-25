//! Tests of a bundled extension loaded into a real DuckDB host.
//!
//!     DUCKDB_CLI=duckdb DUCKFLIGHT_EXTENSION=duckflight.duckdb_extension cargo test --test release

mod accounts;
mod host_only;
mod http_quack;
mod observability;
mod oidc;
mod pgwire;
mod python_clients;
mod quack;
mod regressions;
mod sessions;
mod setup;
