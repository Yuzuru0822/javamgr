use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use java_mgr::{
    contracts::{DiscoverySource, JarScanResult, Jdk, Maven},
    error::IpcErrorCode,
    scanner::{
        default_scan_roots, managed_jar_set, merge_jdks, merge_mavens, normalize_home_path,
        normalize_jar_path, parse_local_repo_from_settings, resolve_local_repo_with_home,
        scan_jars, scan_jdks, scan_mavens, suggest_project_name, validate_jdk_path,
        validate_maven_path, JdkScanOptions, MavenScanOptions, ScanJarsOptions, ScanRootSpec,
        JAR_SCAN_MAX_RESULTS,
    },
};
use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

const TEMURIN_RELEASE: &str =
    "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"17.0.9.9\"\nOS_NAME=\"Windows\"\n";
const _: () = assert!(JAR_SCAN_MAX_RESULTS > 0);

async fn make_fake_jdk(home: &Path, release: Option<&str>, exe_name: &str) {
    tokio::fs::create_dir_all(home.join("bin")).await.unwrap();
    tokio::fs::write(home.join("bin").join(exe_name), "not executed")
        .await
        .unwrap();
    if let Some(release) = release {
        tokio::fs::write(home.join("release"), release)
            .await
            .unwrap();
    }
}

async fn make_fake_maven(home: &Path, version: &str, settings: Option<&str>) {
    tokio::fs::create_dir_all(home.join("bin")).await.unwrap();
    tokio::fs::create_dir_all(home.join("lib")).await.unwrap();
    tokio::fs::write(home.join("bin").join("mvn.cmd"), "@echo off\r\n")
        .await
        .unwrap();
    tokio::fs::write(
        home.join("lib").join(format!("maven-core-{version}.jar")),
        "fake jar",
    )
    .await
    .unwrap();
    if let Some(settings) = settings {
        tokio::fs::create_dir_all(home.join("conf")).await.unwrap();
        tokio::fs::write(home.join("conf").join("settings.xml"), settings)
            .await
            .unwrap();
    }
}

fn hermetic_jdk_options(roots: Vec<ScanRootSpec>) -> JdkScanOptions {
    JdkScanOptions {
        roots: Some(roots),
        read_java_home_env: false,
        skip_version_probe: true,
        ..JdkScanOptions::default()
    }
}

fn hermetic_maven_options() -> MavenScanOptions {
    MavenScanOptions {
        use_environment: false,
        ..MavenScanOptions::default()
    }
}

fn jdk(id: &str, home: &str, source: DiscoverySource) -> Jdk {
    Jdk {
        id: id.to_owned(),
        name: "Test JDK".to_owned(),
        home_path: home.to_owned(),
        version: "17".to_owned(),
        vendor: "Test Vendor".to_owned(),
        source,
    }
}

fn maven(id: &str, home: &str, source: DiscoverySource) -> Maven {
    Maven {
        id: id.to_owned(),
        name: "Test Maven".to_owned(),
        home_path: home.to_owned(),
        version: "3.9.9".to_owned(),
        settings_path: None,
        local_repo_path: None,
        source,
    }
}

#[test]
fn default_jdk_roots_cover_legacy_vendors_and_microsoft_filter() {
    let roots = default_scan_roots();
    let normalized: Vec<String> = roots
        .iter()
        .map(|root| normalize_home_path(&root.dir.to_string_lossy()))
        .collect();
    assert_eq!(
        normalized,
        vec![
            "c:/program files/java",
            "c:/program files/eclipse adoptium",
            "c:/program files/zulu",
            "c:/program files/microsoft",
            "c:/program files/amazon corretto",
            "c:/program files (x86)/java",
        ]
    );
    let filtered: Vec<_> = roots.iter().filter(|root| root.jdk_prefix_only).collect();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        normalize_home_path(&filtered[0].dir.to_string_lossy()),
        "c:/program files/microsoft"
    );
}

