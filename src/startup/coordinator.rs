use std::error::Error;
use std::fmt;
use std::path::Path;

use crate::config::loader::load_service_configs;
use crate::config::{ConfigError, ServiceConfig, ServiceType};
use crate::process;
use crate::startup_graph::{StartupGraph, StartupGraphError};

#[derive(Debug)]
pub(crate) enum StartupCoordinatorError {
    ConfigurationLoading(ConfigError),
    GraphConstruction(StartupGraphError),
    StartupOrderCalculation(StartupGraphError),
    UnsupportedServiceType {
        service: String,
    },
    ProcessSpawn {
        service: String,
        error: std::io::Error,
    },
}

impl fmt::Display for StartupCoordinatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigurationLoading(error) => {
                write!(formatter, "failed to load service configurations: {error}")
            }
            Self::GraphConstruction(error) => {
                write!(formatter, "failed to construct startup graph: {error}")
            }
            Self::StartupOrderCalculation(error) => {
                write!(formatter, "failed to calculate startup order: {error}")
            }
            Self::UnsupportedServiceType { service } => {
                write!(
                    formatter,
                    "service '{service}' uses unsupported Type=notify"
                )
            }
            Self::ProcessSpawn { service, error } => {
                write!(formatter, "failed to start service '{service}': {error}")
            }
        }
    }
}

impl Error for StartupCoordinatorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfigurationLoading(error) => Some(error),
            Self::GraphConstruction(error) | Self::StartupOrderCalculation(error) => Some(error),
            Self::ProcessSpawn { error, .. } => Some(error),
            Self::UnsupportedServiceType { .. } => None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StartupCoordinator {
    configurations: Vec<ServiceConfig>,
    graph: StartupGraph,
    startup_order: Vec<usize>,
}

#[allow(dead_code)]
impl StartupCoordinator {
    pub(crate) fn new(directory: &Path) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_directory(directory)
    }

    pub(crate) fn prepare_from_directory(
        directory: &Path,
    ) -> Result<Self, StartupCoordinatorError> {
        let configurations = load_service_configs(directory)
            .map_err(StartupCoordinatorError::ConfigurationLoading)?;
        Self::prepare_from_configs(&configurations)
    }

    pub(crate) fn prepare(
        configurations: &[ServiceConfig],
    ) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_configs(configurations)
    }

    pub(crate) fn prepare_from_configs(
        configurations: &[ServiceConfig],
    ) -> Result<Self, StartupCoordinatorError> {
        let graph = StartupGraph::new(configurations)
            .map_err(StartupCoordinatorError::GraphConstruction)?;
        let startup_order = graph
            .startup_order()
            .map_err(StartupCoordinatorError::StartupOrderCalculation)?;

        Ok(Self {
            configurations: configurations.to_vec(),
            graph,
            startup_order,
        })
    }

    pub(crate) fn graph(&self) -> &StartupGraph {
        &self.graph
    }

    pub(crate) fn startup_order(&self) -> &[usize] {
        &self.startup_order
    }

    pub(crate) fn configurations(&self) -> &[ServiceConfig] {
        &self.configurations
    }

    pub(crate) fn start_services(
        &self,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError> {
        let mut registry = process::initialize_pending_services(&self.configurations);

        for &config_index in &self.startup_order {
            let service = &self.configurations[config_index];

            if service.supervision.service_type != ServiceType::Simple {
                return Err(StartupCoordinatorError::UnsupportedServiceType {
                    service: service.name.clone(),
                });
            }

            match process::start_service(service, &mut registry) {
                Ok(pid) => println!("Starting {} with PID {}", service.name, pid),
                Err(error) => {
                    return Err(StartupCoordinatorError::ProcessSpawn {
                        service: service.name.clone(),
                        error,
                    });
                }
            }
        }

        Ok(registry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExecutionConfig, StartupConfig, SupervisionConfig};
    use crate::config::{RestartPolicy, ServiceType};
    use std::fs;
    use std::path::PathBuf;

    fn service(name: &str, startup: StartupConfig) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            execution: ExecutionConfig {
                program: "/bin/true".to_string(),
                args: vec![],
                working_directory: None,
                environment: vec![],
                environment_file: vec![],
            },
            startup,
            supervision: SupervisionConfig {
                service_type: ServiceType::Simple,
                restart: Some(RestartPolicy::Always),
                restart_delay: None,
                restart_limit: None,
                on_failure: vec![],
            },
        }
    }

    fn startup(after: &[&str], before: &[&str]) -> StartupConfig {
        StartupConfig {
            requires: vec![],
            wants: vec![],
            after: after.iter().map(|name| (*name).to_string()).collect(),
            before: before.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    fn temp_directory(contents: Option<(String, Vec<u8>)>) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("buginit-coordinator-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();

        if let Some((name, bytes)) = contents {
            fs::write(path.join(name), bytes).unwrap();
        }

        path
    }

    #[test]
    fn prepares_multiple_services_and_preserves_config_indices() {
        let configurations = vec![
            service("api", startup(&["database"], &[])),
            service("database", startup(&[], &[])),
            service("cache", startup(&[], &[])),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert_eq!(coordinator.configurations().len(), 3);
        assert_eq!(coordinator.graph().nodes.len(), 3);

        let order = coordinator.startup_order();
        assert_eq!(order.len(), 3);
        assert_eq!(coordinator.configurations()[order[0]].name, "cache");
        assert_eq!(coordinator.configurations()[order[1]].name, "database");
        assert_eq!(coordinator.configurations()[order[2]].name, "api");

        for (index, node) in coordinator.graph().nodes.iter().enumerate() {
            assert_eq!(node.name, coordinator.configurations()[index].name);
        }
    }

    #[test]
    fn propagates_configuration_loading_errors() {
        let directory =
            temp_directory(Some(("broken.service".to_string(), vec![0xff, 0xfe, 0xfd])));

        let error = StartupCoordinator::prepare_from_directory(&directory).unwrap_err();

        let _ = fs::remove_dir_all(directory);
        assert!(matches!(
            error,
            StartupCoordinatorError::ConfigurationLoading(ConfigError::Io(_))
        ));
    }

    #[test]
    fn propagates_graph_construction_errors() {
        let configurations = vec![service("api", startup(&["missing"], &[]))];

        let error = StartupCoordinator::prepare(&configurations).unwrap_err();

        assert!(matches!(
            error,
            StartupCoordinatorError::GraphConstruction(StartupGraphError::MissingReference { .. })
        ));
    }

    #[test]
    fn propagates_cycle_detection_errors() {
        let configurations = vec![
            service("alpha", startup(&["beta"], &[])),
            service("beta", startup(&["alpha"], &[])),
        ];

        let error = StartupCoordinator::prepare(&configurations).unwrap_err();

        assert!(matches!(
            error,
            StartupCoordinatorError::StartupOrderCalculation(StartupGraphError::OrderingCycle(_))
        ));
    }

    #[test]
    fn public_directory_preparation_path_loads_valid_services() {
        let directory = temp_directory(Some((
            "database.service".to_string(),
            b"[Service]\nExecStart=/bin/database\n".to_vec(),
        )));

        let coordinator = StartupCoordinator::new(&directory).unwrap();

        let _ = fs::remove_dir_all(directory);
        assert_eq!(coordinator.configurations().len(), 1);
        assert_eq!(coordinator.configurations()[0].name, "database");
        assert_eq!(coordinator.startup_order(), &[0]);
    }
}
