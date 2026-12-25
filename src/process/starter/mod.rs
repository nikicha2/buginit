mod service_starter;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    time::Instant,
};

use crate::config::{ServiceConfig, StartLimit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessExit {
    Normal(i32),
    Signaled(i32),
    Unknown(libc::c_int),
}

impl fmt::Display for ProcessExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Normal(code) => write!(formatter, "exited normally with code {code}"),
            Self::Signaled(signal) => write!(formatter, "terminated by signal {signal}"),
            Self::Unknown(status) => write!(formatter, "exited with unknown wait status {status}"),
        }
    }
}

pub(crate) fn process_exit_from_wait_status(status: libc::c_int) -> ProcessExit {
    if libc::WIFEXITED(status) {
        ProcessExit::Normal(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        ProcessExit::Signaled(libc::WTERMSIG(status))
    } else {
        ProcessExit::Unknown(status)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceState {
    Pending,
    Starting,
    Ready,
    Restarting,
    Failed,
    Exited(ProcessExit),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScheduledRestart {
    pub(crate) due: Instant,
    pub(crate) counts_as_unsuccessful_attempt: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ServiceRegistry {
    states: HashMap<String, ServiceState>,
    pid_to_service: HashMap<libc::pid_t, String>,
    reached_ready: HashSet<String>,
    restart_counts: HashMap<String, usize>,
    scheduled_restarts: HashMap<String, ScheduledRestart>,
    /// Times of the start attempts that count for the start limit of a service.
    start_attempts: HashMap<String, Vec<Instant>>,
    /// Services whose main process has exited, but not all other processes of their
    /// process group. Each entry has the ID of the group, which was the main PID.
    cleanups: Vec<(libc::pid_t, (String, ProcessExit))>,
    failed_transitions: HashSet<String>,
    on_failure_triggered: HashSet<String>,
}

impl ServiceRegistry {
    pub(crate) fn states(&self) -> &HashMap<String, ServiceState> {
        &self.states
    }

    pub(crate) fn is_pending(&self, service_name: &str) -> bool {
        self.states
            .get(service_name)
            .is_some_and(|state| *state == ServiceState::Pending)
    }

    pub(crate) fn is_ready(&self, service_name: &str) -> bool {
        self.states
            .get(service_name)
            .is_some_and(|state| *state == ServiceState::Ready)
    }

    pub(crate) fn has_reached_ready(&self, service_name: &str) -> bool {
        self.reached_ready.contains(service_name)
    }

    pub(crate) fn is_starting(&self, service_name: &str) -> bool {
        self.states
            .get(service_name)
            .is_some_and(|state| *state == ServiceState::Starting)
    }

    pub(crate) fn state(&self, service_name: &str) -> Option<ServiceState> {
        self.states.get(service_name).copied()
    }

    pub(crate) fn mark_failed(&mut self, service_name: &str) {
        let transitioned = self.state(service_name) != Some(ServiceState::Failed);
        self.states
            .insert(service_name.to_string(), ServiceState::Failed);
        if transitioned {
            self.failed_transitions.insert(service_name.to_string());
            self.on_failure_triggered.remove(service_name);
        }
    }

    pub(crate) fn mark_restarting(&mut self, service_name: &str) {
        self.states
            .insert(service_name.to_string(), ServiceState::Restarting);
    }

    #[cfg(test)]
    pub(crate) fn mark_starting(&mut self, service_name: &str) {
        self.states
            .insert(service_name.to_string(), ServiceState::Starting);
    }

    pub(crate) fn restart_count(&self, service_name: &str) -> usize {
        self.restart_counts.get(service_name).copied().unwrap_or(0)
    }

    pub(crate) fn increment_restart_count(&mut self, service_name: &str) {
        let count = self
            .restart_counts
            .entry(service_name.to_string())
            .or_insert(0);
        *count = count.saturating_add(1);
    }

    pub(crate) fn reset_restart_count(&mut self, service_name: &str) {
        self.restart_counts.insert(service_name.to_string(), 0);
    }

    /// Counts a start attempt if the start limit of the service allows another one now.
    /// Returns whether it is allowed.
    fn count_start_attempt(&mut self, service_name: &str, limit: StartLimit, now: Instant) -> bool {
        let attempts = self
            .start_attempts
            .entry(service_name.to_string())
            .or_default();
        attempts.retain(|attempt| now.saturating_duration_since(*attempt) < limit.interval);

        let allowed = attempts.len() < usize::from(limit.burst);
        if allowed {
            attempts.push(now);
        }
        allowed
    }

    pub(crate) fn schedule_restart(
        &mut self,
        service_name: &str,
        scheduled: ScheduledRestart,
    ) -> bool {
        if self.scheduled_restarts.contains_key(service_name) {
            return false;
        }

        self.scheduled_restarts
            .insert(service_name.to_string(), scheduled);
        self.mark_restarting(service_name);
        true
    }

    #[cfg(test)]
    pub(crate) fn has_scheduled_restart(&self, service_name: &str) -> bool {
        self.scheduled_restarts.contains_key(service_name)
    }

    pub(crate) fn cancel_scheduled_restart(&mut self, service_name: &str) {
        self.scheduled_restarts.remove(service_name);
    }

    pub(crate) fn next_scheduled_restart(&self) -> Option<Instant> {
        self.scheduled_restarts
            .values()
            .map(|scheduled| scheduled.due)
            .min()
    }

    pub(crate) fn take_due_restarts(&mut self, now: Instant) -> Vec<(String, ScheduledRestart)> {
        let names: Vec<String> = self
            .scheduled_restarts
            .iter()
            .filter(|(_name, scheduled)| scheduled.due <= now)
            .map(|(name, _scheduled)| name.clone())
            .collect();

        names
            .into_iter()
            .filter_map(|name| {
                self.scheduled_restarts
                    .remove(&name)
                    .map(|scheduled| (name, scheduled))
            })
            .collect()
    }

    pub(crate) fn associate_pid(&mut self, pid: libc::pid_t, service_name: String) {
        self.pid_to_service.insert(pid, service_name);
    }

    #[cfg(test)]
    pub(crate) fn is_pid_associated(&self, pid: libc::pid_t) -> bool {
        self.pid_to_service.contains_key(&pid)
    }

    pub(crate) fn handle_child_exit(
        &mut self,
        pid: libc::pid_t,
        status: libc::c_int,
    ) -> Option<(String, ProcessExit)> {
        let service_name = self.pid_to_service.remove(&pid)?;
        let process_exit = process_exit_from_wait_status(status);

        if let Some(state) = self.states.get_mut(&service_name) {
            *state = ServiceState::Exited(process_exit);
        }

        Some((service_name, process_exit))
    }

    /// Holds back the exit of a service until its process group is empty.
    pub(crate) fn wait_for_cleanup(
        &mut self,
        process_group: libc::pid_t,
        exit: (String, ProcessExit),
    ) {
        self.cleanups.push((process_group, exit));
    }

    /// Returns the exits that were held back and whose process group is empty now.
    pub(crate) fn take_finished_cleanups(
        &mut self,
        is_empty: impl Fn(libc::pid_t) -> bool,
    ) -> Vec<(libc::pid_t, (String, ProcessExit))> {
        self.cleanups
            .extract_if(.., |(process_group, _exit)| is_empty(*process_group))
            .collect()
    }

    pub(crate) fn take_failed_transitions(&mut self) -> Vec<String> {
        std::mem::take(&mut self.failed_transitions)
            .into_iter()
            .collect()
    }

    pub(crate) fn try_trigger_on_failure(&mut self, service_name: &str) -> bool {
        self.on_failure_triggered.insert(service_name.to_string())
    }
}

pub(crate) fn initialize_pending_services(services: &[ServiceConfig]) -> ServiceRegistry {
    let mut registry = ServiceRegistry::default();

    for service in services {
        registry
            .states
            .insert(service.name.clone(), ServiceState::Pending);
    }
    registry
}

pub(crate) fn start_service_with<F>(
    service: &ServiceConfig,
    registry: &mut ServiceRegistry,
    spawn: F,
) -> std::io::Result<u32>
where
    F: FnMut(&ServiceConfig) -> std::io::Result<u32>,
{
    start_service_with_at(service, registry, spawn, Instant::now())
}

/// Every start of a service goes through this function, so its start limit is applied here.
pub(crate) fn start_service_with_at<F>(
    service: &ServiceConfig,
    registry: &mut ServiceRegistry,
    mut spawn: F,
    now: Instant,
) -> std::io::Result<u32>
where
    F: FnMut(&ServiceConfig) -> std::io::Result<u32>,
{
    if let Some(limit) = service.supervision.start_limit
        && !registry.count_start_attempt(&service.name, limit, now)
    {
        // The same consequences as if the process could not be spawned.
        registry.mark_failed(&service.name);
        return Err(std::io::Error::other(format!(
            "start limit reached (StartLimitBurst={}, StartLimitInterval={:?})",
            limit.burst, limit.interval
        )));
    }

    registry
        .states
        .insert(service.name.clone(), ServiceState::Starting);

    match spawn(service) {
        Ok(pid) => match libc::pid_t::try_from(pid) {
            Ok(pid) => {
                registry.associate_pid(pid, service.name.clone());
                registry
                    .states
                    .insert(service.name.clone(), ServiceState::Ready);
                registry.reached_ready.insert(service.name.clone());
                Ok(pid as u32)
            }
            Err(_) => {
                registry.mark_failed(&service.name);
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("failed to track PID for {}: PID out of range", service.name),
                ))
            }
        },
        Err(error) => {
            registry.mark_failed(&service.name);
            Err(error)
        }
    }
}

pub(crate) fn start_service(
    service: &ServiceConfig,
    registry: &mut ServiceRegistry,
) -> std::io::Result<u32> {
    start_service_with(service, registry, service_starter::start_service)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::config::{ExecutionConfig, ServiceType, StartupConfig, SupervisionConfig};

    use super::*;

    fn service(name: &str) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            execution: ExecutionConfig {
                program: "/definitely/not/a/real/program".to_string(),
                args: vec![],
                working_directory: None,
                environment: vec![],
                environment_file: vec![],
            },
            startup: StartupConfig {
                requires: vec![],
                wants: vec![],
                after: vec![],
                before: vec![],
            },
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
    fn simple_service_transitions_through_starting_to_ready() {
        let service = service("worker");
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        start_service_with(&service, &mut registry, |_service| Ok(4321)).unwrap();

        assert_eq!(registry.states()["worker"], ServiceState::Ready);
        assert_eq!(registry.pid_to_service[&4321], "worker");
    }

    #[test]
    fn failed_spawn_transitions_service_to_failed() {
        let service = service("worker");
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        let error = start_service_with(&service, &mut registry, |_service| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "executable not found",
            ))
        })
        .unwrap_err();

        assert_eq!(registry.states()["worker"], ServiceState::Failed);
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn pid_conversion_failure_transitions_service_to_failed() {
        let service = service("worker");
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        // A high u32 value cannot be converted to i32 and must mark the service failed.
        let error =
            start_service_with(&service, &mut registry, |_service| Ok(u32::MAX)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(registry.states()["worker"], ServiceState::Failed);
    }

    #[test]
    fn start_attempts_count_until_the_interval_has_passed_even_if_they_fail() {
        let mut service = service("worker");
        service.supervision.start_limit = Some(StartLimit {
            interval: Duration::from_millis(500),
            burst: 2,
        });
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));
        let first = Instant::now();

        // (milliseconds after the first attempt, whether the limit allows this one)
        for (elapsed, allowed) in [
            (0, true),
            (200, true),
            (499, false),
            (500, true),
            // Now the attempts after 200 and 500 ms count, but not the rejected one.
            (699, false),
            (700, true),
        ] {
            let error = start_service_with_at(
                &service,
                &mut registry,
                |_service| Err(std::io::Error::other("spawn failed")),
                first + Duration::from_millis(elapsed),
            )
            .unwrap_err();

            let expected = if allowed {
                "spawn failed"
            } else {
                "start limit reached (StartLimitBurst=2, StartLimitInterval=500ms)"
            };
            assert_eq!(error.to_string(), expected, "after {elapsed} ms");
        }

        // Older attempts are forgotten, so that endless restarts do not take more and more memory.
        assert_eq!(registry.start_attempts["worker"].len(), 2);
    }

    #[test]
    fn pid_is_associated_with_service() {
        let mut registry = ServiceRegistry::default();
        registry
            .states
            .insert("database".to_string(), ServiceState::Starting);

        registry.associate_pid(1234, "database".to_string());

        assert_eq!(
            registry.pid_to_service.get(&1234).map(String::as_str),
            Some("database")
        );
    }

    #[test]
    fn starting_and_ready_are_distinct_states() {
        assert_ne!(ServiceState::Starting, ServiceState::Ready);

        let mut registry = ServiceRegistry::default();
        registry
            .states
            .insert("worker".to_string(), ServiceState::Starting);

        assert_eq!(registry.states()["worker"], ServiceState::Starting);

        registry
            .states
            .insert("worker".to_string(), ServiceState::Ready);

        assert_eq!(registry.states()["worker"], ServiceState::Ready);
    }

    #[test]
    fn child_exit_updates_service_and_removes_pid() {
        let mut registry = ServiceRegistry::default();
        registry
            .states
            .insert("worker".to_string(), ServiceState::Starting);
        registry.associate_pid(4321, "worker".to_string());

        let handled = registry.handle_child_exit(4321, 7 << 8);

        assert_eq!(
            handled,
            Some(("worker".to_string(), ProcessExit::Normal(7)))
        );
        assert_eq!(
            registry.states()["worker"],
            ServiceState::Exited(ProcessExit::Normal(7))
        );
        assert!(!registry.pid_to_service.contains_key(&4321));
    }

    #[test]
    fn unknown_pid_is_handled_without_change() {
        let mut registry = ServiceRegistry::default();
        registry
            .states
            .insert("worker".to_string(), ServiceState::Starting);

        assert_eq!(registry.handle_child_exit(9999, 0), None);
        assert_eq!(registry.states()["worker"], ServiceState::Starting);
    }

    #[test]
    fn exits_are_held_back_until_their_process_group_is_empty() {
        let mut registry = ServiceRegistry::default();
        let [first, second, third] =
            [10, 20, 30].map(|group| (group, (format!("base-{group}"), ProcessExit::Normal(1))));
        for (process_group, exit) in [&first, &second, &third] {
            registry.wait_for_cleanup(*process_group, exit.clone());
        }

        assert_eq!(registry.take_finished_cleanups(|_group| false), []);
        assert_eq!(
            registry.take_finished_cleanups(|group| group == 20),
            [second]
        );
        assert_eq!(registry.take_finished_cleanups(|group| group == 20), []);
        assert_eq!(
            registry.take_finished_cleanups(|_group| true),
            [first, third]
        );
        assert_eq!(registry.take_finished_cleanups(|_group| true), []);
    }

    #[test]
    fn normal_exit_and_signal_exit_are_distinguished() {
        assert_eq!(
            process_exit_from_wait_status(23 << 8),
            ProcessExit::Normal(23)
        );
        assert_eq!(
            process_exit_from_wait_status(libc::SIGTERM),
            ProcessExit::Signaled(libc::SIGTERM)
        );
    }

    #[test]
    fn real_spawn_failure_reports_not_found_and_transitions_to_failed() {
        let mut service = service("worker");
        service.execution.program = "/definitely/not/a/real/executable".to_string();
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        let error = start_service(&service, &mut registry).unwrap_err();

        assert_eq!(registry.states()["worker"], ServiceState::Failed);
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn failed_exec_of_a_bare_program_name_with_path_transitions_to_failed() {
        let mut service = service("worker");
        service.execution.program = "definitely-not-a-real-program".to_string();
        service.execution.environment = vec!["PATH=/definitely/not/a/directory".to_string()];
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        let error = start_service(&service, &mut registry).unwrap_err();

        assert_eq!(registry.states()["worker"], ServiceState::Failed);
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(registry.pid_to_service.is_empty());
    }

    #[test]
    fn ready_service_preserves_historical_readiness_after_exit() {
        let mut registry = ServiceRegistry::default();
        let service = service("worker");

        start_service_with(&service, &mut registry, |_service| Ok(4322)).unwrap();
        assert!(registry.has_reached_ready("worker"));

        assert_eq!(
            registry.handle_child_exit(4322, 0),
            Some(("worker".to_string(), ProcessExit::Normal(0)))
        );
        assert!(registry.has_reached_ready("worker"));
        assert_eq!(
            registry.states()["worker"],
            ServiceState::Exited(ProcessExit::Normal(0))
        );
    }

    #[test]
    fn invalid_working_directory_reports_path_and_transitions_to_failed() {
        let directory = std::env::temp_dir().join(format!(
            "buginit-starter-missing-working-directory-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);

        let mut service = service("worker");
        service.execution.program = "/bin/sh".to_string();
        service.execution.working_directory = Some(directory.clone());
        let mut registry = initialize_pending_services(std::slice::from_ref(&service));

        let error = start_service(&service, &mut registry).unwrap_err();

        assert_eq!(registry.states()["worker"], ServiceState::Failed);
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(error.to_string().contains("WorkingDirectory"));
        assert!(error.to_string().contains(&directory.display().to_string()));
    }
}