#[test]
fn home_path_normalization_matches_windows_dedup_rules() {
    assert_eq!(normalize_home_path(r"D:\Java17\"), "d:/java17");
    assert_eq!(normalize_home_path("D:\\java17\\\\/"), "d:/java17");
    assert_eq!(normalize_home_path("d:/java17"), "d:/java17");
}

#[tokio::test]
async fn jdk_scan_reads_release_metadata_and_reports_progress() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("jdk-17.0.9.9-hotspot");
    make_fake_jdk(&home, Some(TEMURIN_RELEASE), "java.exe").await;
    tokio::fs::create_dir(root.path().join("not-a-jdk"))
        .await
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let options = JdkScanOptions {
        on_progress: Some(Arc::new(move |progress| {
            captured.lock().unwrap().push(progress);
        })),
        ..hermetic_jdk_options(vec![ScanRootSpec::new(root.path())])
    };

    let found = scan_jdks(options).await;

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].version, "17.0.9.9");
    assert_eq!(found[0].vendor, "Eclipse Adoptium");
    assert_eq!(found[0].name, "Eclipse Adoptium 17.0.9.9");
    assert_eq!(found[0].source, DiscoverySource::Scan);
    Uuid::parse_str(&found[0].id).unwrap();
    let events = events.lock().unwrap();
    assert!(!events.is_empty());
    assert_eq!(events.last().unwrap().found, 1);
    assert!(events.last().unwrap().scanned >= 2);
    assert!(events
        .windows(2)
        .all(|pair| pair[0].scanned <= pair[1].scanned));
}

#[tokio::test]
async fn jdk_scan_honors_java_home_prefix_filter_and_normalized_dedup() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("jdk-17");
    let ignored = root.path().join("edge");
    make_fake_jdk(&home, Some(TEMURIN_RELEASE), "java.exe").await;
    make_fake_jdk(&ignored, Some(TEMURIN_RELEASE), "java.exe").await;

    let filtered = scan_jdks(JdkScanOptions {
        java_home: Some(home.clone()),
        ..hermetic_jdk_options(vec![ScanRootSpec {
            dir: root.path().to_path_buf(),
            jdk_prefix_only: true,
        }])
    })
    .await;
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        normalize_home_path(&filtered[0].home_path),
        normalize_home_path(&home.to_string_lossy())
    );

    let unfiltered = scan_jdks(hermetic_jdk_options(vec![ScanRootSpec::new(root.path())])).await;
    assert_eq!(unfiltered.len(), 2);
}

#[tokio::test]
async fn jdk_release_without_version_or_vendor_uses_legacy_fallback_names() {
    let root = TempDir::new().unwrap();
    let no_vendor = root.path().join("jdk8");
    let no_version = root.path().join("jdk-bad-release");
    make_fake_jdk(&no_vendor, Some("JAVA_VERSION=\"1.8.0_392\"\n"), "java.exe").await;
    make_fake_jdk(&no_version, Some("OS_NAME=\"Windows\"\n"), "java.exe").await;

    let mut found = scan_jdks(hermetic_jdk_options(vec![ScanRootSpec::new(root.path())])).await;
    found.sort_by(|left, right| left.home_path.cmp(&right.home_path));

    assert_eq!(found.len(), 2);
    assert_eq!(found[0].version, "unknown");
    assert_eq!(found[0].name, "JDK unknown");
    assert_eq!(found[1].version, "1.8.0_392");
    assert_eq!(found[1].vendor, "unknown");
    assert_eq!(found[1].name, "JDK 1.8.0_392");
}

#[tokio::test]
async fn validate_jdk_path_accepts_case_insensitive_exe_and_rejects_invalid_homes() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("manual-jdk");
    make_fake_jdk(&home, Some(TEMURIN_RELEASE), "JAVA.EXE").await;

    let valid = validate_jdk_path(
        home.to_string_lossy(),
        JdkScanOptions {
            read_java_home_env: false,
            skip_version_probe: true,
            ..JdkScanOptions::default()
        },
    )
    .await;
    assert!(valid.ok);
    let draft = valid.jdk.unwrap();
    assert_eq!(draft.source, DiscoverySource::Manual);
    assert_eq!(draft.version, "17.0.9.9");
    Uuid::parse_str(&draft.id).unwrap();

    let missing = validate_jdk_path(
        root.path().join("missing").to_string_lossy(),
        JdkScanOptions::default(),
    )
    .await;
    assert!(!missing.ok);
    assert!(missing.error.unwrap().contains("java.exe"));
    let empty = validate_jdk_path("   ", JdkScanOptions::default()).await;
    assert!(!empty.ok);
    assert_eq!(empty.error.as_deref(), Some("JDK 路径不能为空"));
}

