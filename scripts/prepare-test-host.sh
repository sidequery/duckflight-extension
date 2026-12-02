#!/usr/bin/env bash
set -euo pipefail

if [[ -n "${DUCKDB_TEST_CLI:-}" ]]; then
  test -x "${DUCKDB_TEST_CLI}"
  printf '%s\n' "${DUCKDB_TEST_CLI}"
  exit
fi

# Test with the official CLI for the DuckDB release Community builds against.
release=v2.0.1
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    cli_platform=linux-amd64
    archive_sha=b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca
    ;;
  Linux-aarch64 | Linux-arm64)
    cli_platform=linux-arm64
    archive_sha=84e37891fcc45c887e30220f51a4914995cd8174139e87f8efd311ac83c956a7
    ;;
  Darwin-*)
    cli_platform=osx-universal
    archive_sha=9d6ea079e8c3b5698f559fc64e7e5e43dd21a51e8a618b29b18de4716299ca40
    ;;
  *)
    echo "No DuckDB ${release} CLI for $(uname -s) $(uname -m)" >&2
    exit 1
    ;;
esac

# Linux CI runs this on the runner after building in Docker, which leaves build/ owned by root.
cache_root="$(pwd -P)/build/test-host"
if ! mkdir -p "${cache_root}" 2>/dev/null || [[ ! -w "${cache_root}" ]]; then
  cache_root="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/duckflight-test-host"
  mkdir -p "${cache_root}"
fi
cli_dir="${cache_root}/${release}-${cli_platform}"
cli="${cli_dir}/duckdb"
if [[ ! -x "${cli}" ]]; then
  scratch="$(mktemp -d)"
  trap 'rm -rf "${scratch}"' EXIT
  curl --fail --silent --show-error --location --retry 3 \
    "https://github.com/duckdb/duckdb/releases/download/${release}/duckdb-cli-${cli_platform}.tar.gz" \
    --output "${scratch}/cli.tar.gz"
  if command -v sha256sum >/dev/null 2>&1; then
    actual_sha="$(sha256sum "${scratch}/cli.tar.gz" | awk '{print $1}')"
  else
    actual_sha="$(shasum -a 256 "${scratch}/cli.tar.gz" | awk '{print $1}')"
  fi
  if [[ "${actual_sha}" != "${archive_sha}" ]]; then
    echo "DuckDB ${release} CLI checksum mismatch" >&2
    exit 1
  fi
  mkdir -p "${cli_dir}"
  tar -xzf "${scratch}/cli.tar.gz" -C "${cli_dir}"
fi
test -x "${cli}"
printf '%s\n' "${cli}"
