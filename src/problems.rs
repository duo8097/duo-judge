use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct TestCase {
    pub index: u32,
    pub input: PathBuf,
    pub expected: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Problem {
    pub id: String,
    pub title: String,
    pub time_limit_ms: u64,
    pub memory_limit_mb: u64,
    pub stop_on_first_failure: bool,
    pub statement: String,
    pub tests: Vec<TestCase>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProblemSummary {
    pub id: String,
    pub title: String,
    pub time_limit_ms: u64,
    pub memory_limit_mb: u64,
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub problems: BTreeMap<String, Problem>,
    pub errors: Vec<String>,
}

impl Catalog {
    pub fn summaries(&self) -> Vec<ProblemSummary> {
        self.problems
            .values()
            .map(|p| ProblemSummary {
                id: p.id.clone(),
                title: p.title.clone(),
                time_limit_ms: p.time_limit_ms,
                memory_limit_mb: p.memory_limit_mb,
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct ProblemConfig {
    title: String,
    time_limit_ms: u64,
    memory_limit_mb: u64,
    #[serde(default = "default_stop_on_first_failure")]
    stop_on_first_failure: bool,
}

fn default_stop_on_first_failure() -> bool {
    true
}

impl ProblemConfig {
    fn parse(raw: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(raw).context("problem.json không hợp lệ")?;
        if config.title.trim().is_empty() {
            bail!("title không được để trống");
        }
        if config.time_limit_ms == 0 {
            bail!("time_limit_ms phải lớn hơn 0");
        }
        if config.memory_limit_mb == 0 {
            bail!("memory_limit_mb phải lớn hơn 0");
        }
        Ok(config)
    }
}

/// Scan `problems/` and load every valid problem. A broken problem is reported
/// in `errors` instead of taking the whole server down.
pub fn scan(root: &Path) -> Catalog {
    let mut catalog = Catalog::default();

    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) => {
            catalog
                .errors
                .push(format!("Không đọc được {}: {err}", root.display()));
            return catalog;
        }
    };

    let mut dirs = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(entry.path());
                }
            }
            Err(err) => catalog.errors.push(format!(
                "Không đọc được mục trong {}: {err}",
                root.display()
            )),
        }
    }
    dirs.sort();

    for dir in dirs {
        match load_problem(&dir) {
            Ok(problem) => {
                catalog.problems.insert(problem.id.clone(), problem);
            }
            Err(err) => catalog
                .errors
                .push(format!("Bỏ qua bài {}: {err:#}", dir.display())),
        }
    }

    catalog
}

pub fn load_problem(dir: &Path) -> Result<Problem> {
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .with_context(|| format!("Tên thư mục bài không hợp lệ: {}", dir.display()))?
        .to_owned();

    let config_path = dir.join("problem.json");
    let raw = fs::read_to_string(&config_path)
        .with_context(|| format!("Không đọc được {}", config_path.display()))?;
    let config = ProblemConfig::parse(&raw)
        .with_context(|| format!("Lỗi cấu hình bài trong {}", config_path.display()))?;

    let statement_path = dir.join("statement.md");
    let statement = match fs::read_to_string(&statement_path) {
        Ok(statement) => statement,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| format!("Không đọc được {}", statement_path.display()))
        }
    };

    let tests = load_tests(&dir.join("tests"))?;

    Ok(Problem {
        id,
        title: config.title,
        time_limit_ms: config.time_limit_ms,
        memory_limit_mb: config.memory_limit_mb,
        stop_on_first_failure: config.stop_on_first_failure,
        statement,
        tests,
    })
}

fn load_tests(tests_dir: &Path) -> Result<Vec<TestCase>> {
    if !tests_dir.is_dir() {
        bail!("Thiếu thư mục tests tại {}", tests_dir.display());
    }

    let mut tests = Vec::new();
    let entries = fs::read_dir(tests_dir)
        .with_context(|| format!("Không đọc được {}", tests_dir.display()))?;

    for entry in entries {
        let path = entry
            .with_context(|| format!("Không đọc được mục trong {}", tests_dir.display()))?
            .path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("in") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .with_context(|| format!("Tên test không hợp lệ: {}", path.display()))?;
        let index: u32 = stem
            .parse()
            .with_context(|| format!("Tên test phải là số: {}", path.display()))?;
        let expected = tests_dir.join(format!("{stem}.out"));
        if !expected.is_file() {
            bail!("Test {stem}.in thiếu file đáp án {stem}.out");
        }
        tests.push(TestCase {
            index,
            input: path,
            expected,
        });
    }

    tests.sort_by_key(|test| test.index);
    for pair in tests.windows(2) {
        if pair[0].index == pair[1].index {
            bail!(
                "Trùng số hiệu test {} trong {}",
                pair[0].index,
                tests_dir.display()
            );
        }
    }
    if tests.is_empty() {
        bail!("Không có test .in/.out nào trong {}", tests_dir.display());
    }
    Ok(tests)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_problem_json_with_defaults() {
        let config =
            ProblemConfig::parse(r#"{"title":"A + B","time_limit_ms":1000,"memory_limit_mb":256}"#)
                .expect("valid config");
        assert_eq!(config.title, "A + B");
        assert_eq!(config.time_limit_ms, 1000);
        assert_eq!(config.memory_limit_mb, 256);
        assert!(config.stop_on_first_failure);
    }

    #[test]
    fn parses_explicit_stop_setting() {
        let config = ProblemConfig::parse(
            r#"{"title":"Sort","time_limit_ms":1500,"memory_limit_mb":128,"stop_on_first_failure":false}"#,
        )
        .expect("valid config");
        assert!(!config.stop_on_first_failure);
    }

    #[test]
    fn rejects_invalid_limits() {
        let err =
            ProblemConfig::parse(r#"{"title":"Broken","time_limit_ms":0,"memory_limit_mb":256}"#)
                .unwrap_err();
        assert!(err.to_string().contains("time_limit_ms"));

        let err =
            ProblemConfig::parse(r#"{"title":"Broken","time_limit_ms":1000,"memory_limit_mb":0}"#)
                .unwrap_err();
        assert!(err.to_string().contains("memory_limit_mb"));
    }
}