#[test]
fn merge_jdks_preserves_manual_entries_unseen_entries_and_scan_ids() {
    let home = r"C:\Java\jdk-17";
    let variant = "c:/java/jdk-17/";
    let manual = jdk("manual", home, DiscoverySource::Manual);
    assert_eq!(
        merge_jdks(
            vec![manual.clone()],
            vec![jdk("fresh", variant, DiscoverySource::Scan)]
        ),
        vec![manual]
    );

    let old = jdk("stable", home, DiscoverySource::Scan);
    let mut fresh = jdk("fresh", variant, DiscoverySource::Scan);
    fresh.version = "21".to_owned();
    fresh.vendor = "New Vendor".to_owned();
    let merged = merge_jdks(vec![old], vec![fresh]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].id, "stable");
    assert_eq!(merged[0].version, "21");
    assert_eq!(merged[0].vendor, "New Vendor");

    let unseen = jdk("unseen", r"E:\removed", DiscoverySource::Scan);
    let added = jdk("added", r"D:\new-jdk", DiscoverySource::Scan);
    let merged = merge_jdks(vec![unseen.clone()], vec![added.clone()]);
    assert_eq!(merged, vec![unseen, added]);
}

#[tokio::test]
async fn maven_validation_derives_version_settings_and_local_repository() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("apache-maven-3.9.9");
    make_fake_maven(
        &home,
        "3.9.9",
        Some("<settings><localRepository>../shared-repo</localRepository></settings>"),
    )
    .await;

    let validation = validate_maven_path(home.to_string_lossy()).await;

    assert!(validation.ok);
    let draft = validation.maven.unwrap();
    assert_eq!(draft.version, "3.9.9");
    assert_eq!(draft.name, "Apache Maven 3.9.9");
    assert_eq!(draft.source, DiscoverySource::Manual);
    assert_eq!(
        validation.default_settings_path,
        Some(
            home.join("conf")
                .join("settings.xml")
                .to_string_lossy()
                .into_owned()
        )
    );
    let repo = PathBuf::from(validation.settings_local_repo.unwrap());
    assert_eq!(repo, home.join("shared-repo"));
}

#[tokio::test]
async fn maven_validation_handles_missing_repo_unknown_version_and_bad_paths() {
    let root = TempDir::new().unwrap();
    let no_repo = root.path().join("maven-no-repo");
    make_fake_maven(&no_repo, "3.8.8", Some("<settings></settings>")).await;
    let validation = validate_maven_path(no_repo.to_string_lossy()).await;
    assert!(validation.ok);
    assert!(validation.default_settings_path.is_some());
    assert!(validation.settings_local_repo.is_none());

    let no_version = root.path().join("maven-no-version");
    tokio::fs::create_dir_all(no_version.join("bin"))
        .await
        .unwrap();
    tokio::fs::write(no_version.join("bin").join("MVN.CMD"), "fake")
        .await
        .unwrap();
    let validation = validate_maven_path(no_version.to_string_lossy()).await;
    assert!(validation.ok);
    assert_eq!(validation.maven.unwrap().version, "unknown");

    assert_eq!(
        validate_maven_path("  ").await.error.as_deref(),
        Some("Maven 路径不能为空")
    );
    let bad = validate_maven_path(root.path().join("absent").to_string_lossy()).await;
    assert!(!bad.ok);
    assert!(bad.error.unwrap().contains("mvn.cmd"));
}

#[tokio::test]
async fn settings_local_repo_parser_handles_missing_elements_and_relative_paths() {
    let root = TempDir::new().unwrap();
    let settings = root.path().join("custom-settings.xml");
    tokio::fs::write(
        &settings,
        "<settings><localRepository>../repo</localRepository></settings>",
    )
    .await
    .unwrap();
    assert_eq!(
        parse_local_repo_from_settings(&settings).await,
        Some(
            root.path()
                .parent()
                .unwrap()
                .join("repo")
                .to_string_lossy()
                .into_owned()
        )
    );
    tokio::fs::write(&settings, "<settings><mirrors/></settings>")
        .await
        .unwrap();
    assert_eq!(parse_local_repo_from_settings(&settings).await, None);
    assert_eq!(
        parse_local_repo_from_settings(root.path().join("absent.xml")).await,
        None
    );
}

