use std::{collections::HashSet, error::Error, fmt};

use crate::config::{ConfigError, ServiceConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuplicateServiceNameError {
    pub duplicate_name: String,
}

impl fmt::Display for DuplicateServiceNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "duplicate service name: {}", self.duplicate_name)
    }
}

impl Error for DuplicateServiceNameError {}

pub(crate) fn validate_unique_names(
    services: &[ServiceConfig],
) -> Result<(), DuplicateServiceNameError> {
    let mut names = HashSet::new();

    for service in services {
        if !names.insert(service.name.as_str()) {
            return Err(DuplicateServiceNameError {
                duplicate_name: service.name.clone(),
            });
        }
    }

    Ok(())
}

pub(crate) fn validate_service_config(config: &ServiceConfig) -> Result<(), ConfigError> {
    for entry in &config.execution.environment {
        let (name, _value) = entry.split_once('=').ok_or_else(|| {
            validation_error(format!(
                "invalid environment entry '{entry}': missing '=' separator"
            ))
        })?;

        if name.is_empty() {
            return Err(validation_error(format!(
                "invalid environment entry '{entry}': variable name is empty"
            )));
        }

        let valid_name = name
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
            && name
                .bytes()
                .all(|character| character.is_ascii_alphanumeric() || character == b'_');
        if !valid_name {
            return Err(validation_error(format!(
                "invalid environment entry '{entry}': invalid variable name '{name}'"
            )));
        }
    }

    validate_relationship(config, "requires", &config.startup.requires)?;
    validate_relationship(config, "wants", &config.startup.wants)?;
    validate_relationship(config, "after", &config.startup.after)?;
    validate_relationship(config, "before", &config.startup.before)?;
    validate_relationship(config, "on_failure", &config.supervision.on_failure)?;

    if config.supervision.restart.is_none() {
        if config.supervision.restart_delay.is_some() {
            return Err(validation_error(format!(
                "service '{}' specifies restart_delay but has no restart policy",
                config.name
            )));
        }
        if config.supervision.restart_limit.is_some() {
            return Err(validation_error(format!(
                "service '{}' specifies restart_limit but has no restart policy",
                config.name
            )));
        }
    }

    Ok(())
}

fn validate_relationship(
    config: &ServiceConfig,
    relationship: &str,
    references: &[String],
) -> Result<(), ConfigError> {
    let mut seen = HashSet::new();

    for referenced_name in references {
        if !seen.insert(referenced_name.as_str()) {
            return Err(validation_error(format!(
                "duplicate service name '{referenced_name}' in {relationship} relationship list"
            )));
        }

        if referenced_name == &config.name {
            return Err(validation_error(format!(
                "service '{}' contains a self-reference in {relationship}",
                config.name
            )));
        }
    }

    Ok(())
}

