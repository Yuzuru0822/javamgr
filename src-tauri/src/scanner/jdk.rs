use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

use super::absolute_clean;
use crate::contracts::{DiscoverySource, Jdk, JdkValidation, ScanProgressEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRootSpec {
    pub dir: PathBuf,
    pub jdk_prefix_only: bool,
}

impl ScanRootSpec {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            jdk_prefix_only: false,
        }
    }
}

pub type ScanProgressCallback = Arc<dyn Fn(ScanProgressEvent) + Send + Sync + 'static>;

#[derive(Clone)]
pub struct JdkScanOptions {
    /// None uses the standard vendor roots; Some(vec![]) deliberately scans none.
    pub roots: Option<Vec<ScanRootSpec>>,
    pub java_home: Option<PathBuf>,
    pub read_java_home_env: bool,
    pub skip_version_probe: bool,
    pub probe_timeout: Duration,
    pub on_progress: Option<ScanProgressCallback>,
}

impl Default for JdkScanOptions {
    fn default() -> Self {
        Self {
            roots: None,
            java_home: None,
            read_java_home_env: true,
            skip_version_probe: false,
            probe_timeout: Duration::from_secs(5),
            on_progress: None,
        }
    }
}

pub fn default_scan_roots() -> Vec<ScanRootSpec> {
    vec![
        ScanRootSpec::new(r"C:\Program Files\Java"),
        ScanRootSpec::new(r"C:\Program Files\Eclipse Adoptium"),
        ScanRootSpec::new(r"C:\Program Files\Zulu"),
        ScanRootSpec {
            dir: PathBuf::from(r"C:\Program Files\Microsoft"),
            jdk_prefix_only: true,
        },
        ScanRootSpec::new(r"C:\Program Files\Amazon Corretto"),
        ScanRootSpec::new(r"C:\Program Files (x86)\Java"),
    ]
}

pub fn normalize_home_path(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .replace('\\', "/")
        .to_lowercase()
}

#[derive(Debug)]
struct JdkMeta {
    name: String,
    version: String,
    vendor: String,
}

async fn find_java_exe(home: &Path) -> Option<PathBuf> {
    let bin = home.join("bin");
    let mut entries = tokio::fs::read_dir(&bin).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        let is_file = entry.file_type().await.ok()?.is_file();
        if is_file
            && entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case("java.exe")
        {
            return Some(entry.path());
        }
    }
    None
}

async fn parse_release_file(home: &Path) -> Option<(String, Option<String>)> {
    let bytes = tokio::fs::read(home.join("release")).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut fields = HashMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.is_empty()
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            fields.insert(key.to_owned(), value[1..value.len() - 1].to_owned());
        }
    }
    let version = fields
        .get("JAVA_VERSION")
        .filter(|value| !value.is_empty())?
        .clone();
    let implementor = fields.get("IMPLEMENTOR").cloned();
    Some((version, implementor))
}

fn detect_vendor(text: &str) -> String {
    let lower = text.to_lowercase();
    let patterns: &[(&[&str], &str)] = &[
        (
            &["temurin", "eclipse adoptium", "adoptium"],
            "Eclipse Adoptium",
        ),
        (&["zulu", "azul"], "Azul Zulu"),
        (&["corretto", "amazon"], "Amazon Corretto"),
        (&["liberica", "bellsoft"], "Bellsoft Liberica"),
        (&["graalvm", "graal"], "GraalVM"),
        (&["microsoft"], "Microsoft"),
        (&["oracle"], "Oracle"),
        (&["openjdk"], "OpenJDK"),
    ];
    patterns
        .iter()
        .find(|(needles, _)| needles.iter().any(|needle| lower.contains(needle)))
        .map(|(_, vendor)| (*vendor).to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn parse_java_version_output(stdout: &[u8], stderr: &[u8]) -> Option<(String, String)> {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    for (index, _) in text.match_indices("version") {
        let mut rest = text[index + "version".len()..].trim_start();
        if !rest.starts_with('"') {
            continue;
        }
        rest = &rest[1..];
        let end = rest.find('"')?;
        let version = rest[..end].to_owned();
        let vendor = detect_vendor(&text);
        return Some((version, vendor));
    }
    None
}

fn version_command(java_exe: &Path) -> Command {
    #[cfg(windows)]
    if java_exe.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    }) {
        let mut command = Command::new("cmd.exe");
        command
            .arg("/d")
            .arg("/s")
            .arg("/c")
            .arg(java_exe)
            .arg("-version");
        return command;
    }

    let mut command = Command::new(java_exe);
    command.arg("-version");
    command
}

