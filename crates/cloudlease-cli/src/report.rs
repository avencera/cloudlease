//! Typed command output: one value printed as JSON with `--json`, or as text otherwise

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Serialize, Serializer, ser::SerializeSeq as _};
use serde_json::Value;

/// Serializes a path as text, with any bytes that are not UTF-8 replaced, since JSON cannot
/// carry them and a report must still print
pub(crate) fn lossy_path<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

/// [`lossy_path`] for an optional path
pub(crate) fn lossy_optional_path<S: Serializer>(
    path: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match path {
        Some(path) => lossy_path(path, serializer),
        None => serializer.serialize_none(),
    }
}

/// [`lossy_path`] for a list of paths
pub(crate) fn lossy_paths<S: Serializer>(
    paths: &[PathBuf],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut seq = serializer.serialize_seq(Some(paths.len()))?;
    for path in paths {
        seq.serialize_element(&path.to_string_lossy())?;
    }
    seq.end()
}

/// A command result with a text form for people and a JSON form for programs
pub(crate) trait Report: Serialize {
    /// Writes the text form
    fn write_text(&self, out: &mut String);
}

/// Writes `report` as pretty JSON or text, with every `secrets` value replaced
pub(crate) fn write_report<R: Report>(
    stdout: &mut dyn Write,
    json_output: bool,
    report: &R,
    secrets: &[&str],
) -> io::Result<()> {
    if json_output {
        let mut value = serde_json::to_value(report).map_err(io::Error::other)?;
        redact(&mut value, secrets);
        serde_json::to_writer_pretty(&mut *stdout, &value)?;
        writeln!(stdout)
    } else {
        let mut text = String::new();
        report.write_text(&mut text);
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            text = text.replace(secret, "<redacted>");
        }
        stdout.write_all(text.as_bytes())
    }
}

fn redact(value: &mut Value, secrets: &[&str]) {
    match value {
        Value::String(text) => {
            for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                if text.contains(secret) {
                    *text = text.replace(secret, "<redacted>");
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, secrets)),
        Value::Object(map) => map.values_mut().for_each(|item| redact(item, secrets)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Lays `rows` out as left-aligned columns two spaces apart, the first row a header
pub(crate) fn table(out: &mut String, rows: &[Vec<String>]) {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in rows {
        let mut line = String::new();
        for (column, cell) in row.iter().enumerate() {
            if column + 1 == row.len() {
                line.push_str(cell);
            } else {
                let pad = widths[column] - cell.chars().count();
                line.push_str(cell);
                line.extend(std::iter::repeat_n(' ', pad + 2));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use super::{Report, table, write_report};

    #[derive(Serialize)]
    struct Echo {
        note: String,
    }

    impl Report for Echo {
        fn write_text(&self, out: &mut String) {
            out.push_str(&self.note);
            out.push('\n');
        }
    }

    #[test]
    fn secrets_are_redacted_in_both_forms() {
        let report = Echo {
            note: "token s3cr3t-s3cr3t leaked".to_owned(),
        };
        for json in [true, false] {
            let mut out = Vec::new();
            write_report(&mut out, json, &report, &["s3cr3t-s3cr3t"]).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(!out.contains("s3cr3t-s3cr3t"), "{out}");
            assert!(out.contains("<redacted>"), "{out}");
        }
    }

    #[test]
    fn tables_align_columns() {
        let mut out = String::new();
        table(
            &mut out,
            &[
                vec!["A".to_owned(), "BB".to_owned(), "C".to_owned()],
                vec!["long".to_owned(), "x".to_owned(), "y".to_owned()],
            ],
        );
        assert_eq!(out, "A     BB  C\nlong  x   y\n");
    }
}
