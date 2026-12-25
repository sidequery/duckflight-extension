# Contributing

Contributions to the public extension shim, stable ABI, tests, and documentation are welcome.

Before opening a pull request, run:

```sh
git submodule update --init --recursive
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --manifest-path test/e2e/Cargo.toml --test build_bundled --test helm
make configure
make test_debug
```

Changes to the ABI must remain C-compatible: do not pass Rust-owned strings, collections, trait
objects, futures, or allocator-owned values across the boundary. Preserve existing ABI v1 fields and
semantics; incompatible changes require a new versioned symbol and API table.

Do not add private runtime source, runtime binaries, generated shared libraries, build directories,
credentials, or `.duckdb_extension` artifacts to the source tree. Proprietary platform core
libraries belong only in versioned release assets consumed by the bundled release build.
`core-assets.lock` may contain only immutable release URLs and verified SHA-256 values.

## End-to-end tests

`test/e2e` is a workspace of its own, so that its client libraries stay out of the extension's lock
file. Each suite states at the top of its source what it needs. The release suite runs PostgreSQL,
Flight SQL, HTTP and Quack clients against a built extension:

```sh
export DUCKDB_CLI=/path/to/duckdb DUCKFLIGHT_EXTENSION=/path/to/duckflight.duckdb_extension
cargo test --manifest-path test/e2e/Cargo.toml --test release
```

Tests are written in Rust. `test/python_clients.py` is the exception, because SQLAlchemy and the
Python ADBC drivers are what it tests; the release suite runs it with
[uv](https://docs.astral.sh/uv/).

## Documentation tests

Code blocks in the documentation tagged `doctest` run against a real host:

```sh
cargo test --manifest-path test/e2e/Cargo.toml --test docs -- --nocapture
```

This needs `DUCKDB_CLI`, and uv for the Python blocks. Leave `DUCKFLIGHT_EXTENSION` unset to test
against the published build from the Sidequery repository. The same suite checks relative links and
heading anchors; run only those checks with `--test docs links`.
Tag a new block by adding `doctest` (Python, shell), or `doctest=host`, `doctest=pg` or
`doctest=duckdb` (SQL) after its language. `test/e2e/tests/docs.rs` describes how blocks run.
