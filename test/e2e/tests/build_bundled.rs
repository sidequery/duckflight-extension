//! Target selection in `scripts/build-bundled.sh`, with a substitute compiler. Needs the
//! `extension-ci-tools` submodule, make and Python, which DuckDB's build tools use.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use duckflight_e2e::root;

const HEADERS_HELPER: &str = r#"#!/bin/bash
set -eu
printf "%s\n" "$1" > "$HEADERS_LOG"
headers="${DUCKFLIGHT_DUCKDB_INCLUDE_DIR:-$1/verified-headers}"
mkdir -p "$headers"
printf "verified fixture" > "$headers/duckdb.hpp"
cd "$headers" && pwd -P
"#;
const BUNDLE_HELPER: &str = r#"#!/bin/sh
set -eu
test -d "$3"
{ printf "bundle:%s\n" "$2"; cat "$1"; } > "$4"
"#;
const UNAME: &str = r#"#!/bin/sh
case "$1" in -s) echo "$TEST_HOST_OS";; -m) echo "$TEST_HOST_ARCH";; esac
"#;
/// Make copies the synthetic extension and the real CI helper appends its metadata.
const COMPILER: &str = r#"#!/bin/sh
set -eu
target= target_dir= manifest=
while [ $# -gt 0 ]; do
  case "$1" in
    --target) target="$2"; shift ;;
    --target-dir) target_dir="$2"; shift ;;
    --manifest-path) manifest="$2"; shift ;;
  esac
  shift
done
test -n "$target"
case "$target" in *apple-darwin) suffix=dylib ;; *) suffix=so ;; esac
printf '%s\n' "$target" >> "$BUILD_LOG"
if [ -n "$manifest" ]; then
  test "$(cat "$DUCKFLIGHT_DUCKDB_INCLUDE_DIR/duckdb.hpp")" = "verified fixture"
  directory="$target_dir/$target/release"
  mkdir -p "$directory"
  printf 'core:%s' "$target" > "$directory/libduckflight_core_ffi.$suffix"
else
  directory="${CARGO_TARGET_DIR:-target}/$target/release"
  mkdir -p "$directory"
  { printf 'extension:%s\n' "$target"; cat "$DUCKFLIGHT_CORE_BUNDLE_PATH"; } \
    > "$directory/libduckflight.$suffix"
fi
"#;