#[tokio::test]
async fn maven_environment_scan_combines_and_deduplicates_all_sources() {
    let root = TempDir::new().unwrap();
    let home_a = root.path().join("maven-a");
    let home_b = root.path().join("maven-b");
    make_fake_maven(&home_a, "3.9.9", None).await;
    make_fake_maven(&home_b, "3.8.8", None).await;
    let path_env = std::env::join_paths([home_b.join("bin"), root.path().join("plain")])
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let mut found = scan_mavens(MavenScanOptions {
        m2_home: Some(home_a.clone()),
        maven_home: Some(home_a),
        path_env: Some(path_env),
        ..hermetic_maven_options()
    })
    .await;
    found.sort_by(|left, right| left.version.cmp(&right.version));

    assert_eq!(found.len(), 2);
    assert_eq!(found[0].version, "3.8.8");
    assert_eq!(found[1].version, "3.9.9");
    assert!(found
        .iter()
        .all(|maven| maven.source == DiscoverySource::Scan));
    assert!(scan_mavens(hermetic_maven_options()).await.is_empty());
}

#[test]
fn merge_mavens_keeps_custom_fields_and_stable_ids() {
    let home = r"D:\apache-maven-3.9.9";
    let variant = "d:/apache-maven-3.9.9/";
    let mut manual = maven("manual", home, DiscoverySource::Manual);
    manual.settings_path = Some("custom-settings.xml".to_owned());
    assert_eq!(
        merge_mavens(
            vec![manual.clone()],
            vec![maven("fresh", variant, DiscoverySource::Scan)]
        ),
        vec![manual]
    );

    let mut old = maven("stable", home, DiscoverySource::Scan);
    old.settings_path = Some("custom-settings.xml".to_owned());
    old.local_repo_path = Some("custom-repo".to_owned());
    let mut fresh = maven("fresh", variant, DiscoverySource::Scan);
    fresh.version = "3.9.10".to_owned();
    let merged = merge_mavens(vec![old], vec![fresh]);
    assert_eq!(merged[0].id, "stable");
    assert_eq!(merged[0].version, "3.9.10");
    assert_eq!(
        merged[0].settings_path.as_deref(),
        Some("custom-settings.xml")
    );
    assert_eq!(merged[0].local_repo_path.as_deref(), Some("custom-repo"));

    let unseen = maven("unseen", r"E:\removed", DiscoverySource::Scan);
    let added = maven("added", r"D:\new-maven", DiscoverySource::Scan);
    assert_eq!(
        merge_mavens(vec![unseen.clone()], vec![added.clone()]),
        vec![unseen, added]
    );
}

#[tokio::test]
async fn local_repo_resolution_uses_explicit_then_settings_then_existing_default() {
    let root = TempDir::new().unwrap();
    let settings = root.path().join("settings.xml");
    tokio::fs::write(
        &settings,
        "<settings><localRepository>settings-repo</localRepository></settings>",
    )
    .await
    .unwrap();
    let mut value = maven("m", r"D:\maven", DiscoverySource::Manual);
    value.local_repo_path = Some("explicit-repo".to_owned());
    value.settings_path = Some(settings.to_string_lossy().into_owned());
    assert_eq!(
        resolve_local_repo_with_home(&value, Some(root.path()))
            .await
            .as_deref(),
        Some("explicit-repo")
    );

    value.local_repo_path = None;
    assert_eq!(
        resolve_local_repo_with_home(&value, Some(root.path())).await,
        Some(
            root.path()
                .join("settings-repo")
                .to_string_lossy()
                .into_owned()
        )
    );

    value.settings_path = None;
    assert_eq!(
        resolve_local_repo_with_home(&value, Some(root.path())).await,
        None
    );
    tokio::fs::create_dir_all(root.path().join(".m2").join("repository"))
        .await
        .unwrap();
    assert_eq!(
        resolve_local_repo_with_home(&value, Some(root.path())).await,
        Some(
            root.path()
                .join(".m2")
                .join("repository")
                .to_string_lossy()
                .into_owned()
        )
    );
}

#[tokio::test]
async fn empty_explicit_local_repo_falls_back_to_settings() {
    let root = TempDir::new().unwrap();
    let settings = root.path().join("settings.xml");
    tokio::fs::write(
        &settings,
        "<settings><localRepository>settings-repo</localRepository></settings>",
    )
    .await
    .unwrap();
    let mut value = maven("m", r"D:\maven", DiscoverySource::Manual);
    value.local_repo_path = Some(String::new());
    value.settings_path = Some(settings.to_string_lossy().into_owned());

    assert_eq!(
        resolve_local_repo_with_home(&value, Some(root.path())).await,
        Some(
            root.path()
                .join("settings-repo")
                .to_string_lossy()
                .into_owned()
        )
    );
}

async fn touch_jar(root: &Path, relative: &str, size: usize) -> PathBuf {
    let path = root.join(relative);
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&path, vec![7_u8; size]).await.unwrap();
    path
}

