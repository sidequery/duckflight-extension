//! A direct-DuckDB baseline, and a comparison of full-dataset Flight SQL results with it.
//!
//! Run on the dedicated Linux benchmark host after benchmark.sh. This is a same-file comparison,
//! not a second standalone ClickBench submission.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{DUCKDB_VERSION, Harness, Row};

/// Equal text, or numbers within floating aggregate rounding. Integers have to match exactly.
fn same_value(left: &Option<String>, right: &Option<String>) -> bool {
    if left == right {
        return true;
    }
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    let is_float = |text: &str| text.contains(['.', 'e', 'E']);
    if !is_float(left) && !is_float(right) {
        return false;
    }
    let (Ok(left), Ok(right)) = (left.parse::<f64>(), right.parse::<f64>()) else {
        return false;
    };
    (left - right).abs() <= f64::max(1e-10 * f64::max(left.abs(), right.abs()), 1e-9)
}

/// Match row multisets, allowing floating aggregate rounding differences.
pub fn same_rows(expected: &[Row], actual: &[Row]) -> bool {
    let mut remaining: Vec<_> = actual.iter().collect();
    expected.len() == actual.len()
        && expected.iter().all(|row| {
            let found = remaining.iter().position(|candidate| {
                row.len() == candidate.len()
                    && row.iter().zip(*candidate).all(|(a, b)| same_value(a, b))
            });
            found.map(|index| remaining.swap_remove(index)).is_some()
        })
}

/// Break the ties a final LIMIT leaves open by ordering by every column.
pub fn ordered_validation_sql(sql: &str, columns: usize) -> Result<String> {
    static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bLIMIT \d+(?: OFFSET \d+)?;\s*$").expect("a valid pattern")
    });
    static ORDER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bORDER BY\b").expect("a valid pattern"));
    let limit = LIMIT
        .find(sql)
        .context("cannot resolve a difference without a final LIMIT")?;
    let prefix = sql[..limit.start()].trim_end();
    let separator = if ORDER.is_match(prefix) {
        ", "
    } else {
        " ORDER BY "
    };
    let columns: Vec<_> = (1..=columns).map(|column| column.to_string()).collect();
    Ok(format!(
        "{prefix}{separator}{} {}",
        columns.join(", "),
        limit.as_str()
    ))
}

fn save(output: &Path, report: &Value) -> Result<()> {
    Ok(fs::write(output, serde_json::to_string_pretty(report)?)?)
}

fn entries(report: &mut Value) -> Result<&mut Vec<Value>> {
    report["queries"]
        .as_array_mut()
        .context("the report's queries")
}

pub async fn run(harness: &Harness, output: &Path, resolve_only: bool) -> Result<()> {
    let queries = harness.queries()?;
    if resolve_only {
        let mut report = serde_json::from_str(&fs::read_to_string(output)?)?;
        return resolve_ties(harness, output, &mut report, &queries).await;
    }
    let mut report = json!({"duckdb_version": DUCKDB_VERSION, "queries": []});
    let mut expected = Vec::new();
    harness.stop()?;
    harness.require_full_dataset()?;
    for (index, sql) in queries.iter().enumerate() {
        let status = Command::new("sudo")
            .args(["sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"])
            .status()?;
        ensure!(status.success(), "could not drop the page cache");
        let mut times = Vec::new();
        let mut rows = Vec::new();
        for _ in 0..3 {
            // Match the native DuckDB entry: a fresh host process per try.
            let (result, seconds) = harness.timed_direct(sql)?;
            rows = result;
            times.push(seconds);
        }
        println!("Direct query {}: {times:?}", index + 1);
        expected.push(rows);
        entries(&mut report)?.push(json!({"query": index + 1, "direct_seconds": times}));
        save(output, &report)?;
    }
    harness.start().await?;
    let compared = compare(harness, output, &mut report, &queries, &expected).await;
    harness.stop()?;
    if compared? {
        report["validation"] = json!("All 43 query result multisets agree.");
        save(output, &report)
    } else {
        resolve_ties(harness, output, &mut report, &queries).await
    }
}

