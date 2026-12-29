use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use java_mgr::{
    config::{ensure_dirs, AppPaths, ConfigStore, JdkInput, MavenInput, SettingsPatch},
    contracts::{DiscoverySource, ExitPolicy, ProjectInput, Settings},
    error::IpcErrorCode,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use uuid::Uuid;

fn project_input(name: &str) -> ProjectInput {
    ProjectInput {
        id: None,
        name: name.to_owned(),
        jar_path: r"C:\fixtures\demo.jar".to_owned(),
        jdk_id: "jdk-initial".to_owned(),
        jvm_args: vec!["-Xms128m".to_owned(), "-Xmx256m".to_owned()],
        program_args: vec!["--interval=1000".to_owned()],
        env_vars: HashMap::from([("APP_ENV".to_owned(), "test".to_owned())]),
        log_file_path: None,
        encoding_override: None,
        maven_id: None,
        build_command: None,
        build_dir: None,
    }
}

fn jdk_input(name: &str) -> JdkInput {
    JdkInput {
        id: None,
        name: name.to_owned(),
        home_path: r"D:\fixtures\jdk-17".to_owned(),
        version: "17.0.9".to_owned(),
        vendor: "Eclipse Adoptium".to_owned(),
        source: DiscoverySource::Manual,
    }
}

fn maven_input(name: &str) -> MavenInput {
    MavenInput {
        id: None,
        name: name.to_owned(),
        home_path: r"D:\fixtures\apache-maven-3.9.9".to_owned(),
        version: "3.9.9".to_owned(),
        settings_path: Some(r"D:\fixtures\settings.xml".to_owned()),
        local_repo_path: Some(r"D:\fixtures\repository".to_owned()),
        source: DiscoverySource::Manual,
    }
}

async fn read_json(path: &Path) -> Value {
    serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap()
}

async fn make_store(root: &TempDir) -> (AppPaths, Arc<ConfigStore>) {
    let paths = AppPaths::new(root.path().join("injected-user-data"));
    let store = ConfigStore::init(paths.clone()).await.unwrap();
    (paths, store)
}

#[test]
fn app_paths_derive_every_store_path_from_injected_user_data() {
    let root = TempDir::new().unwrap();
    let user_data = root.path().join("custom-user-data");
    let paths = AppPaths::new(&user_data);

    assert_eq!(paths.user_data_dir, user_data);
    assert_eq!(paths.config_dir, user_data.join("config"));
    assert_eq!(paths.logs_dir, user_data.join("logs"));
    assert_eq!(paths.projects_file, paths.config_dir.join("projects.json"));
    assert_eq!(paths.jdks_file, paths.config_dir.join("jdks.json"));
    assert_eq!(paths.mavens_file, paths.config_dir.join("mavens.json"));
    assert_eq!(paths.settings_file, paths.config_dir.join("settings.json"));
    assert_eq!(paths.runs_file, user_data.join("runs.json"));
    assert_eq!(paths.mcp_port_file, user_data.join("mcp.port"));
}

#[tokio::test]
async fn init_creates_four_default_json_files_only_under_injected_paths() {
    let root = TempDir::new().unwrap();
    let outside_sentinel = root.path().join("outside-sentinel");
    tokio::fs::write(&outside_sentinel, "untouched")
        .await
        .unwrap();

    let (paths, store) = make_store(&root).await;

    for file in [
        &paths.projects_file,
        &paths.jdks_file,
        &paths.mavens_file,
        &paths.settings_file,
    ] {
        assert!(file.starts_with(&paths.user_data_dir));
        assert!(file.is_file(), "missing {}", file.display());
    }
    assert_eq!(read_json(&paths.projects_file).await, json!([]));
    assert_eq!(read_json(&paths.jdks_file).await, json!([]));
    assert_eq!(read_json(&paths.mavens_file).await, json!([]));
    assert_eq!(store.get_settings().await, Settings::default());
    assert_eq!(
        tokio::fs::read_to_string(outside_sentinel).await.unwrap(),
        "untouched"
    );
    assert!(
        !paths.logs_dir.exists(),
        "init must not eagerly create logs/"
    );
}

#[tokio::test]
async fn ensure_dirs_is_idempotent_and_only_precreates_config_dir() {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path().join("user-data"));

    ensure_dirs(&paths).await.unwrap();
    ensure_dirs(&paths).await.unwrap();

    assert!(paths.config_dir.is_dir());
    assert!(!paths.logs_dir.exists());
}