fn assert_sorted(result: &JarScanResult) {
    let mut sorted = result
        .jars
        .iter()
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>();
    sorted.sort_by_key(|path| path.to_lowercase());
    assert_eq!(
        result
            .jars
            .iter()
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>(),
        sorted
    );
}

#[tokio::test]
async fn jar_scan_recurses_breadth_first_sorts_and_collects_metadata() {
    let root = TempDir::new().unwrap();
    let alpha = touch_jar(root.path(), "svc/alpha.jar", 128).await;
    let beta = touch_jar(root.path(), "nested/deep/beta.JAR", 2048).await;
    touch_jar(root.path(), "svc/not-a-jar.jar.bak", 8).await;
    touch_jar(root.path(), "svc/notes.txt", 8).await;

    let result = scan_jars(root.path(), &HashSet::new(), ScanJarsOptions::default())
        .await
        .unwrap();

    assert_eq!(result.jars.len(), 2);
    assert_sorted(&result);
    assert!(!result.truncated);
    assert!(result.skipped_dirs.is_empty());
    let beta_key = normalize_jar_path(&beta);
    let beta_entry = result
        .jars
        .iter()
        .find(|entry| normalize_jar_path(&entry.path) == beta_key)
        .unwrap();
    assert_eq!(beta_entry.suggested_name, "beta");
    assert_eq!(beta_entry.size_bytes, 2048);
    OffsetDateTime::parse(
        &beta_entry.mtime_iso,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let alpha_key = normalize_jar_path(&alpha);
    assert!(result
        .jars
        .iter()
        .any(|entry| normalize_jar_path(&entry.path) == alpha_key));
}

#[tokio::test]
async fn jar_scan_marks_managed_paths_case_insensitively() {
    let root = TempDir::new().unwrap();
    let managed = touch_jar(root.path(), "existing.jar", 16).await;
    let free = touch_jar(root.path(), "free.jar", 16).await;
    let managed_set = managed_jar_set([managed.to_string_lossy().to_uppercase()]);

    let result = scan_jars(root.path(), &managed_set, ScanJarsOptions::default())
        .await
        .unwrap();

    for entry in result.jars {
        let expected = entry.path.eq_ignore_ascii_case(&managed.to_string_lossy());
        assert_eq!(entry.already_managed, expected, "{}", entry.path);
        if !expected {
            assert!(entry.path.eq_ignore_ascii_case(&free.to_string_lossy()));
        }
    }
}

#[tokio::test]
async fn jar_scan_truncates_at_limit_and_rejects_invalid_roots() {
    let root = TempDir::new().unwrap();
    for index in 0..5 {
        touch_jar(root.path(), &format!("jars/t{index}.jar"), 1).await;
    }
    let result = scan_jars(
        root.path(),
        &HashSet::new(),
        ScanJarsOptions { max_results: 3 },
    )
    .await
    .unwrap();
    assert_eq!(result.jars.len(), 3);
    assert!(result.truncated);
    assert_sorted(&result);

    let missing = scan_jars(
        root.path().join("absent"),
        &HashSet::new(),
        ScanJarsOptions::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code, IpcErrorCode::Internal);
    let file = touch_jar(root.path(), "file.jar", 1).await;
    let not_directory = scan_jars(&file, &HashSet::new(), ScanJarsOptions::default())
        .await
        .unwrap_err();
    assert_eq!(not_directory.code, IpcErrorCode::ValidationError);
    assert!(not_directory.message.contains("不是目录"));
}

#[test]
fn jar_helpers_normalize_paths_and_suggest_names() {
    assert!(Path::new(&normalize_jar_path("relative.jar")).is_absolute());
    assert_eq!(
        normalize_jar_path("RELATIVE.JAR"),
        normalize_jar_path("relative.jar")
    );
    assert_eq!(suggest_project_name("Order.Service.JAR"), "Order.Service");
    assert_eq!(suggest_project_name("  spaced.jar  "), "spaced");
    assert_eq!(suggest_project_name(".jar"), "imported-project");
}

#[tokio::test]
#[cfg(unix)]
async fn jar_scan_does_not_follow_directory_symlinks() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    touch_jar(outside.path(), "hidden.jar", 1).await;
    symlink(outside.path(), root.path().join("linked")).unwrap();

    let result = scan_jars(root.path(), &HashSet::new(), ScanJarsOptions::default())
        .await
        .unwrap();
    assert!(result.jars.is_empty());
}
