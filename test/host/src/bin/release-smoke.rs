//! Run the release SQL smoke suite against a supplied DuckDB CLI.
//!
//!     release-smoke CLI EXTENSION [--expected-source-id ID]

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use duckflight_test_host::Host;
use serde_json::Value;

const SUITE: &str = include_str!("../../../release/duckflight.test");

#[derive(Debug, PartialEq)]
struct Query {
    line: usize,
    sql: String,
    expected: Vec<String>,
}

/// Parse the sqllogictest subset the suite uses. Anything else is an error, so that a construct
/// this runner does not implement cannot pass unnoticed.
fn parse(suite: &str) -> Result<Vec<Query>> {
    let mut queries = Vec::new();
    let mut lines = suite.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') || line == "require duckflight" {
            continue;
        }
        let words: Vec<_> = line.split_whitespace().collect();
        let supported = words.len() == 2
            && words[0] == "query"
            && words[1].chars().all(|kind| matches!(kind, 'T' | 'I' | 'R'));
        ensure!(
            supported,
            "line {}: unsupported smoke statement: {line}",
            index + 1
        );
        let mut sql = Vec::new();
        loop {
            let (_, line) = lines
                .next()
                .with_context(|| format!("line {}: query without a result", index + 1))?;
            if line.trim_end() == "----" {
                break;
            }
            ensure!(
                !line.trim().is_empty(),
                "line {}: query without a result",
                index + 1
            );
            sql.push(line);
        }
        let expected: Vec<_> = lines
            .by_ref()
            .map(|(_, line)| line.to_owned())
            .take_while(|line| !line.is_empty())
            .collect();
        ensure!(
            !sql.is_empty() && !expected.is_empty(),
            "line {}: empty query",
            index + 1
        );
        queries.push(Query {
            line: index + 1,
            sql: sql.join("\n"),
            expected,
        });
    }
    ensure!(!queries.is_empty(), "the smoke suite has no queries");
    Ok(queries)
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::String(value) => value.clone(),
        value => value.to_string(),
    }
}

fn main() -> Result<()> {
    let mut paths = Vec::new();
    let mut expected_source_id = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--expected-source-id" {
            expected_source_id = Some(arguments.next().context("missing source ID")?);
        } else {
            paths.push(PathBuf::from(argument));
        }
    }
    let [cli, extension] = paths.as_slice() else {
        bail!("usage: release-smoke CLI EXTENSION [--expected-source-id ID]");
    };
    let queries = parse(SUITE)?;
    let directory = tempfile::tempdir()?;
    let mut host = Host::start(&cli.canonicalize()?, directory.path())?;
    let version: Vec<_> = host.row("pragma version", &[])?.iter().map(text).collect();
    if let Some(expected) = expected_source_id {
        ensure!(
            version[1] == expected,
            "expected DuckDB source ID {expected}, got {version:?}"
        );
    }
    host.load(extension)?;
    for query in &queries {
        let actual: Vec<_> = host
            .query(&query.sql, &[])?
            .iter()
            .map(|row| row.iter().map(text).collect::<Vec<_>>().join("\t"))
            .collect();
        ensure!(
            actual == query.expected,
            "line {}: expected {:?}, got {actual:?}",
            query.line,
            query.expected
        );
    }
    host.close()?;
    println!(
        "PASS {} release smoke queries on {}",
        queries.len(),
        version.join(" ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_queries_with_their_results() {
        let queries =
            parse("# note\nrequire duckflight\n\nquery TI\nselect 'a',\n  1;\n----\na\t1\n\n");
        assert_eq!(
            queries.unwrap(),
            [Query {
                line: 4,
                sql: "select 'a',\n  1;".to_owned(),
                expected: vec!["a\t1".to_owned()],
            }]
        );
        parse(SUITE).unwrap();
    }

    #[test]
    fn rejects_constructs_it_does_not_run() {
        for suite in [
            "statement ok\nselect 1;\n",
            "query I rowsort\nselect 1;\n----\n1\n",
            "skipif x\nquery I\nselect 1;\n----\n1\n",
            "query I\nselect 1;\n\n",
            "require httpfs\n",
            "",
        ] {
            assert!(parse(suite).is_err(), "accepted {suite:?}");
        }
    }
}