#[tokio::test]
async fn missing_settings_fields_are_backfilled_without_losing_existing_values() {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    ensure_dirs(&paths).await.unwrap();
    tokio::fs::write(
        &paths.settings_file,
        serde_json::to_vec(&json!({"mcpPort": 7800, "logRunsToKeep": 4, "closeToTray": false}))
            .unwrap(),
    )
    .await
    .unwrap();

    let store = ConfigStore::init(paths.clone()).await.unwrap();
    let settings = store.get_settings().await;
    assert_eq!(settings.mcp_port, 7800);
    assert_eq!(settings.log_runs_to_keep, 4);
    assert!(!settings.close_to_tray);
    assert_eq!(settings.log_retention_days, 7);
    assert_eq!(settings.log_max_total_mb, 512);
    assert_eq!(settings.stdout_log_dir, "");

    store
        .set_settings(SettingsPatch {
            web_enabled: Some(false),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();
    let disk = read_json(&paths.settings_file).await;
    assert_eq!(disk["mcpPort"], 7800);
    assert_eq!(disk["logRetentionDays"], 7);
    assert_eq!(disk["webEnabled"], false);
}

#[tokio::test]
async fn malformed_and_wrong_shape_files_are_backed_up_then_rebuilt() {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    ensure_dirs(&paths).await.unwrap();
    let fixtures = [
        (&paths.projects_file, "{not-json"),
        (&paths.jdks_file, r#"{"wrong":"object"}"#),
        (&paths.mavens_file, "}}}broken"),
        (&paths.settings_file, r#"{"mcpPort":"seven"}"#),
    ];
    for (file, contents) in &fixtures {
        tokio::fs::write(file, contents).await.unwrap();
    }

    let store = ConfigStore::init(paths.clone()).await.unwrap();

    assert!(store.list_projects().await.is_empty());
    assert!(store.list_jdks().await.is_empty());
    assert!(store.list_mavens().await.is_empty());
    assert_eq!(store.get_settings().await, Settings::default());
    for (file, original) in fixtures {
        let file_name = file.file_name().unwrap().to_string_lossy();
        let mut backups = tokio::fs::read_dir(&paths.config_dir).await.unwrap();
        let mut matching = Vec::new();
        while let Some(entry) = backups.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&format!("{file_name}.corrupt-")) {
                matching.push(entry.path());
            }
        }
        assert_eq!(matching.len(), 1, "expected one backup for {file_name}");
        assert_eq!(
            tokio::fs::read_to_string(&matching[0]).await.unwrap(),
            original
        );
        let rebuilt = tokio::fs::read_to_string(&file).await.unwrap();
        serde_json::from_str::<Value>(&rebuilt).unwrap();
    }
}

#[tokio::test]
async fn log_settings_outside_ranges_fall_back_individually() {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    ensure_dirs(&paths).await.unwrap();
    tokio::fs::write(
        &paths.settings_file,
        r#"{
            "mcpPort": 7800,
            "logMaxFileMb": -5,
            "logMaxRotations": 0,
            "logRunsToKeep": 1.5,
            "logRetentionDays": 1e999,
            "logMaxTotalMb": 0
        }"#,
    )
    .await
    .unwrap();

    let store = ConfigStore::init(paths).await.unwrap();
    let settings = store.get_settings().await;
    let defaults = Settings::default();

    assert_eq!(settings.mcp_port, 7800);
    assert_eq!(settings.log_max_file_mb, defaults.log_max_file_mb);
    assert_eq!(settings.log_max_rotations, defaults.log_max_rotations);
    assert_eq!(settings.log_runs_to_keep, defaults.log_runs_to_keep);
    assert_eq!(settings.log_retention_days, defaults.log_retention_days);
    assert_eq!(settings.log_max_total_mb, defaults.log_max_total_mb);
}

#[tokio::test]
async fn settings_patch_merges_persists_validates_ranges_and_returns_clones() {
    let root = TempDir::new().unwrap();
    let (paths, store) = make_store(&root).await;

    let mut changed = store
        .set_settings(SettingsPatch {
            mcp_port: Some(7788),
            exit_policy: Some(ExitPolicy::StopAll),
            scan_roots: Some(vec![r"D:\scan".to_owned()]),
            log_runs_to_keep: Some(0),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();

    assert_eq!(changed.mcp_port, 7788);
    assert_eq!(changed.exit_policy, ExitPolicy::StopAll);
    assert_eq!(
        changed.log_runs_to_keep,
        Settings::default().log_runs_to_keep
    );
    assert!(changed.mcp_enabled);
    changed.scan_roots.push("mutation".to_owned());
    assert_eq!(store.get_settings().await.scan_roots, vec![r"D:\scan"]);

    store
        .set_settings(SettingsPatch {
            close_to_tray: Some(false),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();
    let disk = read_json(&paths.settings_file).await;
    assert_eq!(disk["mcpPort"], 7788);
    assert_eq!(disk["closeToTray"], false);
    assert_eq!(disk["exitPolicy"], "stopAll");
}

#[tokio::test]
async fn project_crud_is_persistent_complete_replace_and_clone_safe() {
    let root = TempDir::new().unwrap();
    let (paths, store) = make_store(&root).await;

    let mut created = store
        .create_project(project_input("LoggyDemo"))
        .await
        .unwrap();
    Uuid::parse_str(&created.id).unwrap();
    created.name = "external mutation".to_owned();
    created
        .env_vars
        .insert("MUTATED".to_owned(), "yes".to_owned());
    assert_eq!(store.list_projects().await[0].name, "LoggyDemo");
    assert!(!store.list_projects().await[0]
        .env_vars
        .contains_key("MUTATED"));
    assert_eq!(
        read_json(&paths.projects_file).await[0]["name"],
        "LoggyDemo"
    );

    let mut replacement = project_input("LoggyRenamed");
    replacement.id = Some(created.id.clone());
    replacement.jvm_args = vec!["-Xmx512m".to_owned()];
    replacement.maven_id = Some("maven-1".to_owned());
    replacement.build_command = Some("clean package".to_owned());
    let updated = store.update_project(replacement).await.unwrap();
    assert_eq!(updated.name, "LoggyRenamed");
    assert_eq!(updated.jvm_args, vec!["-Xmx512m"]);
    assert_eq!(updated.maven_id.as_deref(), Some("maven-1"));

    let mut cleared = project_input("LoggyRenamed");
    cleared.id = Some(created.id.clone());
    let updated = store.update_project(cleared).await.unwrap();
    assert_eq!(updated.maven_id, None);
    assert_eq!(updated.build_command, None);

    let reopened = ConfigStore::init(paths.clone()).await.unwrap();
    assert_eq!(reopened.list_projects().await, vec![updated.clone()]);
    let missing = store
        .update_project(ProjectInput {
            id: Some("missing".to_owned()),
            ..project_input("missing")
        })
        .await
        .unwrap_err();
    assert_eq!(missing.code, IpcErrorCode::NotFound);

    assert_eq!(store.delete_project(&created.id).await.unwrap(), updated);
    assert!(store.list_projects().await.is_empty());
    assert_eq!(read_json(&paths.projects_file).await, json!([]));
    assert_eq!(
        store.delete_project(&created.id).await.unwrap_err().code,
        IpcErrorCode::NotFound
    );
    assert_eq!(
        store
            .update_project(project_input("no id"))
            .await
            .unwrap_err()
            .code,
        IpcErrorCode::ValidationError
    );
}

#[tokio::test]
async fn jdk_and_maven_crud_replace_and_unknown_ids_match_store_semantics() {
    let root = TempDir::new().unwrap();
    let (_paths, store) = make_store(&root).await;

    let jdk = store.add_jdk(jdk_input("Temurin 17")).await.unwrap();
    Uuid::parse_str(&jdk.id).unwrap();
    let mut changed_jdk = jdk.clone();
    changed_jdk.version = "17.0.10".to_owned();
    assert_eq!(
        store.update_jdk(changed_jdk.clone()).await.unwrap().version,
        "17.0.10"
    );
    let replacement = java_mgr::contracts::Jdk {
        id: "jdk-replacement".to_owned(),
        source: DiscoverySource::Scan,
        ..jdk.clone()
    };
    assert_eq!(
        store.replace_jdks(vec![replacement.clone()]).await.unwrap(),
        vec![replacement.clone()]
    );
    let mut listed = store.list_jdks().await;
    listed[0].name = "mutated".to_owned();
    assert_ne!(store.list_jdks().await[0].name, "mutated");
    assert_eq!(
        store.remove_jdk(&replacement.id).await.unwrap(),
        replacement
    );

    let maven = store.add_maven(maven_input("Maven A")).await.unwrap();
    Uuid::parse_str(&maven.id).unwrap();
    assert_eq!(
        maven.settings_path.as_deref(),
        Some(r"D:\fixtures\settings.xml")
    );
    let mut changed_maven = maven.clone();
    changed_maven.settings_path = None;
    changed_maven.version = "3.9.10".to_owned();
    let changed_maven = store.update_maven(changed_maven).await.unwrap();
    assert_eq!(changed_maven.settings_path, None);
    assert_eq!(changed_maven.local_repo_path, maven.local_repo_path);
    let replacement = java_mgr::contracts::Maven {
        id: "maven-replacement".to_owned(),
        source: DiscoverySource::Scan,
        ..changed_maven
    };
    assert_eq!(
        store
            .replace_mavens(vec![replacement.clone()])
            .await
            .unwrap(),
        vec![replacement.clone()]
    );
    assert_eq!(
        store.remove_maven(&replacement.id).await.unwrap(),
        replacement
    );

    assert_eq!(
        store.update_jdk(jdk).await.unwrap_err().code,
        IpcErrorCode::NotFound
    );
    assert_eq!(
        store.remove_jdk("ghost").await.unwrap_err().code,
        IpcErrorCode::NotFound
    );
    assert_eq!(
        store.update_maven(maven).await.unwrap_err().code,
        IpcErrorCode::NotFound
    );
    assert_eq!(
        store.remove_maven("ghost").await.unwrap_err().code,
        IpcErrorCode::NotFound
    );
}

#[tokio::test]
async fn referenced_jdk_and_maven_cannot_be_removed() {
    let root = TempDir::new().unwrap();
    let (_paths, store) = make_store(&root).await;
    let jdk = store.add_jdk(jdk_input("Shared JDK")).await.unwrap();
    let maven = store.add_maven(maven_input("Shared Maven")).await.unwrap();

    for name in ["BuildableA", "BuildableB"] {
        let mut input = project_input(name);
        input.jdk_id = jdk.id.clone();
        input.maven_id = Some(maven.id.clone());
        store.create_project(input).await.unwrap();
    }

    let jdk_error = store.remove_jdk(&jdk.id).await.unwrap_err();
    assert_eq!(jdk_error.code, IpcErrorCode::Conflict);
    assert!(jdk_error.message.contains("BuildableA"));
    assert!(jdk_error.message.contains("BuildableB"));
    let maven_error = store.remove_maven(&maven.id).await.unwrap_err();
    assert_eq!(maven_error.code, IpcErrorCode::Conflict);
    assert!(maven_error.message.contains("BuildableA"));
    assert!(maven_error.message.contains("BuildableB"));
    assert_eq!(store.list_jdks().await.len(), 1);
    assert_eq!(store.list_mavens().await.len(), 1);

    for project in store.list_projects().await {
        store.delete_project(&project.id).await.unwrap();
    }
    assert_eq!(store.remove_jdk(&jdk.id).await.unwrap().id, jdk.id);
    assert_eq!(store.remove_maven(&maven.id).await.unwrap().id, maven.id);
}

#[tokio::test]
async fn atomic_writes_leave_valid_json_no_tmp_and_support_concurrent_calls() {
    let root = TempDir::new().unwrap();
    let (paths, store) = make_store(&root).await;
    let mut tasks = Vec::new();
    for index in 0..8 {
        let store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            store
                .create_project(project_input(&format!("P{index}")))
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    let mut projects = store.list_projects().await;
    projects.sort_by(|left, right| left.name.cmp(&right.name));
    assert_eq!(projects.len(), 8);
    let disk = read_json(&paths.projects_file).await;
    assert_eq!(disk.as_array().unwrap().len(), 8);
    let mut entries = tokio::fs::read_dir(&paths.config_dir).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        assert!(!entry.file_name().to_string_lossy().ends_with(".tmp"));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn snapshot_reads_do_not_wait_for_blocked_filesystem_rename() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;

    let root = TempDir::new().unwrap();
    let (paths, store) = make_store(&root).await;
    // Allow no sharing on the destination so rename retries remain in flight.
    let destination_guard = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&paths.projects_file)
        .unwrap();
    let writer = {
        let store = Arc::clone(&store);
        tokio::spawn(async move { store.create_project(project_input("NonBlockingRead")).await })
    };
    let temp = {
        let mut value = paths.projects_file.as_os_str().to_owned();
        value.push(".tmp");
        std::path::PathBuf::from(value)
    };
    let mut temp_observed = false;
    for _ in 0..100 {
        if temp.exists() {
            temp_observed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(temp_observed, "writer never reached the atomic rename");

    let read_during_rename =
        tokio::time::timeout(Duration::from_millis(50), store.list_projects()).await;
    drop(destination_guard);
    writer.await.unwrap().unwrap();

    let snapshot = read_during_rename.expect("snapshot read was blocked by filesystem persistence");
    assert!(
        snapshot.is_empty(),
        "read must observe the last committed snapshot"
    );
    assert_eq!(store.list_projects().await.len(), 1);
}

#[cfg(windows)]
#[tokio::test]
async fn corrupt_backup_failure_writes_eprintln_diagnostic() {
    const ROOT_ENV: &str = "JAVAMGR_TEST_CORRUPT_BACKUP_ROOT";
    if let Ok(root) = std::env::var(ROOT_ENV) {
        let result = ConfigStore::init(AppPaths::new(root)).await;
        assert!(
            result.is_err(),
            "the locked active file must remain an error"
        );
        return;
    }

    use std::os::windows::fs::OpenOptionsExt;

    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    ensure_dirs(&paths).await.unwrap();
    tokio::fs::write(&paths.projects_file, "{not-json")
        .await
        .unwrap();
    // Read/write sharing lets the child parse the file, while denying delete
    // sharing makes both the backup rename and replacement rename fail.
    let _locked_corrupt_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(1 | 2)
        .open(&paths.projects_file)
        .unwrap();

    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("corrupt_backup_failure_writes_eprintln_diagnostic")
        .arg("--nocapture")
        .env(ROOT_ENV, root.path())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "diagnostic child failed\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("备份失败") && stderr.contains("projects.json"),
        "missing backup failure diagnostic\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn dropped_caller_persistence_failure_logs_operation_and_error() {
    const ROOT_ENV: &str = "JAVAMGR_TEST_DROPPED_CALLER_ROOT";
    if let Ok(root) = std::env::var(ROOT_ENV) {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::Duration;

        let paths = AppPaths::new(root);
        let store = ConfigStore::init(paths.clone()).await.unwrap();
        let _destination_guard = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&paths.projects_file)
            .unwrap();
        let caller = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.create_project(project_input("DroppedCaller")).await }
        });
        let temp = {
            let mut value = paths.projects_file.as_os_str().to_owned();
            value.push(".tmp");
            std::path::PathBuf::from(value)
        };
        let mut temp_observed = false;
        for _ in 0..100 {
            if temp.exists() {
                temp_observed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(temp_observed, "writer never reached persistence");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        // Keep the destination locked until all rename retries and the failed
        // response send have completed.
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(store.list_projects().await.is_empty());
        return;
    }

    let root = TempDir::new().unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("dropped_caller_persistence_failure_logs_operation_and_error")
        .arg("--nocapture")
        .env(ROOT_ENV, root.path())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "dropped caller child failed\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("create_project") && stderr.contains("failed to rename"),
        "missing operation or persistence error\nstdout: {stdout}\nstderr: {stderr}"
    );
}