struct Fixture {
    root: PathBuf,
    environment: BTreeMap<String, String>,
    _directory: tempfile::TempDir,
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).with_context(|| from.display().to_string())? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write_executable(path: &Path, contents: &str) -> Result<()> {
    fs::create_dir_all(path.parent().context("a parent directory")?)?;
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

impl Fixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let (repository, public) = (root(), base.join("public"));
        for name in [
            "scripts",
            "extension-ci-tools/makefiles",
            "extension-ci-tools/scripts",
        ] {
            copy_tree(&repository.join(name), &public.join(name))?;
        }
        fs::copy(repository.join("Makefile"), public.join("Makefile"))?;
        let output = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .context("run python3")?;
        let python = String::from_utf8(output.stdout)?.trim().to_owned();
        ensure!(!python.is_empty(), "python3 did not report its path");
        fs::create_dir_all(public.join("configure/venv/bin"))?;
        symlink(&python, public.join("configure/venv/bin/python3"))?;
        fs::write(public.join("configure/extension_version.txt"), "test")?;

        let core = base.join("core");
        fs::create_dir_all(core.join("crates/duckflight-core-ffi"))?;
        fs::write(core.join("crates/duckflight-core-ffi/Cargo.toml"), "")?;
        write_executable(
            &core.join("scripts/build-extension-core-bundle.sh"),
            BUNDLE_HELPER,
        )?;
        let mut environment: BTreeMap<_, _> = std::env::vars()
            .filter(|(key, _)| {
                !["DUCKDB_", "DUCKFLIGHT_", "CARGO"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
                    && !["MAKEFLAGS", "MFLAGS", "OS"].contains(&key.as_str())
            })
            .collect();
        let path = |name: &str| base.join(name).to_string_lossy().into_owned();
        let tools = format!(
            "{}:{}",
            path("bin"),
            environment.get("PATH").context("PATH")?
        );
        environment.extend(
            [
                ("PATH", tools),
                ("PYTHON_BIN", python),
                ("OPENSSL_DIR", path("")),
                ("BUILD_LOG", path("build.log")),
                ("HEADERS_LOG", path("headers.log")),
                ("CARGO_BUILD_TARGET", "aarch64-apple-darwin".to_owned()),
            ]
            .map(|(key, value)| (key.to_owned(), value)),
        );
        let mut fixture = Self {
            root: base,
            environment,
            _directory: directory,
        };
        write_executable(&fixture.headers_helper(), HEADERS_HELPER)?;
        for (name, contents) in [
            ("uname", UNAME),
            ("install_name_tool", "#!/bin/sh\nexit 0\n"),
            ("cargo", COMPILER),
            ("mbx", COMPILER),
        ] {
            fixture.tool(name, contents)?;
        }
        fixture.host("Darwin", "arm64", "osx_arm64")?;
        Ok(fixture)
    }

    fn linux() -> Result<Self> {
        let mut fixture = Self::new()?;
        fixture.host("Linux", "x86_64", "linux_amd64")?;
        Ok(fixture)
    }

    fn host(&mut self, system: &str, machine: &str, platform: &str) -> Result<()> {
        for (key, value) in [("TEST_HOST_OS", system), ("TEST_HOST_ARCH", machine)] {
            self.environment.insert(key.to_owned(), value.to_owned());
        }
        self.configure(platform)
    }

    fn configure(&self, platform: &str) -> Result<()> {
        Ok(fs::write(self.platform_file(), platform)?)
    }

    fn platform_file(&self) -> PathBuf {
        self.root.join("public/configure/platform.txt")
    }

    fn headers_helper(&self) -> PathBuf {
        self.root
            .join("core/scripts/prepare-extension-core-headers.sh")
    }

    fn tool(&self, name: &str, contents: &str) -> Result<()> {
        write_executable(&self.root.join("bin").join(name), contents)
    }

    fn run(&self, program: &str, arguments: &[&str], overrides: &[(&str, &str)]) -> Result<Output> {
        Command::new(program)
            .args(arguments)
            .current_dir(self.root.join("public"))
            .env_clear()
            .envs(&self.environment)
            .envs(overrides.iter().copied())
            .output()
            .with_context(|| format!("run {program}"))
    }

    fn build(&self, overrides: &[(&str, &str)]) -> Result<Output> {
        let core = self.root.join("core");
        let core = core.to_str().context("a UTF-8 path")?;
        self.run("bash", &["scripts/build-bundled.sh", core], overrides)
    }

    fn compiled(&self) -> bool {
        self.root.join("build.log").exists()
    }

    fn assert_build(&self, platform: &str, target: &str, overrides: &[(&str, &str)]) -> Result<()> {
        let output = self.build(overrides)?;
        assert!(output.status.success(), "{output:?}");
        let targets = fs::read_to_string(self.root.join("build.log"))?;
        assert_eq!(targets.lines().collect::<Vec<_>>(), [target, target]);
        let artifact = fs::read(
            self.root
                .join("public/build/release/duckflight.duckdb_extension"),
        )?;
        let contents = format!("extension:{target}\nbundle:{platform}\ncore:{target}");
        assert!(artifact.starts_with(contents.as_bytes()));
        // FIELD2 is followed by the 32-byte FIELD1 and 256-byte signature.
        let field = &artifact[artifact.len() - 320..artifact.len() - 288];
        let field = String::from_utf8(field.to_vec())?;
        assert_eq!(field.trim_end_matches('\0'), platform);
        assert_eq!(fs::read_to_string(self.platform_file())?.trim(), platform);
        let headers = overrides
            .iter()
            .find(|(key, _)| *key == "DUCKFLIGHT_CORE_TARGET_DIR")
            .map_or_else(
                || self.root.join("core/target/duckflight-extension-bundle"),
                |(_, value)| PathBuf::from(value),
            );
        let log = fs::read_to_string(self.root.join("headers.log"))?;
        assert_eq!(Path::new(log.trim()), headers);
        Ok(())
    }

    fn assert_rejected(
        &self,
        overrides: &[(&str, &str)],
        status: i32,
        message: &str,
    ) -> Result<()> {
        let output = self.build(overrides)?;
        assert_eq!(
            output.status.code(),
            Some(status),
            "{overrides:?}: {output:?}"
        );
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(errors.contains(message), "{overrides:?}: {errors}");
        assert!(!self.compiled(), "{overrides:?} compiled before failing");
        Ok(())
    }
}