const JAVA_VERSION_MAX_OUTPUT_BYTES: usize = 64 * 1024;

async fn probe_java_version(java_exe: &Path, timeout: Duration) -> Option<(String, String)> {
    let mut command = version_command(java_exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let mut stdout_bytes = Vec::with_capacity(4096);
    let mut stderr_bytes = Vec::with_capacity(4096);
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut exited = false;
    let mut stdout_chunk = [0_u8; 8192];
    let mut stderr_chunk = [0_u8; 8192];
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    loop {
        if exited && stdout_done && stderr_done {
            break;
        }
        tokio::select! {
            () = &mut deadline => {
                let _ = child.kill().await;
                return None;
            }
            _ = child.wait(), if !exited => {
                // Exit status is deliberately ignored: older JDKs may return
                // non-zero while still printing a usable -version payload.
                exited = true;
            }
            result = stdout.read(&mut stdout_chunk), if !stdout_done => {
                match result {
                    Ok(0) | Err(_) => stdout_done = true,
                    Ok(read) => {
                        let remaining = JAVA_VERSION_MAX_OUTPUT_BYTES - stdout_bytes.len();
                        stdout_bytes.extend_from_slice(&stdout_chunk[..read.min(remaining)]);
                        if stdout_bytes.len() == JAVA_VERSION_MAX_OUTPUT_BYTES {
                            stdout_done = true;
                        }
                    }
                }
            }
            result = stderr.read(&mut stderr_chunk), if !stderr_done => {
                match result {
                    Ok(0) | Err(_) => stderr_done = true,
                    Ok(read) => {
                        let remaining = JAVA_VERSION_MAX_OUTPUT_BYTES - stderr_bytes.len();
                        stderr_bytes.extend_from_slice(&stderr_chunk[..read.min(remaining)]);
                        if stderr_bytes.len() == JAVA_VERSION_MAX_OUTPUT_BYTES {
                            stderr_done = true;
                        }
                    }
                }
            }
        }
        if (stdout_done && stdout_bytes.len() == JAVA_VERSION_MAX_OUTPUT_BYTES)
            || (stderr_done && stderr_bytes.len() == JAVA_VERSION_MAX_OUTPUT_BYTES)
        {
            // Match execFile maxBuffer semantics: retain the bounded prefix,
            // stop the probe, then parse any version found in that prefix.
            let _ = child.kill().await;
            break;
        }
    }
    parse_java_version_output(&stdout_bytes, &stderr_bytes)
}

fn build_name(version: &str, vendor: &str) -> String {
    if vendor.is_empty() || vendor == "unknown" {
        format!("JDK {version}")
    } else {
        format!("{vendor} {version}")
    }
}

async fn resolve_jdk_meta(home: &Path, java_exe: &Path, options: &JdkScanOptions) -> JdkMeta {
    if let Some((version, implementor)) = parse_release_file(home).await {
        let vendor = implementor.unwrap_or_else(|| "unknown".to_owned());
        return JdkMeta {
            name: build_name(&version, &vendor),
            version,
            vendor,
        };
    }
    if !options.skip_version_probe {
        if let Some((version, vendor)) = probe_java_version(java_exe, options.probe_timeout).await {
            return JdkMeta {
                name: build_name(&version, &vendor),
                version,
                vendor,
            };
        }
    }
    JdkMeta {
        name: "JDK unknown".to_owned(),
        version: "unknown".to_owned(),
        vendor: "unknown".to_owned(),
    }
}

async fn inspect_home(home: &Path, options: &JdkScanOptions) -> Option<(PathBuf, JdkMeta)> {
    let java_exe = find_java_exe(home).await?;
    let meta = resolve_jdk_meta(home, &java_exe, options).await;
    Some((java_exe, meta))
}

#[derive(Default)]
struct Collector {
    values: Vec<Jdk>,
    indices: HashMap<String, usize>,
    scanned: u64,
    found: u64,
}

impl Collector {
    async fn consider(&mut self, home: &Path, options: &JdkScanOptions) {
        self.scanned += 1;
        if let Some((_java_exe, meta)) = inspect_home(home, options).await {
            self.found += 1;
            let jdk = Jdk {
                id: Uuid::new_v4().to_string(),
                name: meta.name,
                home_path: home.to_string_lossy().into_owned(),
                version: meta.version,
                vendor: meta.vendor,
                source: DiscoverySource::Scan,
            };
            let key = normalize_home_path(&jdk.home_path);
            if let Some(index) = self.indices.get(&key).copied() {
                self.values[index] = jdk;
            } else {
                self.indices.insert(key, self.values.len());
                self.values.push(jdk);
            }
        }
        if let Some(callback) = &options.on_progress {
            callback(ScanProgressEvent {
                scanned: self.scanned,
                found: self.found,
            });
        }
    }
}

pub async fn scan_jdks(options: JdkScanOptions) -> Vec<Jdk> {
    let roots = options.roots.clone().unwrap_or_else(default_scan_roots);
    let java_home = options.java_home.clone().or_else(|| {
        if options.read_java_home_env {
            std::env::var("JAVA_HOME")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        } else {
            None
        }
    });
    let mut collector = Collector::default();

    if let Some(home) = java_home {
        collector.consider(&home, &options).await;
    }
    for root in roots {
        collector.consider(&root.dir, &options).await;
        let mut entries = match tokio::fs::read_dir(&root.dir).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => break,
            };
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            // Do not follow child symlinks: scanning must remain bounded and cycle-free.
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            if root.jdk_prefix_only
                && !entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .starts_with("jdk-")
            {
                continue;
            }
            collector.consider(&entry.path(), &options).await;
        }
    }
    collector.values
}

