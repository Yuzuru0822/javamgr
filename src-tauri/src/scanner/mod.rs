mod jar;
mod jdk;
mod maven;

use std::io;
use std::path::{Path, PathBuf};

use path_clean::PathClean;

pub use jar::{
    managed_jar_set, normalize_jar_path, scan_jars, suggest_project_name, ScanJarsOptions,
    JAR_SCAN_MAX_RESULTS,
};
pub use jdk::{
    default_scan_roots, merge_jdks, normalize_home_path, scan_jdks, validate_jdk_path,
    JdkScanOptions, ScanProgressCallback, ScanRootSpec,
};
pub use maven::{
    merge_mavens, parse_local_repo_from_settings, resolve_local_repo, resolve_local_repo_with_home,
    scan_mavens, validate_maven_path, MavenScanOptions,
};

pub(crate) fn absolute_clean(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.clean())
    } else {
        Ok(std::env::current_dir()?.join(path).clean())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_clean_resolves_parent_components_without_requiring_existence() {
        let path = absolute_clean(Path::new("definitely-not-real/child/../file.jar")).unwrap();
        assert!(path.is_absolute());
        assert!(!path.to_string_lossy().contains(".."));
        assert!(path.ends_with("file.jar"));
    }
}
