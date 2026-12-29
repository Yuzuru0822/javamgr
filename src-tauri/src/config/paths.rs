use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult, IpcErrorCode};

/// All writable locations are derived from the caller-provided user-data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub user_data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub projects_file: PathBuf,
    pub jdks_file: PathBuf,
    pub mavens_file: PathBuf,
    pub settings_file: PathBuf,
    pub runs_file: PathBuf,
    pub mcp_port_file: PathBuf,
}

impl AppPaths {
    pub fn new(user_data_dir: impl AsRef<Path>) -> Self {
        let user_data_dir = user_data_dir.as_ref().to_path_buf();
        let config_dir = user_data_dir.join("config");
        Self {
            logs_dir: user_data_dir.join("logs"),
            projects_file: config_dir.join("projects.json"),
            jdks_file: config_dir.join("jdks.json"),
            mavens_file: config_dir.join("mavens.json"),
            settings_file: config_dir.join("settings.json"),
            runs_file: user_data_dir.join("runs.json"),
            mcp_port_file: user_data_dir.join("mcp.port"),
            user_data_dir,
            config_dir,
        }
    }
}

pub fn resolve_app_paths(user_data_dir: impl AsRef<Path>) -> AppPaths {
    AppPaths::new(user_data_dir)
}

/// Match startup behavior: pre-create config/, but not the customizable log directory.
pub async fn ensure_dirs(paths: &AppPaths) -> AppResult<()> {
    tokio::fs::create_dir_all(&paths.config_dir)
        .await
        .map_err(|error| AppError {
            code: IpcErrorCode::Internal,
            message: format!(
                "failed to create config directory {}: {error}",
                paths.config_dir.display()
            ),
            details: None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolving_paths_does_not_touch_the_process_working_directory() {
        let paths = resolve_app_paths(r"D:\injected\user-data");
        assert_eq!(
            paths.config_dir,
            PathBuf::from(r"D:\injected\user-data\config")
        );
        assert_eq!(
            paths.runs_file,
            PathBuf::from(r"D:\injected\user-data\runs.json")
        );
    }
}
