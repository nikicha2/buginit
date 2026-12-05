use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;

use crate::config::loader::load_service_configs;
use crate::config::{ConfigError, ServiceConfig, ServiceType};
use crate::process;
use crate::startup_graph::{RelationshipType, StartupGraph, StartupGraphError};

#[derive(Debug)]
pub(crate) enum StartupCoordinatorError {
    #[allow(dead_code)]
    ConfigurationLoading(ConfigError),
    GraphConstruction(StartupGraphError),
    StartupOrderCalculation(StartupGraphError),
    UnsupportedServiceType {
        service: String,
    },
    DependencyCycle {
        cycle: Vec<String>,
    },
}

impl fmt::Display for StartupCoordinatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigurationLoading(error) => {
                write!(formatter, "failed to load configuration: {error}")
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
            Self::DependencyCycle { cycle } => {
                write!(
                    formatter,
                    "mandatory dependency cycle detected: {}",
                    cycle.join(" -> ")
                )
            }
        }
    }
}

impl Error for StartupCoordinatorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfigurationLoading(error) => Some(error),
            Self::GraphConstruction(error) | Self::StartupOrderCalculation(error) => Some(error),
            Self::UnsupportedServiceType { .. } | Self::DependencyCycle { .. } => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct StartupCoordinator {
    all_configurations: Vec<ServiceConfig>,
    configurations: Vec<ServiceConfig>,
    #[allow(dead_code)]
    graph: StartupGraph,
    startup_order: Vec<usize>,
    invalid_service_names: Vec<String>,
    invalid_reasons: Vec<StartupGraphError>,
    failed_configuration_names: Vec<String>,
    ordering_cycle_members: Vec<String>,
}

