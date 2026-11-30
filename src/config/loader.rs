use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::parser::parse_service_config;
use crate::config::{ConfigError, ServiceConfig};

pub(crate) const DEFAULT_CONFIG_DIRECTORY: &str = "/etc/buginit/";

/// Discover, read, and parse service configuration files in `directory`.
///
/// The scan is intentionally non-recursive. Only regular files with an exact
/// `.service` extension are considered.
pub(crate) fn load_service_configs(directory: &Path) -> Result<Vec<ServiceConfig>, ConfigError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(ConfigError::Io(io::Error::new(
                error.kind(),
                format!(
                    "failed to read configuration directory {}: {error}",
                    directory.display()
                ),
            )));
        }
    };

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            ConfigError::Io(io::Error::new(
                error.kind(),
                format!(
                    "failed to inspect an entry in {}: {error}",
                    directory.display()
                ),
            ))
        })?;

        let file_type = entry.file_type().map_err(|error| {
            ConfigError::Io(io::Error::new(
                error.kind(),
                format!("failed to inspect {}: {error}", entry.path().display()),
            ))
        })?;

        if !file_type.is_file() {
            continue;
        }

        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("service") {
            paths.push(path);
        }
    }

    paths.sort();

    let mut configs = Vec::with_capacity(paths.len());
    for path in paths {
        let contents = fs::read_to_string(&path).map_err(|error| {
            ConfigError::Io(io::Error::new(
                error.kind(),
                format!("failed to read service file {}: {error}", path.display()),
            ))
        })?;

        configs.push(parse_service_config(&path, &contents)?);
    }

    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TempDirectory {
        path: PathBuf,
    }

    impl TempDirectory {
        fn new() -> Self {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "buginit-loader-test-{}-{sequence}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Self { path }
        }

        fn write(&self, name: &str, contents: &str) {
            fs::write(self.path.join(name), contents).unwrap();
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn valid_service(program: &str) -> String {
        format!("[Service]\nExecStart={program}\n")
    }

    #[test]
    fn loads_one_valid_service_and_derives_name() {
        let directory = TempDirectory::new();
        directory.write("database.service", &valid_service("/bin/database"));

        let configs = load_service_configs(directory.path()).unwrap();

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "database");
        assert_eq!(configs[0].execution.program, "/bin/database");
    }

    #[test]
    fn loads_multiple_services_in_sorted_order() {
        let directory = TempDirectory::new();
        directory.write("zeta.service", &valid_service("/bin/zeta"));
        directory.write("alpha.service", &valid_service("/bin/alpha"));

        let configs = load_service_configs(directory.path()).unwrap();

        assert_eq!(
            configs
                .iter()
                .map(|config| config.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
    }

    #[test]
    fn ignores_files_with_other_extensions() {
        let directory = TempDirectory::new();
        directory.write("ignored.conf", "not a service file");
        directory.write("ignored.service.backup", &valid_service("/bin/no"));

        assert!(load_service_configs(directory.path()).unwrap().is_empty());
    }

    #[test]
    fn ignores_subdirectories_and_nested_service_files() {
        let directory = TempDirectory::new();
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("hidden.service"), valid_service("/bin/hidden")).unwrap();
        fs::write(
            directory.path().join("nested.service"),
            valid_service("/bin/root"),
        )
        .unwrap();

        let configs = load_service_configs(directory.path()).unwrap();

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "nested");
    }

    #[test]
    fn returns_empty_vector_for_empty_directory() {
        let directory = TempDirectory::new();

        assert!(load_service_configs(directory.path()).unwrap().is_empty());
    }

    #[test]
    fn returns_empty_vector_when_directory_does_not_exist() {
        let directory = TempDirectory::new();
        let missing = directory.path().join("missing");

        assert!(load_service_configs(&missing).unwrap().is_empty());
    }

    #[test]
    fn returns_parse_error_for_invalid_service_file() {
        let directory = TempDirectory::new();
        directory.write("broken.service", "[Service]\nExecStart=\n");

        let error = load_service_configs(directory.path()).unwrap_err();

        assert!(matches!(error, ConfigError::Parse { .. }));
        assert!(error.to_string().contains("broken.service"));
    }

    #[test]
    fn can_report_a_directory_read_error() {
        let path = std::env::temp_dir().join(format!(
            "buginit-loader-not-a-directory-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        fs::write(&path, "not a directory").unwrap();

        let error = load_service_configs(&path).unwrap_err();

        let _ = fs::remove_file(&path);
        assert!(matches!(error, ConfigError::Io(_)));
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn returns_read_error_for_unreadable_contents() {
        let directory = TempDirectory::new();
        fs::write(directory.path().join("invalid.service"), [0xff, 0xfe, 0xfd]).unwrap();

        let error = load_service_configs(directory.path()).unwrap_err();

        assert!(matches!(error, ConfigError::Io(_)));
        assert!(error.to_string().contains("invalid.service"));
    }

    #[test]
    fn returns_validation_error_with_file_path() {
        let directory = TempDirectory::new();
        directory.write(
            "invalid.service",
            "[Service]\nExecStart=/bin/true\nEnvironment=9BAD=value\n",
        );

        let error = load_service_configs(directory.path()).unwrap_err();

        assert!(matches!(error, ConfigError::Validation { .. }));
        assert!(error.to_string().contains("invalid.service"));
        assert!(error.to_string().contains("invalid variable name"));
    }

    #[cfg(unix)]
    #[test]
    fn ignores_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = TempDirectory::new();
        directory.write("target.service", &valid_service("/bin/target"));
        symlink(
            directory.path().join("target.service"),
            directory.path().join("link.service"),
        )
        .unwrap();

        let configs = load_service_configs(directory.path()).unwrap();

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "target");
    }
}
