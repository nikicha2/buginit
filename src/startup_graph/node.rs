use crate::config::{ServiceConfig, StartupConfig};

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StartupNode {
    pub name: String,
    pub config: StartupConfig,
}

impl From<&ServiceConfig> for StartupNode {
    fn from(service: &ServiceConfig) -> Self {
        Self {
            name: service.name.clone(),
            config: service.startup.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{ExecutionConfig, ServiceType, StartupConfig, SupervisionConfig};

    use super::*;

    #[test]
    fn converts_service_config_to_startup_node_without_modifying_source() {
        let service = ServiceConfig {
            name: "api".to_string(),
            execution: ExecutionConfig {
                program: "/bin/api".to_string(),
                args: vec![],
                working_directory: None,
                environment: vec![],
                environment_file: vec![],
            },
            startup: StartupConfig {
                requires: vec!["database".to_string(), "cache".to_string()],
                wants: vec!["network".to_string()],
                after: vec!["storage".to_string()],
                before: vec!["metrics".to_string()],
            },
            supervision: SupervisionConfig {
                service_type: ServiceType::Simple,
                restart: None,
                restart_delay: None,
                restart_limit: None,
                start_limit: None,
                on_failure: vec![],
            },
        };
        let original = service.clone();

        let mut node = StartupNode::from(&service);

        assert_eq!(node.name, "api");
        assert_eq!(
            node.config.requires,
            vec!["database".to_string(), "cache".to_string()]
        );
        assert_eq!(node.config.wants, vec!["network".to_string()]);
        assert_eq!(node.config.after, vec!["storage".to_string()]);
        assert_eq!(node.config.before, vec!["metrics".to_string()]);
        assert_eq!(service, original);

        node.name.push_str("-mutated");
        node.config.requires.push("mutated".to_string());
        node.config.wants.push("mutated".to_string());
        node.config.after.push("mutated".to_string());
        node.config.before.push("mutated".to_string());

        assert_eq!(service, original);
    }
}
