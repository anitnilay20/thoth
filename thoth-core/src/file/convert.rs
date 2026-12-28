//! Format conversion and batch export over DuckDB (#10).
//!
//! Converts any format readable by [`DuckdbConnection`] (JSON, NDJSON, CSV,
//! Parquet, Excel, Arrow, Avro, SQLite) into `json`, `ndjson`, `csv`, or
//! `parquet` — optionally filtered/shaped by a SQL `SELECT` query.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::{Result, ThothError};
use crate::file::loaders::FileLoader;
use crate::file::loaders::duck_db::DuckdbConnection;

/// Supported output formats for [`convert_file`] and [`convert_batch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Ndjson,
    Csv,
    Parquet,
}

impl ExportFormat {
    pub fn from_name(name: &str) -> Result<Self> {
        match name
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "json" => Ok(Self::Json),
            "ndjson" | "jsonl" => Ok(Self::Ndjson),
            "csv" => Ok(Self::Csv),
            "parquet" | "pq" => Ok(Self::Parquet),
            other => Err(ThothError::Unknown {
                message: format!(
                    "unsupported export format '{other}'; expected json, ndjson, csv, or parquet"
                ),
            }),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Csv => "csv",
            Self::Parquet => "parquet",
        }
    }
}

fn quote_sql_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "''"))
}

fn duplicate_output(path: &Path) -> ThothError {
    ThothError::FileWriteError {
        path: path.to_owned(),
        reason: "multiple inputs would write the same output. Rename one or convert separately"
            .into(),
    }
}

// On Unix, metadata follows symlinks and identifies hard links without keeping
// a descriptor open for every existing output in a large batch.
#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

// Windows file indices are only guaranteed to be stable while the files are open.
#[cfg(not(unix))]
fn file_identity(path: &Path) -> std::io::Result<same_file::Handle> {
    same_file::Handle::from_path(path)
}