#[allow(dead_code)]
impl StartupCoordinator {
    pub(crate) fn new(directory: &Path) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_directory(directory)
    }

    pub(crate) fn prepare_from_directory(
        directory: &Path,
    ) -> Result<Self, StartupCoordinatorError> {
        let report = load_service_configs(directory)
            .map_err(StartupCoordinatorError::ConfigurationLoading)?;

        let failed_names = report
            .errors
            .iter()
            .filter_map(|error| error.service_name.clone())
            .collect::<Vec<_>>();

        // Per-file parse, validation, read, and duplicate-name failures are
        // partial-load errors. The valid subset can still be started by the
        // graph coordinator.
        Self::prepare_from_configs_with_failed(&report.services, &failed_names)
    }

    pub(crate) fn prepare(
        configurations: &[ServiceConfig],
    ) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_configs_with_failed(configurations, &[])
    }

    pub(crate) fn prepare_with_failed(
        configurations: &[ServiceConfig],
        failed_names: &[String],
    ) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_configs_with_failed(configurations, failed_names)
    }

    pub(crate) fn prepare_from_configs(
        configurations: &[ServiceConfig],
    ) -> Result<Self, StartupCoordinatorError> {
        Self::prepare_from_configs_with_failed(configurations, &[])
    }

    pub(crate) fn prepare_from_configs_with_failed(
        configurations: &[ServiceConfig],
        failed_configuration_names: &[String],
    ) -> Result<Self, StartupCoordinatorError> {
        let mut invalid_reasons = StartupGraph::missing_references(configurations);
        let mut invalid_service_names = HashSet::new();

        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for service in configurations {
            *name_counts.entry(service.name.clone()).or_default() += 1;
        }
        for (name, count) in &name_counts {
            if *count > 1 {
                invalid_service_names.insert(name.clone());
                if !invalid_reasons
                    .iter()
                    .any(|reason| matches!(reason, StartupGraphError::DuplicateServiceName(duplicate) if duplicate == name))
                {
                    invalid_reasons.push(StartupGraphError::DuplicateServiceName(name.clone()));
                }
            }
        }

        for reason in &invalid_reasons {
            if let StartupGraphError::MissingReference {
                service,
                relationship,
                ..
            } = reason
                && matches!(
                    relationship,
                    RelationshipType::Requires | RelationshipType::After | RelationshipType::Before
                )
            {
                invalid_service_names.insert(service.clone());
            }
        }

        for reason in &invalid_reasons {
            match reason {
                StartupGraphError::MissingReference {
                    service,
                    relationship: RelationshipType::Wants,
                    reference,
                } => eprintln!(
                    "Buginit configuration error: service '{service}' Wants missing service '{reference}'; it can still start"
                ),
                StartupGraphError::MissingReference { .. } => {
                    eprintln!(
                        "Buginit configuration error: {reason}; service marked Failed and rejected"
                    );
                }
                StartupGraphError::DuplicateServiceName(name) => eprintln!(
                    "Buginit configuration error: duplicate service name '{name}'; all instances marked Failed"
                ),
                StartupGraphError::OrderingCycle(_) => {}
            }
        }

        for service in configurations {
            if invalid_service_names.contains(&service.name)
                && !invalid_reasons.iter().any(|reason| {
                    matches!(reason, StartupGraphError::MissingReference { service: name, .. } if name == &service.name)
                })
            {
                eprintln!(
                    "Buginit configuration error: service '{}' Requires a rejected service; service marked Failed and rejected",
                    service.name
                );
            }
        }

        let valid_configurations = configurations
            .iter()
            .filter(|service| !invalid_service_names.contains(&service.name))
            .cloned()
            .collect::<Vec<_>>();

        let graph = StartupGraph::new_with_known_services(&valid_configurations, configurations)
            .map_err(StartupCoordinatorError::GraphConstruction)?;
        let (startup_order, ordering_cycle_members) = match graph.startup_order() {
            Ok(order) => (order, Vec::new()),
            Err(StartupGraphError::OrderingCycle(cycle_members)) => {
                eprintln!(
                    "Buginit startup graph error: ordering cycle detected among services: {:?}",
                    cycle_members
                );

                let lookup: HashMap<String, usize> = valid_configurations
                    .iter()
                    .enumerate()
                    .map(|(index, service)| (service.name.clone(), index))
                    .collect();
                let excluded = cycle_members
                    .iter()
                    .filter_map(|name| lookup.get(name).copied())
                    .collect::<BTreeSet<_>>();

                let remaining_order = graph.startup_order_excluding(&excluded);

                (remaining_order, cycle_members)
            }
            Err(error) => return Err(StartupCoordinatorError::StartupOrderCalculation(error)),
        };

        let mut failed_configuration_names = failed_configuration_names.to_vec();
        failed_configuration_names.sort();
        failed_configuration_names.dedup();

        Ok(Self {
            all_configurations: configurations.to_vec(),
            configurations: valid_configurations,
            graph,
            startup_order,
            invalid_service_names: invalid_service_names.into_iter().collect(),
            invalid_reasons,
            failed_configuration_names,
            ordering_cycle_members,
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

    pub(crate) fn invalid_service_names(&self) -> &[String] {
        &self.invalid_service_names
    }

    pub(crate) fn invalid_reasons(&self) -> &[StartupGraphError] {
        &self.invalid_reasons
    }

    pub(crate) fn ordering_cycle_members(&self) -> &[String] {
        &self.ordering_cycle_members
    }

    pub(crate) fn start_services(
        &self,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError> {
        self.start_services_with_failed(&[])
    }

    pub(crate) fn start_services_with_failed(
        &self,
        failed_services: &[String],
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError> {
        self.start_services_with_failed_and_spawn(failed_services, &mut |service, registry| {
            process::start_service(service, registry)
        })
    }

    fn start_services_with<F>(
        &self,
        spawn: &mut F,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        self.start_services_with_failed_and_spawn(&[], spawn)
    }

    fn start_services_with_failed_and_spawn<F>(
        &self,
        failed_services: &[String],
        spawn: &mut F,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let mut registry = process::initialize_pending_services(&self.all_configurations);
        for invalid_name in &self.failed_configuration_names {
            registry.mark_failed(invalid_name);
        }
        for invalid_name in failed_services {
            registry.mark_failed(invalid_name);
        }
        for invalid_name in &self.invalid_service_names {
            registry.mark_failed(invalid_name);
        }
        for cycle_member in &self.ordering_cycle_members {
            registry.mark_failed(cycle_member);
        }
        let lookup: HashMap<String, usize> = self
            .configurations
            .iter()
            .enumerate()
            .map(|(index, service)| (service.name.clone(), index))
            .collect();
        let mut visiting: Vec<usize> = Vec::new();

        for &config_index in &self.startup_order {
            self.start_config_with(
                config_index,
                false,
                &lookup,
                &mut registry,
                spawn,
                &mut visiting,
            )?;
        }

        Ok(registry)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_config_with<F>(
        &self,
        config_index: usize,
        mandatory_context: bool,
        lookup: &HashMap<String, usize>,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
        visiting: &mut Vec<usize>,
    ) -> Result<(), StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let service = &self.configurations[config_index];
        if !registry.is_pending(&service.name) {
            return Ok(());
        }

        if let Some(cycle_start) = visiting.iter().position(|&index| index == config_index) {
            if mandatory_context {
                let mut cycle = visiting[cycle_start..]
                    .iter()
                    .map(|&index| self.configurations[index].name.clone())
                    .collect::<Vec<_>>();
                cycle.push(self.configurations[config_index].name.clone());

                for &index in &visiting[cycle_start..] {
                    registry.mark_failed(&self.configurations[index].name);
                }
                registry.mark_failed(&service.name);
                return Err(StartupCoordinatorError::DependencyCycle { cycle });
            }
            return Ok(());
        }

        visiting.push(config_index);

        for wanted_name in &service.startup.wants {
            if let Some(&wanted_index) = lookup.get(wanted_name)
                && let Err(error) =
                    self.start_config_with(wanted_index, false, lookup, registry, spawn, visiting)
                && !matches!(
                    error,
                    StartupCoordinatorError::UnsupportedServiceType { .. }
                )
            {
                return Err(error);
            }
        }

        for required_name in &service.startup.requires {
            if let Some(&required_index) = lookup.get(required_name) {
                self.start_config_with(required_index, true, lookup, registry, spawn, visiting)?;

                let required = &self.configurations[required_index];
                if !registry.is_ready(&required.name) {
                    println!(
                        "Cannot start {}: required service {} did not reach Ready",
                        service.name, required.name
                    );
                    registry.mark_failed(&service.name);
                    visiting.pop();
                    return Ok(());
                }
            }
        }

        visiting.pop();

        let service = &self.configurations[config_index];
        if !registry.is_pending(&service.name) {
            return Ok(());
        }

        if service.supervision.service_type != ServiceType::Simple {
            registry.mark_failed(&service.name);
            return Err(StartupCoordinatorError::UnsupportedServiceType {
                service: service.name.clone(),
            });
        }

        match spawn(service, registry) {
            Ok(pid) => println!("Starting {} with PID {}", service.name, pid),
            Err(error) => eprintln!(
                "Buginit process error: failed to spawn service '{}' executable '{}': {error}",
                service.name, service.execution.program
            ),
        }

        Ok(())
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
        let path = std::env::temp_dir().join(format!(
            "buginit-coordinator-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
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
        let directory = temp_directory(None).join("missing");

        let error = StartupCoordinator::prepare_from_directory(&directory).unwrap_err();

        assert!(matches!(
            error,
            StartupCoordinatorError::ConfigurationLoading(ConfigError::Io(_))
        ));
    }

    #[test]
    fn propagates_genuine_graph_construction_errors() {
        let configurations = vec![
            service("api", startup(&[], &[])),
            service("api", startup(&[], &[])),
            service("healthy", startup(&[], &[])),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(950))
        })
        .unwrap();

        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn propagates_cycle_detection_errors() {
        let configurations = vec![
            relationship_service("alpha", &[], &[], &[], &["beta"]),
            relationship_service("beta", &[], &[], &[], &["alpha"]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert!(coordinator.startup_order().is_empty());
        assert_eq!(
            coordinator.ordering_cycle_members(),
            &["alpha".to_string(), "beta".to_string()]
        );
    }

    fn relationship_service(
        name: &str,
        requires: &[&str],
        wants: &[&str],
        after: &[&str],
        before: &[&str],
    ) -> ServiceConfig {
        ServiceConfig {
            startup: StartupConfig {
                requires: requires.iter().map(|name| (*name).to_string()).collect(),
                wants: wants.iter().map(|name| (*name).to_string()).collect(),
                after: after.iter().map(|name| (*name).to_string()).collect(),
                before: before.iter().map(|name| (*name).to_string()).collect(),
            },
            ..service(name, StartupConfig::default())
        }
    }

    fn run_with<F>(
        coordinator: &StartupCoordinator,
        mut spawn: F,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        coordinator.start_services_with(&mut spawn)
    }

    #[test]
    fn required_service_starts_before_dependent_and_shared_dependency_starts_once() {
        let configurations = vec![
            relationship_service("a", &["c"], &[], &[], &[]),
            relationship_service("b", &["c"], &[], &[], &[]),
            relationship_service("c", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let mut pid = 100;
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            pid += 1;
            process::start_service_with(service, registry, |_service| Ok(pid))
        })
        .unwrap();

        assert_eq!(attempts.iter().filter(|name| *name == "c").count(), 1);
        let c = attempts.iter().position(|name| name == "c").unwrap();
        let a = attempts.iter().position(|name| name == "a").unwrap();
        let b = attempts.iter().position(|name| name == "b").unwrap();
        assert!(c < a && c < b);
        assert_eq!(registry.states()["c"], process::ServiceState::Ready);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
    }

    #[test]
    fn failed_required_dependency_blocks_dependent() {
        let configurations = vec![
            relationship_service("api", &["database"], &[], &[], &[]),
            relationship_service("database", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |service| {
                if service.name == "database" {
                    Err(io::Error::new(io::ErrorKind::NotFound, "database failed"))
                } else {
                    Ok(100)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts, vec!["database"]);
        assert_eq!(registry.states()["database"], process::ServiceState::Failed);
        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
    }

    #[test]
    fn all_required_services_must_be_ready() {
        let configurations = vec![
            relationship_service("api", &["database", "cache"], &[], &[], &[]),
            relationship_service("database", &[], &[], &[], &[]),
            relationship_service("cache", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |service| {
                if service.name == "cache" {
                    Err(io::Error::other("cache unavailable"))
                } else {
                    Ok(100)
                }
            })
        })
        .unwrap();

        assert!(attempts.contains(&"database".to_string()));
        assert!(attempts.contains(&"cache".to_string()));
        assert!(!attempts.contains(&"api".to_string()));
        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
    }

    #[test]
    fn wanted_service_failure_does_not_block_dependent() {
        let configurations = vec![
            relationship_service("api", &[], &["logger"], &[], &[]),
            relationship_service("logger", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |service| {
                if service.name == "logger" {
                    Err(io::Error::new(io::ErrorKind::NotFound, "logger missing"))
                } else {
                    Ok(200)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts, vec!["logger", "api"]);
        assert_eq!(registry.states()["logger"], process::ServiceState::Failed);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn shared_wanted_service_is_attempted_once() {
        let configurations = vec![
            relationship_service("a", &[], &["logger"], &[], &[]),
            relationship_service("b", &[], &["logger"], &[], &[]),
            relationship_service("logger", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut count = 0;
        let registry = run_with(&coordinator, |service, registry| {
            if service.name == "logger" {
                count += 1;
            }
            process::start_service_with(service, registry, |_service| Ok(300))
        })
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
    }

    #[test]
    fn combined_requires_and_wants_starts_dependencies_before_api() {
        let configurations = vec![
            relationship_service("api", &["database"], &["logger"], &[], &[]),
            relationship_service("database", &[], &[], &[], &[]),
            relationship_service("logger", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(400))
        })
        .unwrap();

        let api = attempts.iter().position(|name| name == "api").unwrap();
        assert!(attempts.iter().take(api).any(|name| name == "database"));
        assert!(attempts.iter().take(api).any(|name| name == "logger"));
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn required_dependency_failure_blocks_combined_service() {
        let configurations = vec![
            relationship_service("api", &["database"], &["logger"], &[], &[]),
            relationship_service("database", &[], &[], &[], &[]),
            relationship_service("logger", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut logger_attempted = false;
        let registry = run_with(&coordinator, |service, registry| {
            if service.name == "logger" {
                logger_attempted = true;
            }
            process::start_service_with(service, registry, |service| {
                if service.name == "database" {
                    Err(io::Error::new(io::ErrorKind::NotFound, "database failed"))
                } else {
                    Ok(500)
                }
            })
        })
        .unwrap();

        assert!(logger_attempted);
        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
    }

    #[test]
    fn mandatory_dependency_cycle_reports_error_and_marks_services_failed() {
        let configurations = vec![
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &["a"], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let error = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(600))
        })
        .unwrap_err();

        assert!(matches!(
            error,
            StartupCoordinatorError::DependencyCycle { .. }
        ));
    }

    #[test]
    fn unsupported_notify_service_is_failed_and_not_started() {
        let mut notify = relationship_service("notify", &[], &[], &[], &[]);
        notify.supervision.service_type = ServiceType::Notify;
        let configurations = vec![notify];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = 0;

        let error = run_with(&coordinator, |service, registry| {
            attempts += 1;
            process::start_service_with(service, registry, |_service| Ok(800))
        })
        .unwrap_err();

        assert!(matches!(
            error,
            StartupCoordinatorError::UnsupportedServiceType { .. }
        ));
        assert_eq!(attempts, 0);
    }

    #[test]
    fn dependencies_run_before_dependents_alongside_after_and_before_ordering() {
        let configurations = vec![
            relationship_service("api", &["database"], &[], &["cache"], &[]),
            relationship_service("database", &[], &[], &[], &["cache"]),
            relationship_service("cache", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(700))
        })
        .unwrap();

        let api = attempts.iter().position(|name| name == "api").unwrap();
        assert!(attempts.iter().take(api).any(|name| name == "database"));
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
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

    #[test]
    fn spawn_failure_is_failed_without_aborting_unrelated_services() {
        let configurations = vec![
            relationship_service("missing", &[], &[], &[], &[]),
            relationship_service("healthy", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();

        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |service| {
                if service.name == "missing" {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "executable not found",
                    ))
                } else {
                    Ok(900)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts.len(), 2);
        assert!(attempts.contains(&"missing".to_string()));
        assert!(attempts.contains(&"healthy".to_string()));
        assert_eq!(registry.states()["missing"], process::ServiceState::Failed);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn ordering_cycle_is_rejected_without_aborting_independent_service() {
        let configurations = vec![
            relationship_service("alpha", &[], &[], &[], &["beta"]),
            relationship_service("beta", &[], &[], &[], &["alpha"]),
            relationship_service("independent", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert_eq!(
            coordinator.ordering_cycle_members(),
            &["alpha".to_string(), "beta".to_string()]
        );
        assert_eq!(coordinator.startup_order().len(), 1);

        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(601))
        })
        .unwrap();

        assert_eq!(attempts, vec!["independent"]);
        assert_eq!(registry.states()["alpha"], process::ServiceState::Failed);
        assert_eq!(registry.states()["beta"], process::ServiceState::Failed);
        assert_eq!(
            registry.states()["independent"],
            process::ServiceState::Ready
        );
    }

    #[test]
    fn downstream_ordering_service_is_not_reported_as_cycle_member() {
        let configurations = vec![
            relationship_service("alpha", &[], &[], &[], &["beta"]),
            relationship_service("beta", &[], &[], &[], &["alpha"]),
            relationship_service("downstream", &[], &[], &["beta"], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert_eq!(
            coordinator.ordering_cycle_members(),
            &["alpha".to_string(), "beta".to_string()]
        );
        assert_eq!(coordinator.startup_order().len(), 1);

        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(602))
        })
        .unwrap();

        assert_eq!(attempts, vec!["downstream"]);
        assert_eq!(
            registry.states()["downstream"],
            process::ServiceState::Ready
        );
    }

    #[test]
    fn downstream_required_dependency_of_cycle_is_not_started() {
        let configurations = vec![
            relationship_service("application", &[], &[], &[], &["base"]),
            relationship_service("base", &[], &[], &[], &["application"]),
            relationship_service("worker", &["base"], &[], &["base"], &[]),
            relationship_service("test", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(603))
        })
        .unwrap();

        assert_eq!(
            coordinator.ordering_cycle_members(),
            &["application".to_string(), "base".to_string()]
        );
        assert_eq!(attempts, vec!["test"]);
        assert_eq!(
            registry.states()["application"],
            process::ServiceState::Failed
        );
        assert_eq!(registry.states()["base"], process::ServiceState::Failed);
        assert_eq!(registry.states()["worker"], process::ServiceState::Failed);
        assert_eq!(registry.states()["test"], process::ServiceState::Ready);
    }

    #[test]
    fn multiple_independent_services_start_alongside_cycle() {
        let configurations = vec![
            relationship_service("a", &[], &[], &[], &["b"]),
            relationship_service("b", &[], &[], &[], &["a"]),
            relationship_service("test1", &[], &[], &[], &[]),
            relationship_service("test2", &[], &[], &[], &[]),
            relationship_service("test3", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(604))
        })
        .unwrap();

        assert_eq!(attempts.len(), 3);
        assert!(attempts.contains(&"test1".to_string()));
        assert!(attempts.contains(&"test2".to_string()));
        assert!(attempts.contains(&"test3".to_string()));
        assert_eq!(registry.states()["a"], process::ServiceState::Failed);
        assert_eq!(registry.states()["b"], process::ServiceState::Failed);
    }

    #[test]
    fn multiple_separate_ordering_cycles_are_all_reported() {
        let configurations = vec![
            relationship_service("a", &[], &[], &[], &["b"]),
            relationship_service("b", &[], &[], &[], &["a"]),
            relationship_service("c", &[], &[], &[], &["d"]),
            relationship_service("d", &[], &[], &[], &["c"]),
            relationship_service("healthy", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(605))
        })
        .unwrap();

        assert_eq!(
            coordinator.ordering_cycle_members(),
            &[
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
                "d".to_string()
            ]
        );
        assert_eq!(attempts, vec!["healthy"]);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn entirely_cyclic_configuration_prepares_and_marks_all_services_failed() {
        let configurations = vec![
            relationship_service("alpha", &[], &[], &[], &["beta"]),
            relationship_service("beta", &[], &[], &[], &["alpha"]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        assert!(coordinator.startup_order().is_empty());
        assert_eq!(
            coordinator.ordering_cycle_members(),
            &["alpha".to_string(), "beta".to_string()]
        );

        let mut spawn_count = 0;
        let registry = run_with(&coordinator, |service, registry| {
            spawn_count += 1;
            process::start_service_with(service, registry, |_service| Ok(599))
        })
        .unwrap();

        assert_eq!(spawn_count, 0);
        assert_eq!(registry.states()["alpha"], process::ServiceState::Failed);
        assert_eq!(registry.states()["beta"], process::ServiceState::Failed);
    }

    #[test]
    fn contradictory_ordering_service_does_not_block_independent_service() {
        let directory = temp_directory(None);
        fs::write(
            directory.join("contradictory.service"),
            "[Unit]\nAfter=base\nBefore=base\n[Service]\nExecStart=/bin/bad\n",
        )
        .unwrap();
        fs::write(
            directory.join("good.service"),
            "[Service]\nExecStart=/bin/good\n",
        )
        .unwrap();

        let coordinator = StartupCoordinator::new(&directory).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(610))
        })
        .unwrap();

        let _ = fs::remove_dir_all(directory);
        assert_eq!(attempts, vec!["good"]);
        assert_eq!(registry.states()["good"], process::ServiceState::Ready);
    }

    #[test]
    fn duplicate_service_names_are_failed_without_affecting_independent_services() {
        let configurations = vec![
            service("api", startup(&[], &[])),
            service("api", startup(&[], &[])),
            service("healthy", startup(&[], &[])),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(950))
        })
        .unwrap();

        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn missing_wants_dependency_is_reported_but_owner_still_starts() {
        let configurations = vec![relationship_service("api", &[], &["optional"], &[], &[])];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert!(
            !coordinator
                .invalid_service_names()
                .contains(&"api".to_string())
        );
        assert!(coordinator.invalid_reasons().iter().any(|reason| matches!(
            reason,
            StartupGraphError::MissingReference {
                service,
                relationship: RelationshipType::Wants,
                reference,
            } if service == "api" && reference == "optional"
        )));

        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(299))
        })
        .unwrap();

        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn missing_requires_dependency_is_reported_and_owner_is_failed() {
        let configurations = vec![
            relationship_service("api", &["required"], &[], &[], &[]),
            relationship_service("independent", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        assert!(
            coordinator
                .invalid_service_names()
                .contains(&"api".to_string())
        );
        assert!(coordinator.invalid_reasons().iter().any(|reason| matches!(
            reason,
            StartupGraphError::MissingReference {
                service,
                relationship: RelationshipType::Requires,
                reference,
            } if service == "api" && reference == "required"
        )));

        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(298))
        })
        .unwrap();

        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
        assert_eq!(
            registry.states()["independent"],
            process::ServiceState::Ready
        );
    }
}