pub async fn validate_jdk_path(
    home_path: impl AsRef<str>,
    options: JdkScanOptions,
) -> JdkValidation {
    let trimmed = home_path.as_ref().trim();
    if trimmed.is_empty() {
        return JdkValidation {
            ok: false,
            jdk: None,
            error: Some("JDK 路径不能为空".to_owned()),
        };
    }
    let resolved = absolute_clean(Path::new(trimmed)).unwrap_or_else(|_| PathBuf::from(trimmed));
    let Some(java_exe) = find_java_exe(&resolved).await else {
        return JdkValidation {
            ok: false,
            jdk: None,
            error: Some(format!(
                "未找到 {}\\java.exe，请确认这是 JDK 安装主目录",
                resolved.join("bin").display()
            )),
        };
    };
    let meta = resolve_jdk_meta(&resolved, &java_exe, &options).await;
    JdkValidation {
        ok: true,
        jdk: Some(Jdk {
            id: Uuid::new_v4().to_string(),
            name: meta.name,
            home_path: resolved.to_string_lossy().into_owned(),
            version: meta.version,
            vendor: meta.vendor,
            source: DiscoverySource::Manual,
        }),
        error: None,
    }
}

pub fn merge_jdks(existing: Vec<Jdk>, scanned: Vec<Jdk>) -> Vec<Jdk> {
    let mut merged = existing;
    for fresh in scanned {
        let key = normalize_home_path(&fresh.home_path);
        let current = merged
            .iter()
            .position(|jdk| normalize_home_path(&jdk.home_path) == key);
        match current {
            None => merged.push(fresh),
            Some(index) if merged[index].source == DiscoverySource::Scan => {
                let id = merged[index].id.clone();
                merged[index] = Jdk { id, ..fresh };
            }
            Some(_) => {}
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_and_version_parsers_do_not_need_a_machine_jdk() {
        let (version, vendor) = parse_java_version_output(
            b"",
            b"openjdk version \"17.0.12\" 2024-07-16\nOpenJDK Runtime Environment Temurin",
        )
        .unwrap();
        assert_eq!(version, "17.0.12");
        assert_eq!(vendor, "Eclipse Adoptium");
        assert!(parse_java_version_output(b"no version here", b"").is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn java_version_probe_executes_fake_command_and_reads_stderr() {
        let root = tempfile::TempDir::new().unwrap();
        let probe = root.path().join("fake-java.cmd");
        tokio::fs::write(
            &probe,
            "@echo off\r\n@echo openjdk version \"21.0.1\" 1>&2\r\n@echo Eclipse Temurin Runtime 1>&2\r\n",
        )
        .await
        .unwrap();

        let probed = probe_java_version(&probe, Duration::from_secs(2)).await;
        assert_eq!(
            probed,
            Some(("21.0.1".to_owned(), "Eclipse Adoptium".to_owned()))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn java_version_probe_executes_fake_command_and_reads_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::TempDir::new().unwrap();
        let probe = root.path().join("fake-java.sh");
        tokio::fs::write(
            &probe,
            "#!/bin/sh\necho 'openjdk version \"21.0.1\"' >&2\necho 'Eclipse Temurin Runtime' >&2\n",
        )
        .await
        .unwrap();
        let mut permissions = tokio::fs::metadata(&probe).await.unwrap().permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&probe, permissions)
            .await
            .unwrap();

        let probed = probe_java_version(&probe, Duration::from_secs(2)).await;
        assert_eq!(
            probed,
            Some(("21.0.1".to_owned(), "Eclipse Adoptium".to_owned()))
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn java_version_probe_stops_reading_at_64_kib_per_stream() {
        let root = tempfile::TempDir::new().unwrap();
        let probe = root.path().join("overflow-java.cmd");
        tokio::fs::write(
            &probe,
            concat!(
                "@echo off\r\n",
                "@echo openjdk version \"21.0.2\" 1>&2\r\n",
                "@echo Eclipse Temurin Runtime 1>&2\r\n",
                "@powershell.exe -NoProfile -Command \"[Console]::Error.Write('x' * 131072); Start-Sleep -Seconds 2\"\r\n",
            ),
        )
        .await
        .unwrap();

        let started = std::time::Instant::now();
        let probed = probe_java_version(&probe, Duration::from_secs(1)).await;

        assert_eq!(
            probed,
            Some(("21.0.2".to_owned(), "Eclipse Adoptium".to_owned())),
            "the version prefix should survive output truncation"
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn java_version_probe_still_times_out_without_output() {
        let root = tempfile::TempDir::new().unwrap();
        let probe = root.path().join("timeout-java.cmd");
        tokio::fs::write(
            &probe,
            "@echo off\r\n@for /L %i in (1,1,1000000) do @rem\r\n",
        )
        .await
        .unwrap();

        let started = std::time::Instant::now();
        let probed = probe_java_version(&probe, Duration::from_millis(50)).await;

        assert_eq!(probed, None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn java_version_probe_parses_output_from_nonzero_exit() {
        let root = tempfile::TempDir::new().unwrap();
        let probe = root.path().join("nonzero-java.cmd");
        tokio::fs::write(
            &probe,
            "@echo off\r\n@echo openjdk version \"17.0.14\" 1>&2\r\n@echo OpenJDK Runtime Environment 1>&2\r\n@exit /b 7\r\n",
        )
        .await
        .unwrap();

        let probed = probe_java_version(&probe, Duration::from_secs(2)).await;
        assert_eq!(probed, Some(("17.0.14".to_owned(), "OpenJDK".to_owned())));
    }
}
