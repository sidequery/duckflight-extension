# syntax=docker/dockerfile:1
FROM rust:1.90-bookworm@sha256:3914072ca0c3b8aad871db9169a651ccfce30cf58303e5d6f2db16d1d8a7e58f AS build
WORKDIR /build
COPY docker/cli-assets.lock docker/cli-assets.lock
RUN set -eu; platform="linux_$(dpkg --print-architecture)"; \
    record="$(awk -v platform="$platform" '$1 == platform {print $2, $3}' docker/cli-assets.lock)"; \
    test -n "$record"; set -- $record; \
    curl --fail --location --retry 3 "$2" -o /tmp/duckdb.tar.gz; \
    printf '%s  /tmp/duckdb.tar.gz\n' "$1" | sha256sum --check -; \
    tar -xzf /tmp/duckdb.tar.gz -C /usr/local/bin duckdb
COPY test/release/duckflight.test test/release/duckflight.test
COPY test/host test/host
COPY test/e2e test/e2e
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --locked --manifest-path test/e2e/Cargo.toml --bin lake-client

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
# DuckDB downloads its lake extensions over HTTPS.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /usr/local/bin/duckdb /usr/local/bin/duckdb
COPY --from=build /build/test/e2e/target/debug/lake-client /usr/local/bin/lake-client
ENTRYPOINT ["lake-client"]