fn check_existing<'a>(
    inputs: impl IntoIterator<Item = &'a Path>,
    outputs: impl IntoIterator<Item = &'a Path>,
) -> Result<()> {
    let mut existing = HashMap::new();
    for output in outputs {
        match output.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(ThothError::FileWriteError {
                    path: output.to_owned(),
                    reason: e.to_string(),
                });
            }
            Ok(_) => {}
        }
        if !output.is_file() {
            return Err(ThothError::FileWriteError {
                path: output.to_owned(),
                reason: "the destination is not a regular file".into(),
            });
        }
        let identity = file_identity(output).map_err(|e| ThothError::FileWriteError {
            path: output.to_owned(),
            reason: e.to_string(),
        })?;
        if existing.insert(identity, output).is_some() {
            return Err(duplicate_output(output));
        }
    }
    if !existing.is_empty() {
        for input in inputs {
            let identity = file_identity(input).map_err(|e| ThothError::FileReadError {
                path: input.to_owned(),
                reason: e.to_string(),
            })?;
            if let Some(&output) = existing.get(&identity) {
                return Err(ThothError::FileWriteError {
                    path: output.to_owned(),
                    reason: format!(
                        "would overwrite input '{}'. Choose a different output directory",
                        input.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Convert `input` to `output` in `format`, optionally running `sql` (which
/// can reference the primary table alias `data`) instead of `SELECT * FROM data`.
pub fn convert_file(
    input: &Path,
    output: &Path,
    format: ExportFormat,
    sql: Option<&str>,
) -> Result<()> {
    check_existing([input], [output])?;
    write_export(input, output, format, sql)
}

fn write_export(
    input: &Path,
    output: &Path,
    format: ExportFormat,
    sql: Option<&str>,
) -> Result<()> {
    let db = DuckdbConnection::new()?;
    db.open(&input.to_string_lossy(), "data")?;

    let select_sql = sql
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SELECT * FROM data");
    let out_lit = quote_sql_path(output);

    let copy_stmt = match format {
        ExportFormat::Json => format!("COPY ({select_sql}) TO {out_lit} (FORMAT JSON, ARRAY TRUE)"),
        ExportFormat::Ndjson => format!("COPY ({select_sql}) TO {out_lit} (FORMAT JSON)"),
        ExportFormat::Csv => format!("COPY ({select_sql}) TO {out_lit} (FORMAT CSV, HEADER TRUE)"),
        ExportFormat::Parquet => format!("COPY ({select_sql}) TO {out_lit} (FORMAT PARQUET)"),
    };

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    db.query(&copy_stmt)?;
    Ok(())
}

/// Batch-convert multiple `inputs` into `out_dir` using `format`, returning
/// the list of written output paths. Reject input and output collisions
/// before writing the first export.
pub fn convert_batch(
    inputs: &[PathBuf],
    out_dir: &Path,
    format: ExportFormat,
    sql: Option<&str>,
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(out_dir)?;
    let mut outputs = Vec::with_capacity(inputs.len());
    // Let the destination filesystem decide whether names like A.json and
    // a.json collide, even when neither file exists yet.
    let names = (inputs.len() > 1)
        .then(|| tempfile::tempdir_in(out_dir))
        .transpose()?;
    for input in inputs {
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let name = format!("{stem}.{}", format.extension());
        let output = out_dir.join(&name);
        if let Some(names) = &names {
            fs::File::create_new(names.path().join(&name)).map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    duplicate_output(&output)
                } else {
                    e.into()
                }
            })?;
        }
        outputs.push(output);
    }
    drop(names);
    check_existing(
        inputs.iter().map(PathBuf::as_path),
        outputs.iter().map(PathBuf::as_path),
    )?;
    for (input, output) in inputs.iter().zip(&outputs) {
        write_export(input, output, format, sql)?;
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::Builder;

    #[test]
    fn converts_csv_to_json_ndjson_and_parquet() {
        let mut src = Builder::new().suffix(".csv").tempfile().unwrap();
        writeln!(src, "name,age\nada,36\nlinus,54").unwrap();
        src.flush().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let json_out = dir.path().join("out.json");
        convert_file(src.path(), &json_out, ExportFormat::Json, None).unwrap();
        let json_text = std::fs::read_to_string(&json_out).unwrap();
        assert!(json_text.contains("ada") && json_text.contains("linus"));

        let ndjson_out = dir.path().join("out.ndjson");
        convert_file(
            src.path(),
            &ndjson_out,
            ExportFormat::Ndjson,
            Some("SELECT name FROM data WHERE age > 40"),
        )
        .unwrap();
        let ndjson_text = std::fs::read_to_string(&ndjson_out).unwrap();
        assert!(ndjson_text.contains("linus") && !ndjson_text.contains("ada"));

        let pq_out = dir.path().join("out.parquet");
        convert_file(src.path(), &pq_out, ExportFormat::Parquet, None).unwrap();
        assert!(std::fs::metadata(&pq_out).unwrap().len() > 0);
    }

    #[test]
    fn batch_rejects_duplicate_destinations_before_writing_any_output() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.csv");
        let left = dir.path().join("left/report.csv");
        let right = dir.path().join("right/report.csv");
        let out = dir.path().join("out");
        for (path, id) in [(&first, 1), (&left, 2), (&right, 3)] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("id,name\n{id},example\n")).unwrap();
        }
        let result = convert_batch(&[first, left, right], &out, ExportFormat::Json, None);
        assert!(!out.join("first.json").exists(), "{result:?}");
        assert!(!out.join("report.json").exists());
        let error = result.unwrap_err().to_string();
        assert!(error.contains("report.json"), "{error}");
    }

    #[test]
    fn batch_follows_the_destination_filesystems_case_rules() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("A.csv");
        let lower = dir.path().join("a.ndjson");
        fs::write(&upper, "id,name\n1,ada\n").unwrap();
        fs::write(&lower, "{\"id\":2,\"name\":\"linus\"}\n").unwrap();
        let case_sensitive = !dir.path().join("a.csv").exists();
        let result = convert_batch(&[upper, lower], dir.path(), ExportFormat::Json, None);
        if case_sensitive {
            let outputs = result.unwrap();
            assert!(fs::read_to_string(&outputs[0]).unwrap().contains("ada"));
            assert!(fs::read_to_string(&outputs[1]).unwrap().contains("linus"));
        } else {
            assert!(result.unwrap_err().to_string().contains("a.json"));
            assert!(!dir.path().join("A.json").exists());
        }
    }

    #[test]
    fn conversion_never_replaces_its_input() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("report.csv");
        let original = "id,name\n1,ada\n2,linus\n";
        std::fs::write(&input, original).unwrap();
        let sql = Some("SELECT name FROM data");
        let result = convert_file(
            &input,
            &dir.path().join("./report.csv"),
            ExportFormat::Csv,
            sql,
        );
        assert_eq!(std::fs::read_to_string(&input).unwrap(), original);
        assert!(result.unwrap_err().to_string().contains("report.csv"));
    }

    #[test]
    fn batch_rejects_an_output_linked_to_another_input() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.csv");
        let second = dir.path().join("second.csv");
        std::fs::write(&first, "id,name\n1,ada\n").unwrap();
        let original = "id,name\n2,linus\n";
        std::fs::write(&second, original).unwrap();
        std::fs::hard_link(&second, dir.path().join("first.json")).unwrap();

        let result = convert_batch(
            &[first, second.clone()],
            dir.path(),
            ExportFormat::Json,
            None,
        );
        assert_eq!(std::fs::read_to_string(second).unwrap(), original);
        assert!(result.unwrap_err().to_string().contains("first.json"));
        assert!(!dir.path().join("second.json").exists());
    }

    #[test]
    fn large_refresh_checks_every_destination_for_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.csv");
        fs::write(&input, "id\n1\n").unwrap();
        let mut outputs: Vec<_> = (0..128)
            .map(|i| dir.path().join(format!("report-{i}.json")))
            .collect();
        for path in &outputs {
            fs::write(path, "[]").unwrap();
        }
        let check = |outputs: &[PathBuf]| {
            check_existing([input.as_path()], outputs.iter().map(PathBuf::as_path))
        };
        check(&outputs).unwrap();

        let alias = dir.path().join("alias.json");
        fs::hard_link(&outputs[0], &alias).unwrap();
        outputs.push(alias);
        let error = check(&outputs).unwrap_err().to_string();
        assert!(error.contains("alias.json"), "{error}");
    }

    #[test]
    fn distinct_output_can_still_be_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("report.csv");
        let output = dir.path().join("report.json");
        fs::write(&input, "id,name\n1,ada\n").unwrap();
        fs::write(&output, "old contents").unwrap();
        let paths = convert_batch(&[input], dir.path(), ExportFormat::Json, None).unwrap();
        assert_eq!(paths, std::slice::from_ref(&output));
        assert!(fs::read_to_string(output).unwrap().contains("ada"));
    }

    #[test]
    fn batch_converts_multiple_files() {
        let mut f1 = Builder::new().suffix(".csv").tempfile().unwrap();
        writeln!(f1, "a\n1").unwrap();
        let mut f2 = Builder::new().suffix(".csv").tempfile().unwrap();
        writeln!(f2, "b\n2").unwrap();

        let out_dir = tempfile::tempdir().unwrap();
        let outputs = convert_batch(
            &[f1.path().to_path_buf(), f2.path().to_path_buf()],
            out_dir.path(),
            ExportFormat::Json,
            None,
        )
        .unwrap();
        assert_eq!(outputs.len(), 2);
        assert!(outputs.iter().all(|p| p.exists()));
    }
}
