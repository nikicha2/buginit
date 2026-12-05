use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::parser::parse_service_config;
use crate::config::{ConfigError, ServiceConfig};

pub(crate) const DEFAULT_CONFIG_DIRECTORY: &str = "/etc/buginit/";

#[derive(Debug)]
pub(crate) struct ConfigLoadError {
    pub path: PathBuf,
    pub service_name: Option<String>,
    pub error: ConfigError,
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.error)
    }
}

#[derive(Debug, Default)]
pub(crate) struct ConfigLoadReport {
    pub services: Vec<ServiceConfig>,
    pub errors: Vec<ConfigLoadError>,
}

fn service_name_from_path(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

/// Discover, read, and parse service configuration files in `directory`.
///
/// The scan is intentionally non-recursive. Only regular files with an exact
/// `.service` extension are considered. Directory-level failures are returned;
/// failures associated with one service file are included in the report.
pub(crate) fn load_service_configs(directory: &Path) -> Result<ConfigLoadReport, ConfigError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConfigError::Io(io::Error::new(
                error.kind(),
                format!(
                    "configuration directory {} does not exist: {error}",
                    directory.display()
                ),
            )));
        }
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

    let mut report = ConfigLoadReport::default();
    let mut parsed: Vec<(PathBuf, ServiceConfig)> = Vec::new();

    for path in paths {
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) => {
                report.errors.push(ConfigLoadError {
                    path: path.clone(),
                    service_name: service_name_from_path(&path),
                    error: ConfigError::Io(io::Error::new(
                        error.kind(),
                        format!("failed to read service file {}: {error}", path.display()),
                    )),
                });
                continue;
            }
        };

        match parse_service_config(&path, &contents) {
            Ok(config) => parsed.push((path, config)),
            Err(error) => report.errors.push(ConfigLoadError {
                path: path.clone(),
                service_name: service_name_from_path(&path),
                error,
            }),
        }
    }

    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for (_, config) in &parsed {
        *name_counts.entry(config.name.clone()).or_default() += 1;
    }

    for (path, config) in parsed {
        if name_counts.get(&config.name).copied().unwrap_or(0) > 1 {
            report.errors.push(ConfigLoadError {
                path: path.clone(),
                service_name: Some(config.name.clone()),
                error: ConfigError::DuplicateServiceName {
                    path,
                    name: config.name,
                },
            });
        } else {
            report.services.push(config);
        }
    }

    Ok(report)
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

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "database");
        assert_eq!(report.services[0].execution.program, "/bin/database");
    }

    #[test]
    fn loads_multiple_services_in_sorted_order() {
        let directory = TempDirectory::new();
        directory.write("zeta.service", &valid_service("/bin/zeta"));
        directory.write("alpha.service", &valid_service("/bin/alpha"));

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(
            report
                .services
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

        let report = load_service_configs(directory.path()).unwrap();

        assert!(report.services.is_empty());
        assert!(report.errors.is_empty());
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

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "nested");
    }

    #[test]
    fn returns_empty_report_for_empty_directory() {
        let directory = TempDirectory::new();

        assert!(
            load_service_configs(directory.path())
                .unwrap()
                .services
                .is_empty()
        );
    }

    #[test]
    fn returns_empty_report_when_directory_does_not_exist() {
        let directory = TempDirectory::new();
        let missing = directory.path().join("missing");

        let error = load_service_configs(&missing).unwrap_err();
        assert!(matches!(error, ConfigError::Io(_)));
        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn returns_parse_error_for_invalid_service_file() {
        let directory = TempDirectory::new();
        directory.write("broken.service", "[Service]\nExecStart=\n");

        let report = load_service_configs(directory.path()).unwrap();

        assert!(report.services.is_empty());
        assert!(matches!(report.errors[0].error, ConfigError::Parse { .. }));
        assert_eq!(report.errors[0].service_name.as_deref(), Some("broken"));
        assert!(report.errors[0].to_string().contains("broken.service"));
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

        let report = load_service_configs(directory.path()).unwrap();

        assert!(report.services.is_empty());
        assert!(matches!(report.errors[0].error, ConfigError::Io(_)));
        assert_eq!(report.errors[0].service_name.as_deref(), Some("invalid"));
    }

    #[test]
    fn returns_validation_error_with_file_path() {
        let directory = TempDirectory::new();
        directory.write(
            "invalid.service",
            "[Service]\nExecStart=/bin/true\nEnvironment=9BAD=value\n",
        );

        let report = load_service_configs(directory.path()).unwrap();

        assert!(report.services.is_empty());
        assert!(matches!(
            report.errors[0].error,
            ConfigError::Validation { .. }
        ));
        assert_eq!(report.errors[0].service_name.as_deref(), Some("invalid"));
        assert!(report.errors[0].to_string().contains("invalid.service"));
        assert!(
            report.errors[0]
                .to_string()
                .contains("invalid variable name")
        );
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

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "target");
    }

    #[test]
    fn loads_valid_services_alongside_one_invalid_service() {
        let directory = TempDirectory::new();
        directory.write("good.service", &valid_service("/bin/good"));
        directory.write("broken.service", "[Service]\nExecStart=\n");

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "good");
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].to_string().contains("broken.service"));
    }

    #[test]
    fn loads_valid_service_alongside_multiple_invalid_services() {
        let directory = TempDirectory::new();
        directory.write("good.service", &valid_service("/bin/good"));
        directory.write("broken-one.service", "[Service]\nExecStart=\n");
        directory.write("broken-two.service", "[Unit]\nRequires=missing\n");

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "good");
        assert_eq!(report.errors.len(), 2);
    }

    #[test]
    fn contradictory_ordering_rejects_only_invalid_service() {
        let directory = TempDirectory::new();
        directory.write("good.service", &valid_service("/bin/good"));
        directory.write(
            "contradictory.service",
            "[Unit]\nAfter=base\nBefore=base\n[Service]\nExecStart=/bin/bad\n",
        );

        let report = load_service_configs(directory.path()).unwrap();

        assert_eq!(report.services.len(), 1);
        assert_eq!(report.services[0].name, "good");
        assert_eq!(report.errors.len(), 1);
        assert!(
            report.errors[0]
                .to_string()
                .contains("contradictory ordering")
        );
        assert!(
            report.errors[0]
                .to_string()
                .contains("contradictory.service")
        );
    }
}