fn validation_error(message: String) -> ConfigError {
    ConfigError::Validation(message)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::config::{
        ExecutionConfig, RestartPolicy, ServiceType, StartupConfig, SupervisionConfig,
    };

    use super::*;

    fn service() -> ServiceConfig {
        ServiceConfig {
            name: "example".to_string(),
            execution: ExecutionConfig {
                program: "/bin/true".to_string(),
                args: vec![],
                working_directory: None,
                environment: vec![],
                environment_file: vec![],
            },
            startup: StartupConfig::default(),
            supervision: SupervisionConfig {
                service_type: ServiceType::Simple,
                restart: None,
                restart_delay: None,
                restart_limit: None,
                on_failure: vec![],
            },
        }
    }

    #[test]
    fn accepts_valid_environment_entries() {
        let mut config = service();
        config.execution.environment = vec![
            "NAME=value".to_string(),
            "EMPTY=".to_string(),
            "WITH_EQUALS=a=b=c".to_string(),
            "_PRIVATE_1=test".to_string(),
        ];
        assert!(validate_service_config(&config).is_ok());
    }

    #[test]
    fn rejects_invalid_environment_entries() {
        for entry in ["=value", "NAME", "BAD-NAME=value", "9NAME=value", ""] {
            let mut config = service();
            config.execution.environment = vec![entry.to_string()];
            let error = validate_service_config(&config).unwrap_err().to_string();
            assert!(
                error.contains(entry) || error.contains("missing '='"),
                "{error}"
            );
        }
    }

    #[test]
    fn rejects_duplicates_in_each_relationship_list() {
        let cases = [
            (
                "requires",
                vec!["database".to_string(), "database".to_string()],
            ),
            ("wants", vec!["network".to_string(), "network".to_string()]),
            ("after", vec!["cache".to_string(), "cache".to_string()]),
            ("before", vec!["logger".to_string(), "logger".to_string()]),
            (
                "on_failure",
                vec!["notify".to_string(), "notify".to_string()],
            ),
        ];

        for (relationship, names) in cases {
            let mut config = service();
            match relationship {
                "requires" => config.startup.requires = names,
                "wants" => config.startup.wants = names,
                "after" => config.startup.after = names,
                "before" => config.startup.before = names,
                "on_failure" => config.supervision.on_failure = names,
                _ => unreachable!(),
            }
            let error = validate_service_config(&config).unwrap_err().to_string();
            assert!(
                error.contains("duplicate") && error.contains(relationship),
                "{error}"
            );
        }
    }

    #[test]
    fn allows_same_name_in_different_relationship_lists() {
        let mut config = service();
        config.startup.requires = vec!["database".to_string()];
        config.startup.wants = vec!["database".to_string()];
        config.startup.after = vec!["database".to_string()];
        config.startup.before = vec!["database".to_string()];
        config.supervision.on_failure = vec!["database".to_string()];
        assert!(validate_service_config(&config).is_ok());
    }

    #[test]
    fn rejects_self_references_in_each_relationship_list() {
        let cases = ["requires", "wants", "after", "before", "on_failure"];
        for relationship in cases {
            let mut config = service();
            match relationship {
                "requires" => config.startup.requires = vec!["example".to_string()],
                "wants" => config.startup.wants = vec!["example".to_string()],
                "after" => config.startup.after = vec!["example".to_string()],
                "before" => config.startup.before = vec!["example".to_string()],
                "on_failure" => config.supervision.on_failure = vec!["example".to_string()],
                _ => unreachable!(),
            }
            let error = validate_service_config(&config).unwrap_err().to_string();
            assert!(
                error.contains("self-reference") && error.contains(relationship),
                "{error}"
            );
        }
    }

    #[test]
    fn accepts_normal_references() {
        let mut config = service();
        config.startup.requires = vec!["database".to_string()];
        config.startup.wants = vec!["network".to_string()];
        config.startup.after = vec!["cache".to_string()];
        config.startup.before = vec!["logger".to_string()];
        config.supervision.on_failure = vec!["notify".to_string()];
        assert!(validate_service_config(&config).is_ok());
    }

    #[test]
    fn validates_restart_configuration() {
        let mut config = service();
        assert!(validate_service_config(&config).is_ok());

        config.supervision.restart = Some(RestartPolicy::Always);
        config.supervision.restart_delay = Some(Duration::from_secs(1));
        config.supervision.restart_limit = Some(3);
        assert!(validate_service_config(&config).is_ok());

        config.supervision.restart = None;
        config.supervision.restart_delay = Some(Duration::from_secs(1));
        config.supervision.restart_limit = None;
        assert!(
            validate_service_config(&config)
                .unwrap_err()
                .to_string()
                .contains("restart_delay")
        );

        config.supervision.restart_delay = None;
        config.supervision.restart_limit = Some(3);
        assert!(
            validate_service_config(&config)
                .unwrap_err()
                .to_string()
                .contains("restart_limit")
        );

        config.supervision.restart_limit = Some(0);
        assert!(
            validate_service_config(&config)
                .unwrap_err()
                .to_string()
                .contains("restart_limit")
        );

        config.supervision.restart = Some(RestartPolicy::OnFailure);
        config.supervision.restart_limit = Some(0);
        assert!(validate_service_config(&config).is_ok());
    }
}
