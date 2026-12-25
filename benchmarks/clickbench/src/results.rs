//! Converting the shared ClickBench driver's log to a submission result file.

use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::{Map, Value, json};

const METRICS: [(&str, &str); 4] = [
    ("Load time: ", "load_time"),
    ("Data size: ", "data_size"),
    ("Concurrent QPS: ", "concurrent_qps"),
    ("Concurrent error ratio: ", "concurrent_error_ratio"),
];

pub fn is_date(value: &str) -> bool {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])$").expect("a valid pattern")
    });
    DATE.is_match(value)
}

/// A finite, non-negative number, or null for a failure.
fn measurement(value: &Value) -> Result<Option<f64>> {
    if value.is_null() {
        return Ok(None);
    }
    let number = value.as_f64().context("not a number")?;
    ensure!(
        number.is_finite() && number >= 0.0,
        "invalid measurement {value}"
    );
    Ok(Some(number))
}

pub fn parse_log(text: &str) -> Result<Map<String, Value>> {
    let mut results = Vec::new();
    let mut metrics = Map::new();
    let mut load_time = None;
    for line in text.lines() {
        let line = line.trim_end();
        if let Some(timings) = line.trim().strip_suffix(',')
            && let Ok(Value::Array(timings)) = serde_json::from_str(timings)
        {
            ensure!(
                timings.len() == 3,
                "expected three timings per query: {line}"
            );
            for timing in &timings {
                measurement(timing).with_context(|| line.to_owned())?;
            }
            results.push(Value::Array(timings));
        }
        for (label, field) in METRICS {
            let Some(value) = line.strip_prefix(label) else {
                continue;
            };
            let value: Value = serde_json::from_str(value).with_context(|| line.to_owned())?;
            let number = measurement(&value).with_context(|| line.to_owned())?;
            if field == "load_time" {
                let number = number.context("the load time is null")?;
                load_time = Some(load_time.unwrap_or(0.0) + number);
                metrics.insert(field.to_owned(), json!(load_time));
            } else {
                metrics.insert(field.to_owned(), value);
            }
        }
    }
    ensure!(
        results.len() == 43,
        "expected 43 queries, found {}",
        results.len()
    );
    ensure!(
        metrics.len() == METRICS.len(),
        "log is missing load, size or concurrency metrics"
    );
    let size = measurement(&metrics["data_size"])?;
    ensure!(
        size.is_some_and(|size| size > 0.0),
        "log does not describe a loaded dataset"
    );
    metrics.insert("result".to_owned(), Value::Array(results));
    Ok(metrics)
}

pub fn submission(template: &str, log: &str, date: &str, machine: &str) -> Result<String> {
    let mut result: Map<String, Value> = serde_json::from_str(template)?;
    result.insert("date".to_owned(), json!(date));
    result.insert("machine".to_owned(), json!(machine));
    result.insert("cluster_size".to_owned(), json!(1));
    result.extend(parse_log(log)?);
    Ok(serde_json::to_string_pretty(&result)? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> String {
        format!(
            "installation output\nLoad time: 10.5\nLoad time: 2.5\n{}Data size: 20000000000\n\
             Concurrent QPS: 2.4\nConcurrent error ratio: 0.1\n",
            "[1.5,0.5,null],\n".repeat(43)
        )
    }

    #[test]
    fn complete_run_preserves_failures_and_accumulates_load() {
        let result = parse_log(&log()).unwrap();
        assert_eq!(result["load_time"].as_f64(), Some(13.0));
        let timings: Value = serde_json::from_str("[1.5,0.5,null]").unwrap();
        assert_eq!(result["result"], Value::Array(vec![timings; 43]));
        assert_eq!(result["concurrent_error_ratio"].as_f64(), Some(0.1));
        let template = include_str!("../template.json");
        let submission = submission(template, &log(), "2026-10-08", "c6a.4xlarge").unwrap();
        let submission: Value = serde_json::from_str(&submission).unwrap();
        assert_eq!(submission["machine"], "c6a.4xlarge");
        assert_eq!(submission["system"], "DuckFlight (Flight SQL)");
    }

    #[test]
    fn rejects_incomplete_or_invalid_runs() {
        for (from, to) in [
            ("[1.5,0.5,null],\n", ""),
            ("Concurrent QPS: 2.4", ""),
            ("[1.5,0.5,null],", "[-1,0.5,null],"),
            ("[1.5,0.5,null],", "[0.5,null],"),
            ("Data size: 20000000000", "Data size: null"),
        ] {
            assert!(
                parse_log(&log().replacen(from, to, 1)).is_err(),
                "{from:?} -> {to:?}"
            );
        }
        assert!(is_date("2026-10-08") && !is_date("2026-13-08") && !is_date("08/10/2026"));
    }
}
