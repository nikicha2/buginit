use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;

use crate::config::loader::load_service_configs;
use crate::config::{ConfigError, ServiceConfig, ServiceType};
use crate::console::log;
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
    OnFailureSpawn {
        executable: String,
        error: io::Error,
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
            Self::OnFailureSpawn { executable, error } => {
                write!(
                    formatter,
                    "executable '{executable}' could not be spawned: {error}"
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
            Self::OnFailureSpawn { error, .. } => Some(error),
            Self::UnsupportedServiceType { .. } | Self::DependencyCycle { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TraversalOutcome {
    Normal,
    Deferred,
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
                } => log!(
                    "Buginit configuration error: service '{service}' Wants missing service '{reference}'; it can still start"
                ),
                StartupGraphError::MissingReference { .. } => {
                    log!(
                        "Buginit configuration error: {reason}; service marked Failed and rejected"
                    );
                }
                StartupGraphError::DuplicateServiceName(name) => log!(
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
                log!(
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
                log!(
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

    pub(crate) fn initialize_registry(
        &self,
        failed_services: &[String],
    ) -> process::ServiceRegistry {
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
        registry
    }

    /// Names of the services that may currently be started.
    ///
    /// An `OnFailure` target waits until a service naming it has `Failed`. All
    /// other services are active from boot. Active services also activate what
    /// they pull in through `Requires` and `Wants`, but not through `After` or
    /// `Before`, which only order services.
    ///
    /// Members of an ordering cycle are not in the startup order. They are never
    /// started, so they are not active and do not activate anything either.
    fn active_services(&self, registry: &process::ServiceRegistry) -> HashSet<&str> {
        let waits_for_failure = |name: &String| {
            let mut triggers = self
                .all_configurations
                .iter()
                .filter(|service| service.supervision.on_failure.contains(name))
                .peekable();
            triggers.peek().is_some()
                && triggers.all(|trigger| {
                    registry.state(&trigger.name) != Some(process::ServiceState::Failed)
                })
        };

        let startable = self
            .startup_order
            .iter()
            .map(|&index| &self.configurations[index]);
        let mut to_visit = startable
            .clone()
            .filter(|service| !waits_for_failure(&service.name))
            .collect::<Vec<_>>();
        let mut active = HashSet::new();

        while let Some(service) = to_visit.pop() {
            if active.insert(service.name.as_str()) {
                to_visit.extend(startable.clone().filter(|other| {
                    service.startup.requires.contains(&other.name)
                        || service.startup.wants.contains(&other.name)
                }));
            }
        }

        active
    }

    pub(crate) fn start_next_eligible(
        &self,
        registry: &mut process::ServiceRegistry,
    ) -> Result<bool, StartupCoordinatorError> {
        self.start_next_eligible_with_spawn(registry, &mut |service, registry| {
            process::start_service(service, registry)
        })
    }

    pub(crate) fn start_next_eligible_with_spawn<F>(
        &self,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
    ) -> Result<bool, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let lookup: HashMap<String, usize> = self
            .configurations
            .iter()
            .enumerate()
            .map(|(index, service)| (service.name.clone(), index))
            .collect();
        let active = self.active_services(registry);

        for &config_index in &self.startup_order {
            let service_name = &self.configurations[config_index].name;
            if !registry.is_pending(service_name) || !active.contains(service_name.as_str()) {
                continue;
            }

            let states_before = registry.states().clone();
            let mut visiting = Vec::new();
            match self.start_config_with(
                config_index,
                None,
                &lookup,
                registry,
                spawn,
                &mut visiting,
            ) {
                Ok(_) => {}
                Err(error) => {
                    log!("Buginit startup error: {error}");
                }
            }

            if registry.states() != &states_before {
                return Ok(true);
            }
        }

        Ok(false)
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
        let mut visiting: Vec<(usize, Option<RelationshipType>)> = Vec::new();

        for &config_index in &self.startup_order {
            match self.start_config_with(
                config_index,
                None,
                &lookup,
                &mut registry,
                spawn,
                &mut visiting,
            ) {
                Ok(_) => {}
                Err(error) => {
                    log!("Buginit startup error: {error}");
                    visiting.clear();
                }
            };
        }

        Ok(registry)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_config_with<F>(
        &self,
        config_index: usize,
        incoming_relationship: Option<RelationshipType>,
        lookup: &HashMap<String, usize>,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
        visiting: &mut Vec<(usize, Option<RelationshipType>)>,
    ) -> Result<TraversalOutcome, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let stack_depth = visiting.len();
        let result = self.start_config_with_inner(
            config_index,
            incoming_relationship,
            lookup,
            registry,
            spawn,
            visiting,
        );
        if result.is_err() {
            visiting.truncate(stack_depth);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn start_config_with_inner<F>(
        &self,
        config_index: usize,
        incoming_relationship: Option<RelationshipType>,
        lookup: &HashMap<String, usize>,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
        visiting: &mut Vec<(usize, Option<RelationshipType>)>,
    ) -> Result<TraversalOutcome, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let service = &self.configurations[config_index];
        if !registry.is_pending(&service.name) {
            return Ok(TraversalOutcome::Normal);
        }

        if let Some(cycle_start) = visiting
            .iter()
            .position(|&(index, _)| index == config_index)
        {
            let cycle_relationships = visiting[cycle_start + 1..]
                .iter()
                .filter_map(|&(_, relationship)| relationship)
                .chain(std::iter::once(incoming_relationship).flatten())
                .collect::<Vec<_>>();
            let mandatory_cycle = !cycle_relationships.is_empty()
                && !cycle_relationships.contains(&RelationshipType::Wants);

            if !mandatory_cycle {
                return Ok(TraversalOutcome::Deferred);
            }

            let mut cycle = visiting[cycle_start..]
                .iter()
                .map(|&(index, _)| self.configurations[index].name.clone())
                .collect::<Vec<_>>();
            cycle.push(self.configurations[config_index].name.clone());

            for &(index, _) in &visiting[cycle_start..] {
                registry.mark_failed(&self.configurations[index].name);
            }
            registry.mark_failed(&service.name);
            return Err(StartupCoordinatorError::DependencyCycle { cycle });
        }

        visiting.push((config_index, incoming_relationship));
        let active = self.active_services(registry);

        for &predecessor_index in &self.startup_order {
            if predecessor_index == config_index
                || !self.graph.ordering[predecessor_index].contains(&config_index)
            {
                continue;
            }

            let predecessor = &self.configurations[predecessor_index];
            if !registry.is_pending(&predecessor.name) {
                if registry.is_starting(&predecessor.name) {
                    visiting.pop();
                    return Ok(TraversalOutcome::Deferred);
                }
                continue;
            }
            // Ordering alone must not start an OnFailure target.
            if !active.contains(predecessor.name.as_str()) {
                continue;
            }

            let outcome = match self.start_config_with(
                predecessor_index,
                Some(RelationshipType::After),
                lookup,
                registry,
                spawn,
                visiting,
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    log!("Buginit startup error: {error}");
                    visiting.pop();
                    return Ok(TraversalOutcome::Normal);
                }
            };

            if outcome == TraversalOutcome::Deferred || registry.is_pending(&predecessor.name) {
                visiting.pop();
                return Ok(TraversalOutcome::Deferred);
            }
        }

        for required_name in &service.startup.requires {
            if let Some(&required_index) = lookup.get(required_name) {
                let outcome = match self.start_config_with(
                    required_index,
                    Some(RelationshipType::Requires),
                    lookup,
                    registry,
                    spawn,
                    visiting,
                ) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        log!("Buginit startup error: {error}");
                        registry.mark_failed(&service.name);
                        visiting.pop();
                        return Ok(TraversalOutcome::Normal);
                    }
                };

                if outcome == TraversalOutcome::Deferred {
                    visiting.pop();
                    return Ok(TraversalOutcome::Deferred);
                }
            }

            // Rejected services are not in `lookup`, but the registry has them as Failed.
            if !registry.has_reached_ready(required_name) {
                match registry.state(required_name) {
                    Some(process::ServiceState::Pending)
                    | Some(process::ServiceState::Starting)
                    | Some(process::ServiceState::Restarting) => {
                        visiting.pop();
                        return Ok(TraversalOutcome::Deferred);
                    }
                    Some(process::ServiceState::Failed)
                    | Some(process::ServiceState::Exited(_))
                    | None => {
                        log!(
                            "Cannot start {}: required service {} did not reach Ready",
                            service.name,
                            required_name
                        );
                        registry.mark_failed(&service.name);
                    }
                    Some(process::ServiceState::Ready) => {}
                }
                visiting.pop();
                return Ok(TraversalOutcome::Normal);
            }
        }

        let wants_outcome = match self.start_wanted_services_with(
            config_index,
            lookup,
            registry,
            spawn,
            visiting,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                log!("Buginit startup error: {error}");
                TraversalOutcome::Normal
            }
        };

        visiting.pop();

        if wants_outcome == TraversalOutcome::Deferred
            && incoming_relationship == Some(RelationshipType::Wants)
        {
            return Ok(TraversalOutcome::Deferred);
        }

        let service = &self.configurations[config_index];
        if !registry.is_pending(&service.name) {
            return Ok(TraversalOutcome::Normal);
        }

        if service.supervision.service_type != ServiceType::Simple {
            registry.mark_failed(&service.name);
            return Err(StartupCoordinatorError::UnsupportedServiceType {
                service: service.name.clone(),
            });
        }

        match spawn(service, registry) {
            Ok(pid) => log!("Starting {} with PID {}", service.name, pid),
            Err(error) => log!(
                "Buginit process error: failed to spawn service '{}' executable '{}': {error}",
                service.name,
                service.execution.program
            ),
        }

        if !registry.is_ready(&service.name) {
            return Ok(TraversalOutcome::Normal);
        }

        Ok(TraversalOutcome::Normal)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_wanted_services_with<F>(
        &self,
        config_index: usize,
        lookup: &HashMap<String, usize>,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
        visiting: &mut Vec<(usize, Option<RelationshipType>)>,
    ) -> Result<TraversalOutcome, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let service = &self.configurations[config_index];
        let mut deferred = false;
        for wanted_name in &service.startup.wants {
            if let Some(&wanted_index) = lookup.get(wanted_name) {
                match self.start_config_with(
                    wanted_index,
                    Some(RelationshipType::Wants),
                    lookup,
                    registry,
                    spawn,
                    visiting,
                ) {
                    Ok(TraversalOutcome::Deferred) => deferred = true,
                    Ok(TraversalOutcome::Normal) => {}
                    Err(error) => log!("Buginit startup error: {error}"),
                }
            }
        }

        if deferred {
            Ok(TraversalOutcome::Deferred)
        } else {
            Ok(TraversalOutcome::Normal)
        }
    }

    pub(crate) fn start_on_failure_target(
        &self,
        service_name: &str,
        registry: &mut process::ServiceRegistry,
    ) -> Result<bool, StartupCoordinatorError> {
        self.start_on_failure_target_with_spawn(service_name, registry, &mut |service, registry| {
            process::start_service(service, registry)
        })
    }

    /// Returns whether the target was started. An error means that starting it
    /// was attempted and failed.
    pub(crate) fn start_on_failure_target_with_spawn<F>(
        &self,
        service_name: &str,
        registry: &mut process::ServiceRegistry,
        spawn: &mut F,
    ) -> Result<bool, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        if !registry.is_pending(service_name) {
            return Ok(false);
        }

        let lookup: HashMap<String, usize> = self
            .configurations
            .iter()
            .enumerate()
            .map(|(index, service)| (service.name.clone(), index))
            .collect();

        let Some(&config_index) = lookup.get(service_name) else {
            return Ok(false);
        };

        let mut spawn_error = None;
        self.start_config_with(
            config_index,
            None,
            &lookup,
            registry,
            &mut |service: &ServiceConfig, registry: &mut process::ServiceRegistry| {
                let result = spawn(service, registry);
                // Dependencies of the target are spawned here as well.
                if service.name == service_name
                    && let Err(error) = &result
                {
                    spawn_error = Some(StartupCoordinatorError::OnFailureSpawn {
                        executable: service.execution.program.clone(),
                        error: io::Error::new(error.kind(), error.to_string()),
                    });
                }
                result
            },
            &mut Vec::new(),
        )?;

        match spawn_error {
            Some(error) => Err(error),
            None => Ok(registry.is_ready(service_name)),
        }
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
                start_limit: None,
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
    fn duplicate_service_names_fail_without_blocking_other_services() {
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
    fn ordering_cycle_members_are_excluded_from_the_startup_order() {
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

    /// Runs startup to completion like the event loop does: one step at a time,
    /// until a step makes no more progress.
    fn run_with<F>(
        coordinator: &StartupCoordinator,
        mut spawn: F,
    ) -> Result<process::ServiceRegistry, StartupCoordinatorError>
    where
        F: FnMut(&ServiceConfig, &mut process::ServiceRegistry) -> io::Result<u32>,
    {
        let mut registry = coordinator.initialize_registry(&[]);
        while coordinator.start_next_eligible_with_spawn(&mut registry, &mut spawn)? {}
        Ok(registry)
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
    fn mandatory_dependency_cycle_marks_all_members_failed_without_starting_them() {
        for configurations in [
            vec![
                relationship_service("a", &["b"], &[], &[], &[]),
                relationship_service("b", &["a"], &[], &[], &[]),
            ],
            vec![
                relationship_service("a", &["b"], &[], &[], &[]),
                relationship_service("b", &["c"], &[], &[], &[]),
                relationship_service("c", &["a"], &[], &[], &[]),
            ],
        ] {
            let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
            let mut attempts = Vec::new();
            let registry = run_with(&coordinator, |service, registry| {
                attempts.push(service.name.clone());
                process::start_service_with(service, registry, |_service| Ok(600))
            })
            .unwrap();

            assert!(attempts.is_empty());
            for service in &configurations {
                assert_eq!(
                    registry.states()[&service.name],
                    process::ServiceState::Failed
                );
            }
        }
    }

    #[test]
    fn unsupported_notify_service_is_failed_and_not_started() {
        let mut notify = relationship_service("notify", &[], &[], &[], &[]);
        notify.supervision.service_type = ServiceType::Notify;
        let configurations = vec![notify];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = 0;

        let registry = run_with(&coordinator, |service, registry| {
            attempts += 1;
            process::start_service_with(service, registry, |_service| Ok(800))
        })
        .unwrap();

        assert_eq!(attempts, 0);
        assert_eq!(registry.states()["notify"], process::ServiceState::Failed);
    }

    #[test]
    fn dependencies_run_before_dependents_alongside_after_and_before_ordering() {
        // Without relationships the order is alphabetical. Every one of them changes it.
        let configurations = vec![
            relationship_service("agent", &[], &[], &[], &[]),
            relationship_service("api", &["database"], &[], &["cache"], &[]),
            relationship_service("cache", &[], &[], &[], &[]),
            relationship_service("database", &[], &[], &[], &["agent"]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(700))
        })
        .unwrap();

        assert_eq!(attempts, vec!["cache", "database", "api", "agent"]);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn focused_traversal_mixed_cycle() {
        let configurations = vec![
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &["c"], &[], &[], &[]),
            relationship_service("c", &[], &["a"], &[], &[]),
            relationship_service("d", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(700))
        })
        .unwrap();

        assert_eq!(registry.states()["d"], process::ServiceState::Ready);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
        assert_eq!(registry.states()["c"], process::ServiceState::Ready);
        assert_eq!(attempts.iter().filter(|name| *name == "a").count(), 1);
        assert_eq!(attempts.iter().filter(|name| *name == "b").count(), 1);
        assert_eq!(attempts.iter().filter(|name| *name == "c").count(), 1);
    }

    #[test]
    fn focused_traversal_optional_cycle() {
        let configurations = vec![
            relationship_service("a", &[], &["b"], &[], &[]),
            relationship_service("b", &[], &["c"], &[], &[]),
            relationship_service("c", &[], &["a"], &[], &[]),
            relationship_service("d", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(701))
        })
        .unwrap();

        // "a" starts first and breaks the cycle, then "b" can start "c" before itself.
        assert_eq!(attempts, vec!["a", "c", "b", "d"]);
        assert_eq!(registry.states()["d"], process::ServiceState::Ready);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
        assert_eq!(registry.states()["c"], process::ServiceState::Ready);
    }

    #[test]
    fn focused_traversal_mandatory_cycle() {
        let configurations = vec![
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &["a"], &[], &[], &[]),
            relationship_service("c", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(702))
        })
        .unwrap();

        assert_eq!(attempts, vec!["c"]);
        assert_eq!(registry.states()["a"], process::ServiceState::Failed);
        assert_eq!(registry.states()["b"], process::ServiceState::Failed);
        assert_eq!(registry.states()["c"], process::ServiceState::Ready);
    }

    #[test]
    fn focused_traversal_failure_isolation() {
        let configurations = vec![
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &[], &[], &[], &[]),
            relationship_service("c", &["b"], &[], &[], &[]),
            relationship_service("d", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |service| {
                if service.name == "b" {
                    Err(io::Error::other("b failed"))
                } else {
                    Ok(703)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts, vec!["b", "d"]);
        assert_eq!(registry.states()["b"], process::ServiceState::Failed);
        assert_eq!(registry.states()["d"], process::ServiceState::Ready);
        assert_eq!(registry.states()["a"], process::ServiceState::Failed);
        assert_eq!(registry.states()["c"], process::ServiceState::Failed);
    }

    #[test]
    fn mixed_wants_requires_cycle_does_not_fail_optional_requester() {
        let configurations = vec![
            relationship_service("a", &[], &["b"], &[], &[]),
            relationship_service("b", &["a"], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(950))
        })
        .unwrap();

        assert_eq!(attempts, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
    }

    #[test]
    fn optional_mutual_wants_cycle_starts_both_services() {
        let configurations = vec![
            relationship_service("a", &[], &["b"], &[], &[]),
            relationship_service("b", &[], &["a"], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(951))
        })
        .unwrap();

        assert_eq!(attempts, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(registry.states()["a"], process::ServiceState::Ready);
        assert_eq!(registry.states()["b"], process::ServiceState::Ready);
    }

    #[test]
    fn wanted_service_mandatory_failure_does_not_fail_requester() {
        let configurations = vec![
            relationship_service("api", &[], &["worker"], &[], &[]),
            relationship_service("worker", &["database"], &[], &[], &[]),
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
                    Ok(953)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts, vec!["database".to_string(), "api".to_string()]);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
        assert_eq!(registry.states()["worker"], process::ServiceState::Failed);
    }

    #[test]
    fn recursive_requires_respects_after_predecessor() {
        let configurations = vec![
            relationship_service("api", &["database"], &[], &[], &[]),
            relationship_service("database", &[], &[], &["storage"], &[]),
            relationship_service("storage", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(850))
        })
        .unwrap();

        assert_eq!(
            attempts,
            vec![
                "storage".to_string(),
                "database".to_string(),
                "api".to_string()
            ]
        );
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn recursive_wants_respects_after_predecessor() {
        let configurations = vec![
            relationship_service("api", &[], &["database"], &[], &[]),
            relationship_service("database", &[], &[], &["storage"], &[]),
            relationship_service("storage", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(851))
        })
        .unwrap();

        let storage = attempts.iter().position(|name| name == "storage").unwrap();
        let database = attempts.iter().position(|name| name == "database").unwrap();
        let api = attempts.iter().position(|name| name == "api").unwrap();
        assert!(storage < database && storage < api);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn recursive_traversal_respects_before_relationship() {
        let configurations = vec![
            relationship_service("api", &["second"], &[], &[], &[]),
            relationship_service("first", &[], &[], &[], &["second"]),
            relationship_service("second", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(852))
        })
        .unwrap();

        assert_eq!(attempts, vec!["first", "second", "api"]);
        assert_eq!(registry.states()["first"], process::ServiceState::Ready);
        assert_eq!(registry.states()["second"], process::ServiceState::Ready);
    }

    #[test]
    fn already_started_ordering_predecessor_is_not_started_again() {
        // "storage" is first in the startup order, so it already runs when "database"
        // is reached.
        let configurations = vec![
            relationship_service("web", &["database"], &[], &[], &[]),
            relationship_service("database", &[], &[], &["storage"], &[]),
            relationship_service("storage", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(853))
        })
        .unwrap();

        assert_eq!(attempts, vec!["storage", "database", "web"]);
        assert_eq!(registry.states()["storage"], process::ServiceState::Ready);
        assert_eq!(registry.states()["database"], process::ServiceState::Ready);
        assert_eq!(registry.states()["web"], process::ServiceState::Ready);
    }

    #[test]
    fn combined_requires_and_ordering_cycle_fails_both_services() {
        // "b" is ordered after "a", either by its own After or by the Before of "a".
        for (before, after) in [(vec![], vec!["a"]), (vec!["b"], vec![])] {
            let configurations = vec![
                relationship_service("a", &["b"], &[], &[], &before),
                relationship_service("b", &[], &[], &after, &[]),
            ];

            let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
            let mut attempts = Vec::new();
            let registry = run_with(&coordinator, |service, registry| {
                attempts.push(service.name.clone());
                process::start_service_with(service, registry, |_service| Ok(704))
            })
            .unwrap();

            assert_eq!(registry.states()["a"], process::ServiceState::Failed);
            assert_eq!(registry.states()["b"], process::ServiceState::Failed);
            assert!(attempts.is_empty());
        }
    }

    #[test]
    fn failed_ordering_predecessor_does_not_block_successor() {
        let configurations = vec![
            relationship_service("api", &[], &[], &["database"], &[]),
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
                    Ok(705)
                }
            })
        })
        .unwrap();

        assert_eq!(attempts, vec!["database".to_string(), "api".to_string()]);
        assert_eq!(registry.states()["database"], process::ServiceState::Failed);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn recursive_traversal_handles_multiple_ordering_predecessors() {
        let configurations = vec![
            relationship_service("api", &["database"], &[], &[], &[]),
            relationship_service("database", &[], &[], &["cache", "storage"], &[]),
            relationship_service("cache", &[], &[], &[], &[]),
            relationship_service("storage", &[], &[], &[], &[]),
        ];

        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut attempts = Vec::new();
        let registry = run_with(&coordinator, |service, registry| {
            attempts.push(service.name.clone());
            process::start_service_with(service, registry, |_service| Ok(706))
        })
        .unwrap();

        let database = attempts.iter().position(|name| name == "database").unwrap();
        let cache = attempts.iter().position(|name| name == "cache").unwrap();
        let storage = attempts.iter().position(|name| name == "storage").unwrap();
        assert!(cache < database);
        assert!(storage < database);
        assert_eq!(attempts.iter().filter(|name| *name == "cache").count(), 1);
        assert_eq!(attempts.iter().filter(|name| *name == "storage").count(), 1);
        assert_eq!(registry.states()["database"], process::ServiceState::Ready);
        assert_eq!(registry.states()["api"], process::ServiceState::Ready);
    }

    #[test]
    fn unsupported_service_does_not_block_independent_service() {
        let mut notify = relationship_service("a_notify", &[], &[], &[], &[]);
        notify.supervision.service_type = ServiceType::Notify;
        let configurations = vec![
            notify,
            relationship_service("z_healthy", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(810))
        })
        .unwrap();

        assert_eq!(registry.states()["a_notify"], process::ServiceState::Failed);
        assert_eq!(registry.states()["z_healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn nested_unsupported_dependency_fails_dependents_but_not_independent_service() {
        let mut notify = relationship_service("notify", &[], &[], &[], &[]);
        notify.supervision.service_type = ServiceType::Notify;
        let configurations = vec![
            relationship_service("api", &["middle"], &[], &[], &[]),
            relationship_service("middle", &["notify"], &[], &[], &[]),
            notify,
            relationship_service("healthy", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();

        let registry = run_with(&coordinator, |service, registry| {
            process::start_service_with(service, registry, |_service| Ok(811))
        })
        .unwrap();

        assert_eq!(registry.states()["notify"], process::ServiceState::Failed);
        assert_eq!(registry.states()["middle"], process::ServiceState::Failed);
        assert_eq!(registry.states()["api"], process::ServiceState::Failed);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    #[test]
    fn successful_service_pid_is_preserved_when_later_service_fails() {
        let mut notify = relationship_service("z_notify", &[], &[], &[], &[]);
        notify.supervision.service_type = ServiceType::Notify;
        let configurations = vec![
            relationship_service("a_healthy", &[], &[], &[], &[]),
            notify,
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut pid = 900;
        let mut registry = run_with(&coordinator, |service, registry| {
            pid += 1;
            process::start_service_with(service, registry, |_service| Ok(pid))
        })
        .unwrap();

        assert_eq!(registry.states()["a_healthy"], process::ServiceState::Ready);
        assert_eq!(registry.states()["z_notify"], process::ServiceState::Failed);
        assert_eq!(
            registry.handle_child_exit(901, 0),
            Some(("a_healthy".to_string(), process::ProcessExit::Normal(0)))
        );
    }

    #[test]
    fn incremental_start_keeps_dependent_waiting_while_dependency_is_starting() {
        for (requires, after) in [(vec!["base"], vec![]), (vec![], vec!["base"])] {
            let configurations = vec![
                relationship_service("worker", &requires, &[], &after, &[]),
                relationship_service("base", &[], &[], &[], &[]),
            ];
            let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
            let mut registry = coordinator.initialize_registry(&[]);

            // The first step starts "base", the second one must not start "worker".
            let mut attempts = Vec::new();
            for expected_progress in [true, false] {
                let made_progress = coordinator
                    .start_next_eligible_with_spawn(&mut registry, &mut |service, registry| {
                        attempts.push(service.name.clone());
                        registry.mark_starting(&service.name);
                        Ok(100)
                    })
                    .unwrap();
                assert_eq!(made_progress, expected_progress);
            }

            assert_eq!(attempts, vec!["base"]);
            assert_eq!(registry.states()["base"], process::ServiceState::Starting);
            assert_eq!(registry.states()["worker"], process::ServiceState::Pending);
        }
    }

    #[test]
    fn child_exit_before_ready_blocks_dependent() {
        let configurations = vec![
            relationship_service("worker", &["base"], &[], &[], &[]),
            relationship_service("base", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut registry = coordinator.initialize_registry(&[]);

        registry.mark_starting("base");
        registry.associate_pid(202, "base".to_string());
        assert!(registry.handle_child_exit(202, 0).is_some());

        assert!(
            coordinator
                .start_next_eligible_with_spawn(&mut registry, &mut |service, registry| {
                    process::start_service_with(service, registry, |_service| Ok(203))
                })
                .unwrap()
        );

        assert_eq!(
            registry.states()["base"],
            process::ServiceState::Exited(process::ProcessExit::Normal(0))
        );
        assert_eq!(registry.states()["worker"], process::ServiceState::Failed);
    }

    #[test]
    fn child_exit_after_ready_allows_dependent_to_start() {
        for (requires, after) in [(vec!["base"], vec![]), (vec![], vec!["base"])] {
            let configurations = vec![
                relationship_service("worker", &requires, &[], &after, &[]),
                relationship_service("base", &[], &[], &[], &[]),
            ];
            let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
            let mut registry = coordinator.initialize_registry(&[]);

            assert!(
                coordinator
                    .start_next_eligible_with_spawn(&mut registry, &mut |service, registry| {
                        process::start_service_with(service, registry, |_service| Ok(300))
                    })
                    .unwrap()
            );

            assert_eq!(registry.states()["base"], process::ServiceState::Ready);
            assert_eq!(registry.states()["worker"], process::ServiceState::Pending);

            assert!(registry.handle_child_exit(300, 0).is_some());
            assert_eq!(
                registry.states()["base"],
                process::ServiceState::Exited(process::ProcessExit::Normal(0))
            );

            assert_eq!(start_all(&coordinator, &mut registry, &[]), ["worker"]);
            assert_eq!(registry.states()["worker"], process::ServiceState::Ready);
        }
    }

    #[test]
    fn incremental_start_continues_independent_services_after_failure() {
        let configurations = vec![
            relationship_service("broken", &[], &[], &[], &[]),
            relationship_service("healthy", &[], &[], &[], &[]),
        ];
        let coordinator = StartupCoordinator::prepare(&configurations).unwrap();
        let mut registry = coordinator.initialize_registry(&[]);

        let mut attempts = Vec::new();
        while coordinator
            .start_next_eligible_with_spawn(&mut registry, &mut |service, registry| {
                attempts.push(service.name.clone());
                process::start_service_with(service, registry, |service| {
                    if service.name == "broken" {
                        Err(io::Error::new(io::ErrorKind::NotFound, "broken"))
                    } else {
                        Ok(300)
                    }
                })
            })
            .unwrap()
        {}

        assert!(attempts.contains(&"broken".to_string()));
        assert!(attempts.contains(&"healthy".to_string()));
        assert_eq!(registry.states()["broken"], process::ServiceState::Failed);
        assert_eq!(registry.states()["healthy"], process::ServiceState::Ready);
    }

    /// Runs startup until it makes no more progress. Services in `broken` fail
    /// to spawn. Returns the names of all spawn attempts.
    fn start_all(
        coordinator: &StartupCoordinator,
        registry: &mut process::ServiceRegistry,
        broken: &[&str],
    ) -> Vec<String> {
        let mut attempts = Vec::new();
        while coordinator
            .start_next_eligible_with_spawn(registry, &mut |service, registry| {
                attempts.push(service.name.clone());
                let pid = 400 + attempts.len() as u32;
                process::start_service_with(service, registry, |service| {
                    if broken.contains(&service.name.as_str()) {
                        Err(io::Error::other("broken"))
                    } else {
                        Ok(pid)
                    }
                })
            })
            .unwrap()
        {}
        attempts
    }

    #[test]
    fn wants_cycle_through_ordering_predecessor_keeps_the_ordering() {
        // "a" wants "b", which has to wait for "c", which in turn requires "a".
        let coordinator = StartupCoordinator::prepare(&[
            relationship_service("a", &[], &["b"], &[], &[]),
            relationship_service("b", &[], &[], &["c"], &[]),
            relationship_service("c", &["a"], &[], &[], &[]),
        ])
        .unwrap();
        let mut registry = coordinator.initialize_registry(&[]);

        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["a", "c", "b"]);
    }

    #[test]
    fn unsupported_wanted_service_or_predecessor_does_not_block_dependents() {
        for (wants, after) in [(vec!["notify"], vec![]), (vec![], vec!["notify"])] {
            let mut notify = relationship_service("notify", &[], &[], &[], &[]);
            notify.supervision.service_type = ServiceType::Notify;
            let coordinator = StartupCoordinator::prepare(&[
                relationship_service("api", &["database"], &[], &[], &[]),
                relationship_service("database", &[], &wants, &after, &[]),
                notify,
            ])
            .unwrap();
            let mut registry = coordinator.initialize_registry(&[]);

            assert_eq!(
                start_all(&coordinator, &mut registry, &[]),
                ["database", "api"]
            );
            assert_eq!(
                registry.state("notify"),
                Some(process::ServiceState::Failed)
            );
        }
    }

    #[test]
    fn rejected_required_service_blocks_its_dependents() {
        // Every variant makes "b" fail startup validation.
        for rejected in [
            relationship_service("b", &["missing"], &[], &[], &[]),
            relationship_service("b", &[], &[], &["missing"], &[]),
            relationship_service("b", &[], &[], &[], &["missing"]),
        ] {
            let coordinator = StartupCoordinator::prepare(&[
                relationship_service("a", &["b"], &[], &[], &[]),
                rejected,
                relationship_service("indirect", &["a"], &[], &[], &[]),
                relationship_service("unrelated", &[], &[], &[], &[]),
            ])
            .unwrap();
            let mut registry = coordinator.initialize_registry(&[]);

            assert_eq!(start_all(&coordinator, &mut registry, &[]), ["unrelated"]);
            for name in ["a", "b", "indirect"] {
                assert_eq!(registry.state(name), Some(process::ServiceState::Failed));
            }
        }
    }

    #[test]
    fn rejected_required_service_blocks_dependent_with_other_valid_requirements() {
        for requires in [["b", "valid"], ["valid", "b"]] {
            let coordinator = StartupCoordinator::prepare(&[
                relationship_service("a", &requires, &[], &[], &[]),
                relationship_service("b", &["missing"], &[], &[], &[]),
                relationship_service("valid", &[], &[], &[], &[]),
            ])
            .unwrap();
            let mut registry = coordinator.initialize_registry(&[]);

            assert_eq!(start_all(&coordinator, &mut registry, &[]), ["valid"]);
            assert_eq!(registry.state("a"), Some(process::ServiceState::Failed));
        }
    }

    #[test]
    fn ordering_cycle_member_blocks_services_requiring_it() {
        let coordinator = StartupCoordinator::prepare(&[
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &[], &[], &["c"], &[]),
            relationship_service("c", &[], &[], &["b"], &[]),
        ])
        .unwrap();
        let mut registry = coordinator.initialize_registry(&[]);

        assert!(start_all(&coordinator, &mut registry, &[]).is_empty());
        assert_eq!(registry.state("a"), Some(process::ServiceState::Failed));
    }

    #[test]
    fn rejected_service_does_not_block_wants_or_ordering() {
        let coordinator = StartupCoordinator::prepare(&[
            relationship_service("wanting", &[], &["b"], &[], &[]),
            relationship_service("ordered", &[], &[], &["b"], &[]),
            relationship_service("b", &["missing"], &[], &[], &[]),
        ])
        .unwrap();
        let mut registry = coordinator.initialize_registry(&[]);

        assert_eq!(
            start_all(&coordinator, &mut registry, &[]),
            ["ordered", "wanting"]
        );
    }

    #[test]
    fn required_service_failing_after_ready_still_allows_dependent() {
        let coordinator = StartupCoordinator::prepare(&[
            relationship_service("a", &["b"], &[], &[], &[]),
            relationship_service("b", &[], &[], &[], &[]),
        ])
        .unwrap();

        // "b" reached Ready and became Failed later, e.g. at its RestartLimit.
        let mut registry = coordinator.initialize_registry(&[]);
        process::start_service_with(
            &coordinator.configurations()[1],
            &mut registry,
            |_service| Ok(500),
        )
        .unwrap();
        registry.mark_failed("b");
        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["a"]);

        // "b" never reached Ready.
        let mut registry = coordinator.initialize_registry(&[]);
        assert_eq!(start_all(&coordinator, &mut registry, &["b"]), ["b"]);
        assert_eq!(registry.state("a"), Some(process::ServiceState::Failed));
    }

    #[test]
    fn unloadable_required_service_blocks_direct_and_indirect_dependents() {
        // "b" has no ExecStart, so it is missing from the loaded services.
        let directory = temp_directory(Some(("b.service".to_string(), b"[Service]\n".to_vec())));
        for (name, unit) in [("a", "Requires=b"), ("c", "Requires=a"), ("d", "")] {
            fs::write(
                directory.join(format!("{name}.service")),
                format!("[Unit]\n{unit}\n[Service]\nExecStart=/bin/true\n"),
            )
            .unwrap();
        }

        // Same steps as in main().
        let report = load_service_configs(&directory).unwrap();
        let failed_names = report
            .errors
            .iter()
            .filter_map(|error| error.service_name.clone())
            .collect::<Vec<_>>();
        let coordinator = StartupCoordinator::prepare(&report.services).unwrap();
        let mut registry = coordinator.initialize_registry(&failed_names);

        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["d"]);
        assert_eq!(registry.states().len(), 4);
        for name in ["a", "b", "c"] {
            assert_eq!(registry.state(name), Some(process::ServiceState::Failed));
        }
        let mut transitions = registry.take_failed_transitions();
        transitions.sort();
        assert_eq!(transitions, ["a", "b", "c"]);

        fs::remove_dir_all(directory).unwrap();
    }
}
