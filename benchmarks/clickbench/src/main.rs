//! Command line of the ClickBench hooks. See README.md.

use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result, bail, ensure};
use duckflight_clickbench::harness::Harness;
use duckflight_clickbench::{baseline, results};

const USAGE: &str = "usage:
  duckflight-clickbench install|load|start|stop|check|query|data-size [--state DIRECTORY]
  duckflight-clickbench baseline [--state DIRECTORY] [--output FILE] [--resolve-ties]
  duckflight-clickbench summarize LOG OUTPUT --date YYYY-MM-DD --machine NAME";

#[tokio::main]
async fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut positional = Vec::new();
    let mut state = env::var_os("DUCKFLIGHT_BENCH_STATE").map(PathBuf::from);
    let (mut output, mut date, mut machine, mut nonce) = (None, None, None, None);
    let mut resolve_ties = false;
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut value = || {
            arguments
                .next()
                .with_context(|| format!("{argument} needs a value"))
        };
        match argument.as_str() {
            "--state" => state = Some(value()?.into()),
            "--output" => output = Some(PathBuf::from(value()?)),
            "--date" => date = Some(value()?),
            "--machine" => machine = Some(value()?),
            "--nonce" => nonce = Some(value()?),
            "--resolve-ties" => resolve_ties = true,
            option if option.starts_with("--") => bail!("unknown option {option}\n{USAGE}"),
            _ => positional.push(argument),
        }
    }
    let state = state.unwrap_or_else(|| root.join(".state"));
    let harness = Harness::new(root, &state)?;
    let positional: Vec<_> = positional.iter().map(String::as_str).collect();
    match positional.as_slice() {
        ["install"] => harness.install(),
        ["start"] => harness.start().await,
        ["stop"] => harness.stop(),
        ["check"] => harness.check().await,
        ["query"] => harness.query_hook().await,
        ["load"] => {
            harness.load()?;
            harness.start().await
        }
        ["data-size"] => {
            println!("{}", harness.data_size()?);
            Ok(())
        }
        ["serve"] => harness.serve(&nonce.context("serve is started by the start hook")?),
        ["baseline"] => {
            let output = output.unwrap_or_else(|| root.join("baseline.json"));
            baseline::run(&harness, &output, resolve_ties).await
        }
        ["summarize", log, output] => {
            let date = date.context("--date is required")?;
            ensure!(results::is_date(&date), "--date must be YYYY-MM-DD: {date}");
            let result = results::submission(
                &fs::read_to_string(root.join("template.json"))?,
                &fs::read_to_string(log)?,
                &date,
                &machine.context("--machine is required")?,
            )?;
            let output = Path::new(output);
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }
            Ok(fs::write(output, result)?)
        }
        _ => bail!("{USAGE}"),
    }
}