/// Compare every query's Flight result with the direct one. Returns whether all match.
async fn compare(
    harness: &Harness,
    output: &Path,
    report: &mut Value,
    queries: &[String],
    expected: &[Vec<Row>],
) -> Result<bool> {
    let mut connection = harness.connect().await?;
    let mut all = true;
    for (index, (sql, direct)) in queries.iter().zip(expected).enumerate() {
        let actual = connection.query(sql).await?.rows;
        let matches = same_rows(direct, &actual);
        let entry = &mut entries(report)?[index];
        entry["flight_matches"] = json!(matches);
        entry["row_count"] = json!(actual.len());
        if !matches {
            all = false;
            entry["direct_rows"] = json!(direct);
            entry["flight_rows"] = json!(actual);
        }
        save(output, report)?;
        let outcome = if matches {
            "matches"
        } else {
            "REVIEW REQUIRED"
        };
        println!("Flight query {}: {outcome}", index + 1);
    }
    Ok(all)
}

async fn resolve_ties(
    harness: &Harness,
    output: &Path,
    report: &mut Value,
    queries: &[String],
) -> Result<()> {
    harness.stop()?;
    let mut pending = Vec::new();
    for (index, entry) in entries(report)?.iter_mut().enumerate() {
        if entry["flight_matches"] == json!(true) {
            continue;
        }
        let columns = entry["direct_rows"][0]
            .as_array()
            .context("a differing row")?;
        let sql = ordered_validation_sql(&queries[index], columns.len())?;
        entry["validation_query"] = json!(sql);
        let expected = harness.direct(&sql)?;
        pending.push((index, sql, expected));
    }
    harness.start().await?;
    let validated = validate(harness, output, report, &pending).await;
    harness.stop()?;
    let failures = validated?;
    ensure!(
        failures.is_empty(),
        "substantive result differences: {failures:?}"
    );
    report["validation"] = json!(
        "All 43 queries agree; nonunique LIMIT ordering resolved with validation-only tie \
         breakers. Timed SQL unchanged."
    );
    save(output, report)
}

/// Rerun differing queries with a deterministic order and return the ones that still differ.
async fn validate(
    harness: &Harness,
    output: &Path,
    report: &mut Value,
    pending: &[(usize, String, Vec<Row>)],
) -> Result<Vec<usize>> {
    let mut connection = harness.connect().await?;
    let mut failures = Vec::new();
    for (index, sql, expected) in pending {
        let actual = connection.query(sql).await?.rows;
        let matches = same_rows(expected, &actual);
        let entry = &mut entries(report)?[*index];
        entry["deterministic_order_matches"] = json!(matches);
        if !matches {
            failures.push(index + 1);
            entry["validation_direct_rows"] = json!(expected);
            entry["validation_flight_rows"] = json!(actual);
        }
        save(output, report)?;
        println!("Deterministic validation query {}: {matches}", index + 1);
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[&[&str]]) -> Vec<Row> {
        rows.iter()
            .map(|row| row.iter().map(|value| Some((*value).to_owned())).collect())
            .collect()
    }

    #[test]
    fn multisets_keep_duplicates_and_exact_integers() {
        let pair = rows(&[&["1", "2.0"], &["1", "2.0"]]);
        assert!(same_rows(
            &pair,
            &rows(&[&["1", "2.00000000001"], &["1", "2"]])
        ));
        assert!(!same_rows(
            &rows(&[&["1"], &["1"]]),
            &rows(&[&["1"], &["2"]])
        ));
        assert!(!same_rows(&rows(&[&["1"]]), &rows(&[&["1"], &["1"]])));
        assert!(!same_rows(
            &rows(&[&["9007199254740993"]]),
            &rows(&[&["9007199254740992"]])
        ));
        assert!(!same_rows(&rows(&[&["1.0"]]), &rows(&[&["1.1"]])));
        assert!(!same_rows(&[vec![None]], &rows(&[&["0.0"]])));
    }

    #[test]
    fn validation_order_extends_the_primary_order() {
        let sql = "select a, count(*) as c from t group by a order by c desc limit 2;";
        assert_eq!(
            ordered_validation_sql(sql, 2).unwrap(),
            "select a, count(*) as c from t group by a order by c desc, 1, 2 limit 2;"
        );
        assert_eq!(
            ordered_validation_sql("select a from t limit 1 offset 1;", 1).unwrap(),
            "select a from t ORDER BY 1 limit 1 offset 1;"
        );
    }

    #[test]
    fn a_difference_without_a_limit_requires_investigation() {
        assert!(ordered_validation_sql("select count(*) from hits;", 1).is_err());
    }
}
