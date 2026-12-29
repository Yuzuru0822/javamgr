use std::collections::HashMap;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::{absolute_clean, normalize_home_path};
use crate::contracts::{DiscoverySource, Maven, MavenValidation};

#[derive(Debug, Clone)]
pub struct MavenScanOptions {
    pub m2_home: Option<PathBuf>,
    pub maven_home: Option<PathBuf>,
    pub path_env: Option<String>,
    /// Set false in hermetic callers/tests to ignore every process environment source.
    pub use_environment: bool,
}

impl Default for MavenScanOptions {
    fn default() -> Self {
        Self {
            m2_home: None,
            maven_home: None,
            path_env: None,
            use_environment: true,
        }
    }
}

async fn find_mvn_script(home: &Path) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(home.join("bin")).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        if !entry.file_type().await.ok()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if matches!(name.as_str(), "mvn.cmd" | "mvn.bat" | "mvn") {
            return Some(entry.path());
        }
    }
    None
}

async fn parse_version_from_lib(home: &Path) -> Option<String> {
    let mut entries = tokio::fs::read_dir(home.join("lib")).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        if !entry.file_type().await.ok()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let lower = name.to_lowercase();
        if lower.starts_with("maven-core-") && lower.ends_with(".jar") {
            let version = &name["maven-core-".len()..name.len() - ".jar".len()];
            if !version.is_empty() {
                return Some(version.to_owned());
            }
        }
    }
    None
}

pub async fn parse_local_repo_from_settings(settings_xml_path: impl AsRef<Path>) -> Option<String> {
    let settings_xml_path = settings_xml_path.as_ref();
    let bytes = tokio::fs::read(settings_xml_path).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let start = text.find("<localRepository")?;
    let after_tag_name = &text[start + "<localRepository".len()..];
    let first = after_tag_name.chars().next()?;
    if first != '>' && !first.is_whitespace() {
        return None;
    }
    let open_end = after_tag_name.find('>')?;
    let value_start = start + "<localRepository".len() + open_end + 1;
    let remainder = &text[value_start..];
    let value_end = remainder.find("</localRepository>")?;
    let value = remainder[..value_end].trim();
    if value.is_empty() || value.contains('<') {
        return None;
    }
    let value = PathBuf::from(value);
    let resolved = if value.is_absolute() {
        absolute_clean(&value).ok()?
    } else {
        let parent = settings_xml_path.parent()?;
        absolute_clean(&parent.join(value)).ok()?
    };
    Some(resolved.to_string_lossy().into_owned())
}

fn build_name(version: &str) -> String {
    if version == "unknown" {
        "Maven unknown".to_owned()
    } else {
        format!("Apache Maven {version}")
    }
}

async fn inspect_home(home: &Path) -> Option<(String, String)> {
    find_mvn_script(home).await?;
    let version = parse_version_from_lib(home)
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    let name = build_name(&version);
    Some((name, version))
}

#[derive(Default)]
struct Collector {
    values: Vec<Maven>,
    indices: HashMap<String, usize>,
}

impl Collector {
    async fn consider(&mut self, home: &Path) {
        let Some((name, version)) = inspect_home(home).await else {
            return;
        };
        let maven = Maven {
            id: Uuid::new_v4().to_string(),
            name,
            home_path: home.to_string_lossy().into_owned(),
            version,
            settings_path: None,
            local_repo_path: None,
            source: DiscoverySource::Scan,
        };
        let key = normalize_home_path(&maven.home_path);
        if let Some(index) = self.indices.get(&key).copied() {
            self.values[index] = maven;
        } else {
            self.indices.insert(key, self.values.len());
            self.values.push(maven);
        }
    }
}

