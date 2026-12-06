//! Small helpers for the CSV and provenance emitted by the baseline workers.
#![allow(dead_code)]

use crate::bench::{self, Result, require};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path, process::Command};

pub type CsvRow = BTreeMap<String, String>;

pub fn csv(path: &Path) -> Result<(Vec<String>, Vec<CsvRow>)> {
    // The checked baseline workers emit plain CSV with numeric values and
    // predefined identifier columns.
    let data = fs::read_to_string(path)?;
    let mut lines = data.lines();
    let header = lines
        .next()
        .ok_or("missing baseline CSV header")?
        .split(',')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    require(
        header.iter().all(|field| !field.is_empty()),
        "invalid baseline CSV column name",
    )?;
    let rows = lines
        .filter(|line| !line.is_empty())
        .map(|line| {
            let row: CsvRow = header
                .iter()
                .cloned()
                .zip(line.split(',').map(str::to_owned))
                .collect();
            require(
                row.len() == header.len() && line.split(',').count() == header.len(),
                format!("invalid baseline CSV row in {}", path.display()),
            )?;
            Ok(row)
        })
        .collect::<Result<_>>()?;
    Ok((header, rows))
}

pub fn col<'a>(row: &'a CsvRow, key: &str) -> Result<&'a str> {
    row.get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("missing baseline CSV column {key}").into())
}

pub fn unsigned(row: &CsvRow, key: &str) -> Result<usize> {
    Ok(col(row, key)?.parse()?)
}

pub fn float(row: &CsvRow, key: &str) -> Result<f64> {
    let value: f64 = col(row, key)?.parse()?;
    require(
        value.is_finite() && value > 0.0,
        format!("invalid baseline CSV metric {key}"),
    )?;
    Ok(value)
}

pub fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub fn integer(value: &Value, key: &str) -> Result<u64> {
    value[key]
        .as_u64()
        .ok_or_else(|| format!("missing or invalid integer {key}").into())
}

pub fn capture(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program).args(args).output()?;
    require(
        output.status.success(),
        format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

pub fn table(out: &Path, filename: &str, text: &str) -> Result<()> {
    bench::write(&out.join(filename), text)?;
    print!("{text}");
    println!("Artifacts in {}", out.display());
    Ok(())
}
