use std::collections::HashSet;

use crate::config::ServiceConfig;

pub(crate) fn validate_service_config(config: &ServiceConfig) -> Result<(), String> {
    for entry in &config.execution.environment {
        let (name, _value) = entry
            .split_once('=')
            .ok_or_else(|| format!("invalid environment entry '{entry}': missing '=' separator"))?;

        if name.is_empty() {
            return Err(format!(
                "invalid environment entry '{entry}': variable name is empty"
            ));
        }

        let valid_name = name
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
            && name
                .bytes()
                .all(|character| character.is_ascii_alphanumeric() || character == b'_');
        if !valid_name {
            return Err(format!(
                "invalid environment entry '{entry}': invalid variable name '{name}'"
            ));
        }
    }

    validate_relationship(config, "requires", &config.startup.requires)?;
    validate_relationship(config, "wants", &config.startup.wants)?;
    validate_relationship(config, "after", &config.startup.after)?;
    validate_relationship(config, "before", &config.startup.before)?;
    validate_relationship(config, "on_failure", &config.supervision.on_failure)?;

    validate_contradictory_ordering(config)?;

    if config.supervision.restart.is_none() {
        if config.supervision.restart_delay.is_some() {
            return Err(format!(
                "service '{}' specifies restart_delay but has no restart policy",
                config.name
            ));
        }
        if config.supervision.restart_limit.is_some() {
            return Err(format!(
                "service '{}' specifies restart_limit but has no restart policy",
                config.name
            ));
        }
    }

    Ok(())
}

fn validate_relationship(
    config: &ServiceConfig,
    relationship: &str,
    references: &[String],
) -> Result<(), String> {
    let mut seen = HashSet::new();

    for referenced_name in references {
        if !seen.insert(referenced_name.as_str()) {
            return Err(format!(
                "duplicate service name '{referenced_name}' in {relationship} relationship list"
            ));
        }

        if referenced_name == &config.name {
            return Err(format!(
                "service '{}' contains a self-reference in {relationship}",
                config.name
            ));
        }
    }

    Ok(())
}

fn validate_contradictory_ordering(config: &ServiceConfig) -> Result<(), String> {
    let after = config.startup.after.iter().collect::<HashSet<_>>();

    if let Some(referenced_name) = config
        .startup
        .before
        .iter()
        .find(|referenced_name| after.contains(*referenced_name))
    {
        return Err(format!(
            "service '{}' contains contradictory ordering: '{}' is listed in both After and Before",
            config.name, referenced_name
        ));
    }

    Ok(())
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
                start_limit: None,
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

    #[test]
    fn rejects_contradictory_ordering() {
        let mut config = service();
        config.startup.after = vec!["database".to_string()];
        config.startup.before = vec!["database".to_string()];
        let error = validate_service_config(&config).unwrap_err().to_string();
        assert!(error.contains("contains contradictory ordering"), "{error}");
    }

    #[test]
    fn rejects_service_in_both_after_and_before() {
        let mut config = service();
        config.startup.after = vec!["base".to_string(), "cache".to_string()];
        config.startup.before = vec!["logger".to_string(), "base".to_string()];

        let error = validate_service_config(&config).unwrap_err();

        assert!(error.contains("contradictory ordering"));
        assert!(error.contains("base"));
        assert!(error.contains("After"));
        assert!(error.contains("Before"));
    }

    #[test]
    fn accepts_after_only() {
        let mut config = service();
        config.startup.after = vec!["base".to_string()];
        assert!(validate_service_config(&config).is_ok());
    }

    #[test]
    fn accepts_before_only() {
        let mut config = service();
        config.startup.before = vec!["base".to_string()];
        assert!(validate_service_config(&config).is_ok());
    }

    #[test]
    fn accepts_different_after_and_before_services() {
        let mut config = service();
        config.startup.after = vec!["base".to_string(), "cache".to_string()];
        config.startup.before = vec!["logger".to_string(), "metrics".to_string()];
        assert!(validate_service_config(&config).is_ok());
    }
}
