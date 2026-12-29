use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::time::SystemTime;

use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use super::absolute_clean;
use crate::contracts::{JarScanEntry, JarScanResult};
use crate::error::{AppError, AppResult, IpcErrorCode};

pub const JAR_SCAN_MAX_RESULTS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanJarsOptions {
    pub max_results: usize,
}

impl Default for ScanJarsOptions {
    fn default() -> Self {
        Self {
            max_results: JAR_SCAN_MAX_RESULTS,
        }
    }
}

pub fn normalize_jar_path(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    absolute_clean(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase()
}

pub fn managed_jar_set<I, P>(jar_paths: I) -> HashSet<String>
where
    I: IntoIterator<Item = P>,
    P: AsRef<str>,
{
    jar_paths
        .into_iter()
        .map(|path| normalize_jar_path(path.as_ref()))
        .collect()
}

pub async fn scan_jars(
    root_dir: impl AsRef<Path>,
    managed: &HashSet<String>,
    options: ScanJarsOptions,
) -> AppResult<JarScanResult> {
    let root_dir = root_dir.as_ref();
    let metadata = tokio::fs::metadata(root_dir)
        .await
        .map_err(|error| AppError {
            code: IpcErrorCode::Internal,
            message: format!(
                "failed to inspect scan root {}: {error}",
                root_dir.display()
            ),
            details: None,
        })?;
    if !metadata.is_dir() {
        return Err(AppError {
            code: IpcErrorCode::ValidationError,
            message: format!("扫描路径不是目录：{}", root_dir.display()),
            details: None,
        });
    }
    let resolved_root = absolute_clean(root_dir).map_err(|error| AppError {
        code: IpcErrorCode::Internal,
        message: format!(
            "failed to resolve scan root {}: {error}",
            root_dir.display()
        ),
        details: None,
    })?;

    let mut jars = Vec::new();
    let mut skipped_dirs = Vec::new();
    let mut truncated = false;
    let mut queue = VecDeque::from([resolved_root]);

    while let Some(dir) = queue.pop_front() {
        if jars.len() >= options.max_results {
            truncated = true;
            break;
        }
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(_) => {
                skipped_dirs.push(dir.to_string_lossy().into_owned());
                continue;
            }
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => {
                    skipped_dirs.push(dir.to_string_lossy().into_owned());
                    break;
                }
            };
            let full = entry.path();
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                queue.push_back(full);
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if !file_type.is_file() || !is_jar_name(&file_name) {
                continue;
            }
            if jars.len() >= options.max_results {
                truncated = true;
                break;
            }
            let mut size_bytes = 0;
            let mut mtime = SystemTime::now();
            if let Ok(metadata) = tokio::fs::metadata(&full).await {
                size_bytes = metadata.len();
                mtime = metadata.modified().unwrap_or(mtime);
            }
            let full_string = full.to_string_lossy().into_owned();
            jars.push(JarScanEntry {
                already_managed: managed.contains(&normalize_jar_path(&full)),
                suggested_name: suggest_project_name(&file_name),
                path: full_string,
                size_bytes,
                mtime_iso: OffsetDateTime::from(mtime)
                    .format(&Rfc3339)
                    .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned()),
            });
        }
        if truncated {
            break;
        }
    }

    jars.sort_by(|left, right| {
        left.path
            .to_lowercase()
            .cmp(&right.path.to_lowercase())
            .then_with(|| left.path.cmp(&right.path))
    });
    skipped_dirs.sort();
    skipped_dirs.dedup();
    Ok(JarScanResult {
        jars,
        truncated,
        skipped_dirs,
    })
}

fn is_jar_name(file_name: &str) -> bool {
    file_name
        .as_bytes()
        .get(file_name.len().saturating_sub(4)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".jar"))
}

pub fn suggest_project_name(file_name: &str) -> String {
    let trimmed = file_name.trim();
    let stem = if is_jar_name(trimmed) {
        trimmed[..trimmed.len() - 4].trim()
    } else {
        trimmed
    };
    if stem.is_empty() {
        "imported-project".to_owned()
    } else {
        stem.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jar_extension_check_is_case_insensitive_and_exact() {
        assert!(is_jar_name("demo.jar"));
        assert!(is_jar_name("demo.JAR"));
        assert!(is_jar_name(".jar"));
        assert!(!is_jar_name("demo.jar.bak"));
        assert!(!is_jar_name("jar"));
    }
}