#[test]
fn native_targets() -> Result<()> {
    Fixture::new()?.assert_build("osx_arm64", "aarch64-apple-darwin", &[])?;
    Fixture::linux()?.assert_build("linux_amd64", "x86_64-unknown-linux-gnu", &[])
}

#[test]
fn explicit_targets() -> Result<()> {
    let platform = ("DUCKDB_PLATFORM", "osx_amd64");
    let target = ("DUCKFLIGHT_CORE_TARGET", "x86_64-apple-darwin");
    for overrides in [&[platform][..], &[target]] {
        Fixture::new()?.assert_build("osx_amd64", "x86_64-apple-darwin", overrides)?;
    }
    Fixture::linux()?.assert_build(
        "linux_arm64",
        "aarch64-unknown-linux-gnu",
        &[("DUCKDB_PLATFORM", "linux_arm64")],
    )?;
    // Matching overrides refresh a stale configuration.
    let fixture = Fixture::new()?;
    fixture.configure("linux_arm64")?;
    fixture.assert_build("osx_amd64", "x86_64-apple-darwin", &[platform, target])
}

#[test]
fn custom_directories() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = |name: &str| fixture.root.join(name).to_string_lossy().into_owned();
    fixture.assert_build(
        "osx_arm64",
        "aarch64-apple-darwin",
        &[
            ("CARGO_TARGET_DIR", &path("extension-target")),
            ("DUCKFLIGHT_CORE_TARGET_DIR", &path("core-target")),
        ],
    )?;
    let fixture = Fixture::new()?;
    let headers = fixture.root.join("header override");
    let headers = headers.to_str().context("a UTF-8 path")?;
    fixture.assert_build(
        "osx_arm64",
        "aarch64-apple-darwin",
        &[("DUCKFLIGHT_DUCKDB_INCLUDE_DIR", headers)],
    )
}

#[test]
fn release_fetch_failure_stops_before_compiling() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(
        fixture.root.join("public/core-assets.lock"),
        format!(
            "osx_arm64 {} https://github.com/example/core/releases/download/test/core.dylib\n",
            "0".repeat(64)
        ),
    )?;
    fixture.tool("curl", "#!/bin/sh\necho 'download failed' >&2\nexit 22\n")?;
    fixture.tool(
        "release-make",
        "#!/bin/sh\nprintf 'compiled\\n' > \"$BUILD_LOG\"\n",
    )?;
    let make = format!("MAKE={}", fixture.root.join("bin/release-make").display());
    let output = fixture.run("make", &["release", &make], &[])?;
    assert!(!output.status.success());
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("download failed"), "{errors}");
    assert!(!fixture.compiled());
    Ok(())
}

#[test]
fn header_problems_stop_before_compiling() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(
        fixture.headers_helper(),
        "echo 'header checksum mismatch' >&2\nexit 1\n",
    )?;
    fixture.assert_rejected(&[], 1, "header checksum mismatch")?;
    fs::remove_file(fixture.headers_helper())?;
    fixture.assert_rejected(&[], 2, "missing DuckFlight core header preparation helper")
}

#[test]
fn ambiguous_or_unsupported_targets_stop_before_compiling() -> Result<()> {
    let fixture = Fixture::new()?;
    for (overrides, message) in [
        (
            &[
                ("DUCKDB_PLATFORM", "osx_amd64"),
                ("DUCKFLIGHT_CORE_TARGET", "aarch64-apple-darwin"),
            ][..],
            "conflicts",
        ),
        (&[("DUCKDB_PLATFORM", "linux_arm64")], "cross-OS"),
        (&[("DUCKDB_PLATFORM", "linux_amd64_musl")], "unsupported"),
        (
            &[("DUCKFLIGHT_CORE_TARGET", "aarch64-unknown-linux-musl")],
            "unsupported",
        ),
    ] {
        fixture.assert_rejected(overrides, 2, message)?;
    }
    // A stale configuration needs an explicit choice.
    fixture.configure("osx_amd64")?;
    fixture.assert_rejected(&[], 2, "does not match host")
}