pub async fn scan_mavens(options: MavenScanOptions) -> Vec<Maven> {
    let m2_home = options.m2_home.clone().or_else(|| {
        options
            .use_environment
            .then(|| std::env::var_os("M2_HOME").map(PathBuf::from))
            .flatten()
    });
    let maven_home = options.maven_home.clone().or_else(|| {
        options
            .use_environment
            .then(|| std::env::var_os("MAVEN_HOME").map(PathBuf::from))
            .flatten()
    });
    let path_env = options.path_env.clone().or_else(|| {
        if options.use_environment {
            std::env::var("PATH").ok()
        } else {
            None
        }
    });
    let mut collector = Collector::default();

    if let Some(home) = m2_home.filter(|path| !path.as_os_str().is_empty()) {
        collector.consider(&home).await;
    }
    if let Some(home) = maven_home.filter(|path| !path.as_os_str().is_empty()) {
        collector.consider(&home).await;
    }
    if let Some(path_env) = path_env {
        for bin in std::env::split_paths(&path_env) {
            if bin.as_os_str().is_empty() {
                continue;
            }
            let Some(home) = bin.parent() else {
                continue;
            };
            if find_mvn_script(home).await.is_some() {
                collector.consider(home).await;
            }
        }
    }
    collector.values
}

pub async fn validate_maven_path(home_path: impl AsRef<str>) -> MavenValidation {
    let trimmed = home_path.as_ref().trim();
    if trimmed.is_empty() {
        return MavenValidation {
            ok: false,
            maven: None,
            error: Some("Maven 路径不能为空".to_owned()),
            settings_local_repo: None,
            default_settings_path: None,
        };
    }
    let resolved = absolute_clean(Path::new(trimmed)).unwrap_or_else(|_| PathBuf::from(trimmed));
    if find_mvn_script(&resolved).await.is_none() {
        return MavenValidation {
            ok: false,
            maven: None,
            error: Some(format!(
                "未找到 {}\\mvn.cmd，请确认这是 Maven 安装主目录（解压后的根目录，非 bin 目录）",
                resolved.join("bin").display()
            )),
            settings_local_repo: None,
            default_settings_path: None,
        };
    }
    let version = parse_version_from_lib(&resolved)
        .await
        .unwrap_or_else(|| "unknown".to_owned());
    let default_settings = resolved.join("conf").join("settings.xml");
    let settings_local_repo = parse_local_repo_from_settings(&default_settings).await;
    let default_settings_path =
        if settings_local_repo.is_some() || tokio::fs::read(&default_settings).await.is_ok() {
            Some(default_settings.to_string_lossy().into_owned())
        } else {
            None
        };
    MavenValidation {
        ok: true,
        maven: Some(Maven {
            id: Uuid::new_v4().to_string(),
            name: build_name(&version),
            home_path: resolved.to_string_lossy().into_owned(),
            version,
            settings_path: None,
            local_repo_path: None,
            source: DiscoverySource::Manual,
        }),
        error: None,
        settings_local_repo,
        default_settings_path,
    }
}

pub fn merge_mavens(existing: Vec<Maven>, scanned: Vec<Maven>) -> Vec<Maven> {
    let mut merged = existing;
    for fresh in scanned {
        let key = normalize_home_path(&fresh.home_path);
        let current = merged
            .iter()
            .position(|maven| normalize_home_path(&maven.home_path) == key);
        match current {
            None => merged.push(fresh),
            Some(index) if merged[index].source == DiscoverySource::Scan => {
                let id = merged[index].id.clone();
                let settings_path = merged[index].settings_path.clone();
                let local_repo_path = merged[index].local_repo_path.clone();
                merged[index] = Maven {
                    id,
                    settings_path,
                    local_repo_path,
                    ..fresh
                };
            }
            Some(_) => {}
        }
    }
    merged
}

pub async fn resolve_local_repo(maven: &Maven) -> Option<String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    resolve_local_repo_with_home(maven, home.as_deref()).await
}

pub async fn resolve_local_repo_with_home(
    maven: &Maven,
    home_dir: Option<&Path>,
) -> Option<String> {
    if let Some(explicit) = maven
        .local_repo_path
        .as_ref()
        .filter(|path| !path.is_empty())
    {
        return Some(explicit.clone());
    }
    if let Some(settings) = &maven.settings_path {
        if let Some(from_settings) = parse_local_repo_from_settings(settings).await {
            return Some(from_settings);
        }
    }
    let default_repo = home_dir?.join(".m2").join("repository");
    if tokio::fs::read_dir(&default_repo).await.is_ok() {
        Some(default_repo.to_string_lossy().into_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_names_match_unknown_and_known_versions() {
        assert_eq!(build_name("3.9.9"), "Apache Maven 3.9.9");
        assert_eq!(build_name("unknown"), "Maven unknown");
    }
}
