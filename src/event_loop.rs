use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crate::{
    console::log,
    process::{ExitedChild, ProcessExit, ScheduledRestart, ServiceRegistry},
    startup::StartupCoordinator,
};

/// More processes than this cannot exist at the same time (`PID_MAX_LIMIT` in the kernel),
/// so children that exit together are always all reaped, however many there are. The limit
/// only ends a stream of new orphans that is faster than the reaping.
const MAX_PROCESSES: usize = 4 * 1024 * 1024;

/// Shortest time between two messages about orphans. A service can leave thousands of them
/// behind per second, and so many messages would crowd out all others on a slow console.
const ORPHAN_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Longest wait for a wake-up. Each pass looks for exited children anyway, so a
/// missing wake-up can only delay the handling of an exit.
const MAX_WAIT: Duration = Duration::from_secs(60);

fn attempt_restart<F>(
    configuration: &crate::config::ServiceConfig,
    counts_as_unsuccessful_attempt: bool,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    let service_name = &configuration.name;

    if counts_as_unsuccessful_attempt {
        registry.increment_restart_count(service_name);
    }

    match spawn(configuration, registry) {
        Ok(new_pid) => log!("Restarting {service_name} with PID {new_pid}"),
        Err(error) => log!(
            "Buginit process error: failed to restart service '{service_name}' executable '{}': {error}",
            configuration.execution.program
        ),
    }
}

fn handle_exit_with_spawn_at<F>(
    (service_name, process_exit): (String, ProcessExit),
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
    now: Instant,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    let successful = crate::supervision::restart::is_successful_exit(&process_exit);
    if successful {
        registry.reset_restart_count(&service_name);
    }

    let configuration = coordinator
        .configurations()
        .iter()
        .find(|configuration| configuration.name == service_name);

    if let Some(configuration) = configuration {
        if crate::supervision::restart::should_restart(
            configuration.supervision.restart,
            &process_exit,
        ) {
            let counts_as_unsuccessful_attempt = !successful;

            if counts_as_unsuccessful_attempt
                && let Some(limit) = configuration.supervision.restart_limit
                && registry.restart_count(&service_name) >= limit as usize
            {
                registry.cancel_scheduled_restart(&service_name);
                registry.mark_failed(&service_name);
                log!(
                    "Buginit restart limit exhausted for service '{service_name}' at limit {limit}; no further restart will be attempted"
                );
            } else {
                if let Some(delay) = configuration.supervision.restart_delay
                    && !delay.is_zero()
                {
                    // The parser rejects such delays, but time has passed since then.
                    let Some(due) = now.checked_add(delay) else {
                        registry.mark_failed(&service_name);
                        log!(
                            "Buginit cannot schedule a restart of service '{service_name}': its RestartSec is outside the representable range"
                        );
                        process_failed_transitions_with_spawn(coordinator, registry, spawn);
                        return;
                    };
                    let scheduled = ScheduledRestart {
                        due,
                        counts_as_unsuccessful_attempt,
                    };
                    if !registry.schedule_restart(&service_name, scheduled) {
                        log!(
                            "Service {service_name} already has a scheduled restart; duplicate ignored"
                        );
                    }
                    return;
                }

                attempt_restart(
                    configuration,
                    counts_as_unsuccessful_attempt,
                    registry,
                    spawn,
                );
            }
        }
    } else {
        log!("Received exit event for unknown service configuration {service_name}");
    }

    process_failed_transitions_with_spawn(coordinator, registry, spawn);
}

fn handle_exit_with_spawn<F>(
    exit: (String, ProcessExit),
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    handle_exit_with_spawn_at(exit, coordinator, registry, spawn, Instant::now());
}

fn process_due_restarts<F>(
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
    now: Instant,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    let due = registry.take_due_restarts(now);

    for (service_name, scheduled) in due {
        if let Some(configuration) = coordinator
            .configurations()
            .iter()
            .find(|configuration| configuration.name == service_name)
        {
            attempt_restart(
                configuration,
                scheduled.counts_as_unsuccessful_attempt,
                registry,
                spawn,
            );
        } else {
            log!("Scheduled restart has unknown service configuration {service_name}");
        }
    }

    process_failed_transitions_with_spawn(coordinator, registry, spawn);
}

fn advance_startup<F>(
    startup_active: &mut bool,
    registry: &mut ServiceRegistry,
    mut start_next: F,
) -> bool
where
    F: FnMut(&mut ServiceRegistry) -> Result<bool, crate::startup::StartupCoordinatorError>,
{
    if !*startup_active {
        return false;
    }

    match start_next(registry) {
        Ok(made_progress) => made_progress,
        Err(error) => {
            log!("Buginit fatal startup error: {error}");
            *startup_active = false;
            false
        }
    }
}

fn process_failed_transitions_with_spawn<F>(
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    loop {
        let mut failed_names = registry.take_failed_transitions();
        if failed_names.is_empty() {
            break;
        }
        failed_names.sort();

        for failed_name in failed_names {
            if !registry.try_trigger_on_failure(&failed_name) {
                continue;
            }

            let Some(configuration) = coordinator
                .configurations()
                .iter()
                .find(|configuration| configuration.name == failed_name)
            else {
                continue;
            };

            for target_name in &configuration.supervision.on_failure {
                match coordinator.start_on_failure_target_with_spawn(target_name, registry, spawn) {
                    Ok(true) => log!(
                        "OnFailure target '{target_name}' started as a consequence of '{failed_name}'"
                    ),
                    Ok(false) => log!(
                        "OnFailure target '{target_name}' for failed service '{failed_name}' was not started (missing, invalid, already active/failed, or its dependencies are not ready)"
                    ),
                    Err(error) => log!(
                        "OnFailure target '{target_name}' for failed service '{failed_name}' failed to start: {error}"
                    ),
                }
            }
        }
    }
}

/// Children that have been reaped, but not handled or reported yet.
#[derive(Default)]
struct ExitedChildren {
    /// PID, name and exit of each service.
    services: Vec<(libc::pid_t, (String, ProcessExit))>,
    /// Number of children that are not services, for example adopted orphans.
    orphans: usize,
}

/// Reaps all children that have exited and adds them to `exited`. A service that has left
/// other processes behind is added by the call that finds them gone.
fn reap_children<R>(reap: &mut R, registry: &mut ServiceRegistry, exited: &mut ExitedChildren)
where
    R: FnMut(&mut ServiceRegistry) -> std::io::Result<Option<ExitedChild>>,
{
    for _ in 0..MAX_PROCESSES {
        match reap(registry) {
            Ok(Some(ExitedChild { pid, service })) => match service {
                Some(exit) => exited.services.push((pid, exit)),
                None => exited.orphans += 1,
            },
            Ok(None) => break,
            Err(error) => {
                log!("Reaper error: {error}");
                break;
            }
        }
    }

    // This also follows a stream of orphans, so that it cannot hold up these services.
    exited
        .services
        .extend(crate::process::take_finished_cleanups(registry));
}

/// Returns how many orphans to report now, or `None` if there are none or the last message
/// is too recent. In that case, they are reported later, together with new ones.
fn take_orphans_to_report(
    orphans: &mut usize,
    next_report: &mut Instant,
    now: Instant,
) -> Option<usize> {
    if *orphans == 0 || now < *next_report {
        return None;
    }

    *next_report = now + ORPHAN_REPORT_INTERVAL;
    Some(std::mem::take(orphans))
}

/// Handles the child exits known so far, then due restarts, then one startup step.
/// Returns whether the next pass must follow without waiting.
///
/// Children that exit during the pass are reaped too, but `exited` keeps them for the next
/// pass. Otherwise services that exit again and again could keep this one from ending.
fn run_pass<R, F>(
    reap: &mut R,
    exited: &mut ExitedChildren,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    startup_active: &mut bool,
    spawn: &mut F,
) -> bool
where
    R: FnMut(&mut ServiceRegistry) -> std::io::Result<Option<ExitedChild>>,
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    reap_children(reap, registry, exited);
    let services = std::mem::take(&mut exited.services);

    // Nothing is started while an exited child is left. A restarted service may check a PID
    // file, and a process of its previous run seems to exist until it is reaped, even if it
    // has exited.
    let spawn = &mut |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
        reap_children(reap, registry, exited);
        spawn(service, registry)
    };

    for (pid, (service_name, process_exit)) in services {
        log!("Service {service_name} (PID {pid}) {process_exit}");
        handle_exit_with_spawn((service_name, process_exit), coordinator, registry, spawn);
    }

    process_due_restarts(coordinator, registry, spawn, Instant::now());

    let made_progress = advance_startup(startup_active, registry, |registry| {
        coordinator.start_next_eligible_with_spawn(registry, spawn)
    });
    process_failed_transitions_with_spawn(coordinator, registry, spawn);

    // Exits that are already recorded must not wait for the next wake-up.
    made_progress || !exited.services.is_empty()
}

/// How long to wait for a wake-up if nothing else is left to do.
fn wait_timeout(next_restart: Option<Instant>, now: Instant) -> Duration {
    next_restart.map_or(MAX_WAIT, |due| {
        due.saturating_duration_since(now).min(MAX_WAIT)
    })
}

/// Waits until children may have exited, but no longer than `timeout`.
fn wait_for_wakeup(wakeups: &Receiver<()>, timeout: Duration) {
    if wakeups.recv_timeout(timeout) == Err(RecvTimeoutError::Disconnected) {
        // No wake-up can arrive any more, and `recv_timeout` returns at once. PID 1
        // must neither end nor spin.
        std::thread::sleep(timeout);
    }
}

pub(crate) fn run(
    wakeups: Receiver<()>,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
) {
    let mut startup_active = true;
    let mut exited = ExitedChildren::default();
    let mut next_orphan_report = Instant::now();

    loop {
        let continue_at_once = run_pass(
            &mut crate::process::reap_child,
            &mut exited,
            coordinator,
            registry,
            &mut startup_active,
            &mut |service, registry| crate::process::start_service(service, registry),
        );

        // The next pass follows within `MAX_WAIT`, so orphans left out now are not forgotten.
        if let Some(count) =
            take_orphans_to_report(&mut exited.orphans, &mut next_orphan_report, Instant::now())
        {
            log!("Orphaned processes reaped: {count}");
        }

        if continue_at_once {
            continue;
        }

        // A SIGCHLD during the pass has left a wake-up in the channel that ends the wait.
        let timeout = wait_timeout(registry.next_scheduled_restart(), Instant::now());
        wait_for_wakeup(&wakeups, timeout);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        os::fd::AsRawFd,
        rc::Rc,
    };

    use super::*;
    use crate::config::{
        ExecutionConfig, RestartPolicy, ServiceType, StartLimit, StartupConfig, SupervisionConfig,
    };
    use crate::process::ServiceState;

    fn service(name: &str) -> crate::config::ServiceConfig {
        service_with_restart(name, None)
    }

    fn service_with_restart(
        name: &str,
        restart: Option<RestartPolicy>,
    ) -> crate::config::ServiceConfig {
        service_with_supervision(name, restart, None, None)
    }

    fn service_with_supervision(
        name: &str,
        restart: Option<RestartPolicy>,
        restart_delay: Option<Duration>,
        restart_limit: Option<u32>,
    ) -> crate::config::ServiceConfig {
        crate::config::ServiceConfig {
            name: name.to_string(),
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
                restart,
                restart_delay,
                restart_limit,
                start_limit: None,
                on_failure: vec![],
            },
        }
    }

    fn service_with_on_failure(
        name: &str,
        on_failure: &[&str],
        restart: Option<RestartPolicy>,
        restart_limit: Option<u32>,
    ) -> crate::config::ServiceConfig {
        let mut config = service_with_supervision(name, restart, None, restart_limit);
        config.supervision.on_failure = on_failure
            .iter()
            .map(|target| (*target).to_string())
            .collect();
        config
    }

    /// Stands in for `process::reap_child`. The channel holds the PIDs and wait statuses
    /// of exited children.
    fn reap_next(
        exits: &Receiver<(libc::pid_t, libc::c_int)>,
        registry: &mut ServiceRegistry,
    ) -> std::io::Result<Option<ExitedChild>> {
        Ok(exits.try_recv().ok().map(|(pid, status)| ExitedChild {
            pid,
            service: registry.handle_child_exit(pid, status),
        }))
    }

    #[test]
    fn fatal_startup_error_disables_further_startup_progression() {
        let mut startup_active = true;
        let mut registry = crate::process::initialize_pending_services(&[service("base")]);

        let made_progress = advance_startup(&mut startup_active, &mut registry, |_registry| {
            Err(
                crate::startup::StartupCoordinatorError::UnsupportedServiceType {
                    service: "base".to_string(),
                },
            )
        });

        assert!(!made_progress);
        assert!(!startup_active);

        let mut calls = 0;
        let made_progress = advance_startup(&mut startup_active, &mut registry, |_registry| {
            calls += 1;
            Ok(true)
        });
        assert!(!made_progress);
        assert_eq!(calls, 0);
    }

    #[test]
    fn child_exit_and_reaper_error_are_processed_after_startup_is_halted() {
        let base = service_with_restart("base", Some(RestartPolicy::Always));
        let (coordinator, mut registry) = prepare(&[base, service("not-started")]);
        registry.associate_pid(123, "base".to_string());
        registry.mark_starting("base");
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((123, 0)).unwrap();
        let mut error = Some(std::io::Error::other("waitid failed"));
        let mut restarts = 0;

        // The error ends the first pass, the second one handles the exit.
        for expected_restarts in [0, 1] {
            let continue_at_once = run_pass(
                &mut |registry| match error.take() {
                    Some(error) => Err(error),
                    None => reap_next(&rx, registry),
                },
                &mut ExitedChildren::default(),
                &coordinator,
                &mut registry,
                &mut false,
                &mut |service, registry| {
                    restarts += 1;
                    crate::process::start_service_with(service, registry, |_service| Ok(124))
                },
            );
            assert!(!continue_at_once);
            assert_eq!(restarts, expected_restarts);
        }

        assert_eq!(registry.states()["not-started"], ServiceState::Pending);
    }

    #[test]
    fn normal_startup_progress_stays_active() {
        let mut startup_active = true;
        let mut registry = crate::process::initialize_pending_services(&[service("base")]);

        assert!(advance_startup(
            &mut startup_active,
            &mut registry,
            |_registry| Ok(true)
        ));
        assert!(startup_active);
    }

    #[test]
    fn child_exit_event_updates_service_state() {
        let mut registry = crate::process::initialize_pending_services(&[service("base")]);
        registry.associate_pid(123, "base".to_string());
        registry.mark_starting("base");

        let configuration = service("base");
        let coordinator = StartupCoordinator::prepare(&[configuration]).unwrap();

        handle_exit_with_spawn(
            registry.handle_child_exit(123, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |_service, _registry| panic!("nothing may be restarted"),
        );

        assert_eq!(
            registry.states()["base"],
            ServiceState::Exited(crate::process::ProcessExit::Normal(0))
        );
    }

    #[test]
    fn restart_policies_control_event_loop_restarts() {
        struct Case {
            name: &'static str,
            restart: Option<RestartPolicy>,
            status: libc::c_int,
            should_restart: bool,
        }

        let cases = [
            Case {
                name: "none-success",
                restart: None,
                status: 0,
                should_restart: false,
            },
            Case {
                name: "none-failure",
                restart: None,
                status: 1 << 8,
                should_restart: false,
            },
            Case {
                name: "always-success",
                restart: Some(RestartPolicy::Always),
                status: 0,
                should_restart: true,
            },
            Case {
                name: "always-failure",
                restart: Some(RestartPolicy::Always),
                status: 1 << 8,
                should_restart: true,
            },
            Case {
                name: "on-failure-success",
                restart: Some(RestartPolicy::OnFailure),
                status: 0,
                should_restart: false,
            },
            Case {
                name: "on-failure-failure",
                restart: Some(RestartPolicy::OnFailure),
                status: 1 << 8,
                should_restart: true,
            },
        ];

        for (index, case) in cases.iter().enumerate() {
            let config = service_with_restart(case.name, case.restart);
            let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
            let mut registry =
                crate::process::initialize_pending_services(&[service_with_restart(
                    case.name,
                    case.restart,
                )]);
            let old_pid = 400 + index as libc::pid_t;
            let new_pid = 500 + index as libc::pid_t;
            registry.associate_pid(old_pid, case.name.to_string());
            registry.mark_starting(case.name);

            let mut spawn_count = 0;
            handle_exit_with_spawn(
                registry.handle_child_exit(old_pid, case.status).unwrap(),
                &coordinator,
                &mut registry,
                &mut |service, registry| {
                    spawn_count += 1;
                    crate::process::start_service_with(service, registry, |_service| {
                        Ok(new_pid as u32)
                    })
                },
            );

            assert_eq!(
                spawn_count,
                usize::from(case.should_restart),
                "{}",
                case.name
            );
            assert!(!registry.is_pid_associated(old_pid), "{}", case.name);
            if case.should_restart {
                assert_eq!(
                    registry.states()[case.name],
                    ServiceState::Ready,
                    "{}",
                    case.name
                );
                assert!(registry.is_pid_associated(new_pid), "{}", case.name);
            } else {
                assert!(
                    matches!(registry.states()[case.name], ServiceState::Exited(_)),
                    "{}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn restarted_service_handles_second_exit_and_tracks_new_pid() {
        let config = service_with_restart("base", Some(RestartPolicy::Always));
        let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
        let mut registry = crate::process::initialize_pending_services(&[service_with_restart(
            "base",
            Some(RestartPolicy::Always),
        )]);
        registry.associate_pid(600, "base".to_string());
        registry.mark_starting("base");

        handle_exit_with_spawn(
            registry.handle_child_exit(600, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| Ok(601))
            },
        );

        assert!(!registry.is_pid_associated(600));
        assert!(registry.is_pid_associated(601));
        assert_eq!(registry.states()["base"], ServiceState::Ready);

        handle_exit_with_spawn(
            registry.handle_child_exit(601, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| Ok(602))
            },
        );

        assert!(!registry.is_pid_associated(601));
        assert!(registry.is_pid_associated(602));
        assert_eq!(registry.states()["base"], ServiceState::Ready);
    }

    #[test]
    fn restart_spawn_failure_is_not_fatal() {
        let config = service_with_restart("base", Some(RestartPolicy::Always));
        let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
        let mut registry = crate::process::initialize_pending_services(&[service_with_restart(
            "base",
            Some(RestartPolicy::Always),
        )]);
        registry.associate_pid(700, "base".to_string());
        registry.mark_starting("base");

        handle_exit_with_spawn(
            registry.handle_child_exit(700, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| {
                    Err(std::io::Error::other("restart spawn failed"))
                })
            },
        );

        assert!(!registry.is_pid_associated(700));
        assert_eq!(registry.states()["base"], ServiceState::Failed);
    }

    #[test]
    fn delayed_restart_waits_until_due_without_immediate_spawn() {
        let config = service_with_supervision(
            "base",
            Some(RestartPolicy::Always),
            Some(Duration::from_secs(5)),
            None,
        );
        let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[service_with_supervision(
                "base",
                Some(RestartPolicy::Always),
                Some(Duration::from_secs(5)),
                None,
            )]);
        registry.associate_pid(800, "base".to_string());
        registry.mark_starting("base");
        let now = Instant::now();
        let mut spawn_count = 0;

        handle_exit_with_spawn_at(
            registry.handle_child_exit(800, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                spawn_count += 1;
                crate::process::start_service_with(service, registry, |_service| Ok(801))
            },
            now,
        );

        assert_eq!(spawn_count, 0);
        assert_eq!(registry.state("base"), Some(ServiceState::Restarting));
        assert!(registry.has_scheduled_restart("base"));

        for (elapsed_ms, expected_spawn_count) in [(4999, 0), (5000, 1)] {
            process_due_restarts(
                &coordinator,
                &mut registry,
                &mut |service, registry| {
                    spawn_count += 1;
                    crate::process::start_service_with(service, registry, |_service| Ok(801))
                },
                now + Duration::from_millis(elapsed_ms),
            );
            assert_eq!(spawn_count, expected_spawn_count);
        }

        assert_eq!(registry.state("base"), Some(ServiceState::Ready));
        assert!(registry.is_pid_associated(801));
    }

    #[test]
    fn multiple_services_schedule_independent_restarts_and_duplicates_are_ignored() {
        let base = service_with_supervision(
            "base",
            Some(RestartPolicy::Always),
            Some(Duration::from_secs(2)),
            None,
        );
        let worker = service_with_supervision(
            "worker",
            Some(RestartPolicy::Always),
            Some(Duration::from_secs(4)),
            None,
        );
        let coordinator = StartupCoordinator::prepare(&[base.clone(), worker.clone()]).unwrap();
        let mut registry = crate::process::initialize_pending_services(&[base, worker]);
        registry.associate_pid(900, "base".to_string());
        registry.associate_pid(901, "worker".to_string());
        registry.mark_starting("base");
        registry.mark_starting("worker");
        let now = Instant::now();

        handle_exit_with_spawn_at(
            registry.handle_child_exit(900, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |_, _| Ok(902),
            now,
        );
        handle_exit_with_spawn_at(
            registry.handle_child_exit(901, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |_, _| Ok(903),
            now,
        );

        assert!(registry.has_scheduled_restart("base"));
        assert!(registry.has_scheduled_restart("worker"));

        let duplicate = ScheduledRestart {
            due: now + Duration::from_secs(10),
            counts_as_unsuccessful_attempt: false,
        };
        assert!(!registry.schedule_restart("base", duplicate));
        assert_eq!(
            registry.next_scheduled_restart(),
            Some(now + Duration::from_secs(2))
        );

        let mut restarted = Vec::new();
        process_due_restarts(
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                restarted.push(service.name.clone());
                crate::process::start_service_with(service, registry, |_service| Ok(904))
            },
            now + Duration::from_secs(3),
        );
        assert_eq!(restarted, ["base"]);
        assert!(registry.has_scheduled_restart("worker"));
    }

    #[test]
    fn unsuccessful_attempt_counter_increments_on_due_restart_and_spawn_failure() {
        let config = service_with_supervision(
            "base",
            Some(RestartPolicy::Always),
            Some(Duration::from_millis(1)),
            Some(3),
        );
        let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[service_with_supervision(
                "base",
                Some(RestartPolicy::Always),
                Some(Duration::from_millis(1)),
                Some(3),
            )]);
        registry.associate_pid(910, "base".to_string());
        registry.mark_starting("base");
        let now = Instant::now();

        handle_exit_with_spawn_at(
            registry.handle_child_exit(910, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut |_, _| Ok(911),
            now,
        );
        assert_eq!(registry.restart_count("base"), 0);

        process_due_restarts(
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| {
                    Err(std::io::Error::other("spawn failed"))
                })
            },
            now + Duration::from_millis(2),
        );

        assert_eq!(registry.restart_count("base"), 1);
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
    }

    #[test]
    fn restart_limit_exhaustion_marks_service_failed_without_another_restart() {
        let config = service_with_supervision("base", Some(RestartPolicy::Always), None, Some(1));
        let coordinator = StartupCoordinator::prepare(&[config]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[service_with_supervision(
                "base",
                Some(RestartPolicy::Always),
                None,
                Some(1),
            )]);
        registry.associate_pid(920, "base".to_string());
        registry.mark_starting("base");

        let mut spawn_count = 0;
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            spawn_count += 1;
            crate::process::start_service_with(service, registry, |_service| Ok(921))
        };
        handle_exit_with_spawn(
            registry.handle_child_exit(920, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(registry.restart_count("base"), 1);
        assert_eq!(registry.state("base"), Some(ServiceState::Ready));

        handle_exit_with_spawn(
            registry.handle_child_exit(921, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
        assert_eq!(spawn_count, 1);
        assert!(!registry.is_pid_associated(921));
    }

    #[test]
    fn successful_exit_event_resets_restart_count_and_restores_the_full_limit() {
        let base = service_with_supervision("base", Some(RestartPolicy::Always), None, Some(2));
        let (coordinator, mut registry) = prepare(&[base]);
        let mut pid = 930;
        registry.associate_pid(pid, "base".to_string());
        registry.mark_starting("base");

        // (wait status, restart count afterwards, state afterwards)
        for (status, restart_count, state) in [
            (1 << 8, 1, ServiceState::Ready),
            (1 << 8, 2, ServiceState::Ready),
            (0, 0, ServiceState::Ready),
            (1 << 8, 1, ServiceState::Ready),
            (1 << 8, 2, ServiceState::Ready),
            (1 << 8, 2, ServiceState::Failed),
        ] {
            handle_exit_with_spawn(
                registry.handle_child_exit(pid, status).unwrap(),
                &coordinator,
                &mut registry,
                &mut |service, registry| {
                    pid += 1;
                    crate::process::start_service_with(service, registry, |_service| Ok(pid as u32))
                },
            );
            assert_eq!(registry.restart_count("base"), restart_count);
            assert_eq!(registry.state("base"), Some(state));
        }
    }

    /// Allows `burst` start attempts within ten seconds.
    fn with_start_limit(
        mut service: crate::config::ServiceConfig,
        burst: u16,
    ) -> crate::config::ServiceConfig {
        let interval = Duration::from_secs(10);
        service.supervision.start_limit = Some(StartLimit { interval, burst });
        service
    }

    /// Starts services on a simulated clock, which begins now and counts milliseconds. Each
    /// entry of `exits` then ends the current run of a service: when, which service, and with
    /// which wait status. Returns all starts and the registry at the time `end`.
    fn simulate(
        services: &[crate::config::ServiceConfig],
        exits: &[(u64, &str, libc::c_int)],
        end: u64,
    ) -> (Vec<String>, ServiceRegistry) {
        let (coordinator, mut registry) = prepare(services);
        // Every run of a service has the same PID.
        let pid = |name: &str| {
            let position = services.iter().position(|service| service.name == name);
            position.unwrap() as u32 + 1
        };
        let boot = Instant::now();
        let now = Cell::new(boot);
        let mut starts = Vec::new();
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            let spawn = |service: &crate::config::ServiceConfig| {
                let time = (now.get() - boot).as_millis();
                starts.push(format!("{} at {time}", service.name));
                Ok(pid(&service.name))
            };
            crate::process::start_service_with_at(service, registry, spawn, now.get())
        };

        while coordinator
            .start_next_eligible_with_spawn(&mut registry, &mut spawn)
            .unwrap()
        {}

        let exits = exits
            .iter()
            .map(|&(time, name, status)| (time, Some((name, status))));
        for (time, exit) in exits.chain([(end, None)]) {
            let time = boot + Duration::from_millis(time);
            while let Some(due) = registry.next_scheduled_restart().filter(|due| *due <= time) {
                now.set(due);
                process_due_restarts(&coordinator, &mut registry, &mut spawn, due);
            }

            now.set(time);
            if let Some((name, status)) = exit {
                let exit = registry.handle_child_exit(pid(name) as libc::pid_t, status);
                handle_exit_with_spawn_at(
                    exit.unwrap(),
                    &coordinator,
                    &mut registry,
                    &mut spawn,
                    time,
                );
            }
        }
        (starts, registry)
    }

    #[test]
    fn rapid_restarts_end_at_the_start_limit_whatever_the_exit_status() {
        let base = service_with_restart("base", Some(RestartPolicy::Always));
        let limited = [with_start_limit(base.clone(), 3)];
        let unlimited = [base];

        for status in [0, 1 << 8, libc::SIGSEGV] {
            // The initial start counts as well. The third one is still allowed.
            for (exits, state) in [(2, ServiceState::Ready), (3, ServiceState::Failed)] {
                let exits = vec![(0, "base", status); exits];
                let (starts, registry) = simulate(&limited, &exits, 0);
                assert_eq!(starts.len(), 3);
                assert_eq!(registry.state("base"), Some(state));
            }

            let (starts, _registry) = simulate(&unlimited, &[(0, "base", status); 1000], 0);
            assert_eq!(starts.len(), 1001);
        }
    }

    #[test]
    fn starts_are_allowed_again_after_the_interval_unless_the_service_is_failed() {
        let base = service_with_restart("base", Some(RestartPolicy::Always));
        let base = [with_start_limit(base, 2)];

        // At each exit, only one of the starts is less than ten seconds old.
        let exits = [4_000, 10_000, 14_000].map(|time| (time, "base", 0));
        let (starts, _registry) = simulate(&base, &exits, 14_000);
        assert_eq!(
            starts,
            [
                "base at 0",
                "base at 4000",
                "base at 10000",
                "base at 14000"
            ]
        );

        // Here, both are at the second exit. The service is not started again an hour later.
        let exits = [4_000, 9_999].map(|time| (time, "base", 0));
        let (starts, registry) = simulate(&base, &exits, 3_600_000);
        assert_eq!(starts, ["base at 0", "base at 4000"]);
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
    }

    #[test]
    fn start_limit_is_checked_when_the_restart_delay_is_over() {
        let delayed = |seconds| {
            let delay = Some(Duration::from_secs(seconds));
            let base = service_with_supervision("base", Some(RestartPolicy::Always), delay, None);
            [with_start_limit(base, 2)]
        };

        // The first run ends at once, so the second one starts after four seconds.
        for (second_exit, end, starts, state) in [
            // The initial start still counts at the exit, but not when the restart is due.
            (6_000, 10_000, 3, ServiceState::Ready),
            // It still counts when the restart is due. Until then, the service waits.
            (5_999, 9_998, 2, ServiceState::Restarting),
            (5_999, 9_999, 2, ServiceState::Failed),
        ] {
            let exits = [(0, "base", 0), (second_exit, "base", 0)];
            let (actual_starts, registry) = simulate(&delayed(4), &exits, end);
            assert_eq!(actual_starts.len(), starts);
            assert_eq!(registry.state("base"), Some(state));
        }

        // This delay alone keeps the starts within the limit, even if every run ends at once.
        let exits: Vec<_> = (0..100).map(|run| (run * 5_000, "base", 0)).collect();
        let (starts, _registry) = simulate(&delayed(5), &exits, 500_000);
        assert_eq!(starts.len(), 101);
    }

    #[test]
    fn restart_limit_and_start_limit_count_separately() {
        let base = service_with_supervision("base", Some(RestartPolicy::Always), None, Some(2));

        for (burst, exit_codes, state) in [
            // RestartLimit counts consecutive failures, so the success resets its count.
            (100, vec![1, 1, 0, 1, 1], ServiceState::Ready),
            (100, vec![1, 1, 0, 1, 1, 1], ServiceState::Failed),
            // The success does not reset the start attempts.
            (5, vec![1, 1, 0, 1, 1], ServiceState::Failed),
            // Here, RestartLimit is exceeded first.
            (5, vec![1, 1, 1], ServiceState::Failed),
        ] {
            let exits: Vec<_> = exit_codes
                .iter()
                .map(|code| (0, "base", code << 8))
                .collect();
            let (_starts, registry) = simulate(&[with_start_limit(base.clone(), burst)], &exits, 0);
            assert_eq!(
                registry.state("base"),
                Some(state),
                "burst {burst}, exit codes {exit_codes:?}"
            );
        }

        // RestartLimit has no time window, so the end of StartLimitInterval does not reset it.
        let exits = [20_000, 40_000, 60_000].map(|time| (time, "base", 1 << 8));
        let (_starts, registry) = simulate(&[with_start_limit(base, 1)], &exits, 60_000);
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
    }

    #[test]
    fn start_limits_are_independent_and_trigger_on_failure_once() {
        let one = service_with_on_failure("one", &["recovery"], Some(RestartPolicy::Always), None);
        let two = service_with_restart("two", Some(RestartPolicy::Always));
        let services = [
            with_start_limit(one, 2),
            with_start_limit(two, 3),
            service("recovery"),
        ];

        // Both services exit successfully twice. That is once too often for "one".
        let exits = [(1, "one", 0), (2, "two", 0), (3, "one", 0), (4, "two", 0)];
        let (starts, registry) = simulate(&services, &exits, 4);
        assert_eq!(
            starts,
            [
                "one at 0",
                "two at 0",
                "one at 1",
                "two at 2",
                "recovery at 3",
                "two at 4"
            ]
        );
        assert_eq!(registry.state("one"), Some(ServiceState::Failed));
        assert_eq!(registry.state("two"), Some(ServiceState::Ready));
    }

    #[test]
    fn unrepresentable_restart_deadline_fails_the_service_instead_of_restarting_it() {
        let mut base =
            service_with_on_failure("base", &["recovery"], Some(RestartPolicy::Always), None);
        base.supervision.restart_delay = Some(Duration::MAX);
        let (coordinator, mut registry) = prepare(&[base, service("recovery")]);
        registry.associate_pid(940, "base".to_string());
        registry.mark_starting("base");

        let mut spawned = Vec::new();
        handle_exit_with_spawn(
            registry.handle_child_exit(940, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                spawned.push(service.name.clone());
                crate::process::start_service_with(service, registry, |_service| Ok(941))
            },
        );

        assert_eq!(spawned, ["recovery"]);
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
        assert!(!registry.has_scheduled_restart("base"));
    }

    #[test]
    fn on_failure_event_loop_integration() {
        let base = service_with_on_failure(
            "base",
            &["recovery"],
            Some(RestartPolicy::OnFailure),
            Some(1),
        );
        let (coordinator, mut registry) = prepare(&[base, service("recovery")]);
        let (tx, rx) = std::sync::mpsc::channel();
        let exit_unsuccessfully = |pid| {
            let status = 1 << 8;
            tx.send((pid, status)).unwrap();
        };

        // Returns the spawned services and whether the startup step made progress.
        let mut pid = 100;
        let mut exited = ExitedChildren::default();
        let mut pass = |registry: &mut ServiceRegistry| {
            let mut spawned = Vec::new();
            let made_progress = run_pass(
                &mut |registry| reap_next(&rx, registry),
                &mut exited,
                &coordinator,
                registry,
                &mut true,
                &mut |service, registry| {
                    pid += 1;
                    spawned.push(service.name.clone());
                    crate::process::start_service_with(service, registry, |_service| Ok(pid))
                },
            );
            (spawned.join(" "), made_progress)
        };

        // Normal startup starts only "base".
        assert_eq!(pass(&mut registry), ("base".to_string(), true));
        assert_eq!(pass(&mut registry), (String::new(), false));

        // The first unsuccessful exit only restarts it.
        exit_unsuccessfully(101);
        assert_eq!(pass(&mut registry), ("base".to_string(), false));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Pending));

        // The second one is final and starts the target, without a startup step.
        exit_unsuccessfully(102);
        assert_eq!(pass(&mut registry), ("recovery".to_string(), false));
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));

        assert_eq!(pass(&mut registry), (String::new(), false));
    }

    #[test]
    fn on_failure_target_starts_once_when_its_service_becomes_failed() {
        let base = service_with_on_failure("base", &["recovery"], None, None);
        let recovery = service("recovery");
        let coordinator = StartupCoordinator::prepare(&[base.clone(), recovery]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[base.clone(), service("recovery")]);

        let spawn_names = Rc::new(RefCell::new(Vec::new()));
        let spawn_names_for_closure = Rc::clone(&spawn_names);
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            spawn_names_for_closure
                .borrow_mut()
                .push(service.name.clone());
            crate::process::start_service_with(service, registry, |_service| Ok(1000))
        };

        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);
        assert!(!spawn_names.borrow().contains(&"recovery".to_string()));

        registry.mark_failed("base");
        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);
        assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));
        assert_eq!(
            spawn_names
                .borrow()
                .iter()
                .filter(|name| *name == "recovery")
                .count(),
            1
        );

        registry.mark_failed("base");
        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);
        assert_eq!(
            spawn_names
                .borrow()
                .iter()
                .filter(|name| *name == "recovery")
                .count(),
            1
        );
    }

    #[test]
    fn multiple_on_failure_targets_are_attempted_independently() {
        let base = service_with_on_failure("base", &["one", "two"], None, None);
        let one = service("one");
        let two = service("two");
        let coordinator = StartupCoordinator::prepare(&[base.clone(), one, two]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[base, service("one"), service("two")]);

        let mut attempts = Vec::new();
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            attempts.push(service.name.clone());
            if service.name == "one" {
                crate::process::start_service_with(service, registry, |_service| {
                    Err(std::io::Error::other("one failed to start"))
                })
            } else {
                crate::process::start_service_with(service, registry, |_service| Ok(1001))
            }
        };

        registry.mark_failed("base");
        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);

        assert!(attempts.contains(&"one".to_string()));
        assert!(attempts.contains(&"two".to_string()));
        assert_eq!(registry.state("one"), Some(ServiceState::Failed));
        assert_eq!(registry.state("two"), Some(ServiceState::Ready));
    }

    #[test]
    fn restart_limit_exhaustion_starts_on_failure_but_restart_delay_does_not() {
        let mut base = service_with_on_failure(
            "base",
            &["recovery"],
            Some(RestartPolicy::OnFailure),
            Some(1),
        );
        base.supervision.restart_delay = Some(Duration::from_secs(5));
        let recovery = service("recovery");
        let coordinator = StartupCoordinator::prepare(&[base.clone(), recovery]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[base.clone(), service("recovery")]);
        registry.associate_pid(1100, "base".to_string());
        registry.mark_starting("base");

        let recovery_spawns = Rc::new(Cell::new(0));
        let recovery_spawns_for_closure = Rc::clone(&recovery_spawns);
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            if service.name == "recovery" {
                recovery_spawns_for_closure.set(recovery_spawns_for_closure.get() + 1);
            }
            crate::process::start_service_with(service, registry, |_service| Ok(1101))
        };

        let now = Instant::now();
        handle_exit_with_spawn_at(
            registry.handle_child_exit(1100, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut spawn,
            now,
        );
        assert_eq!(registry.state("base"), Some(ServiceState::Restarting));
        assert_eq!(recovery_spawns.get(), 0);

        process_due_restarts(
            &coordinator,
            &mut registry,
            &mut spawn,
            now + Duration::from_secs(5),
        );
        assert_eq!(registry.state("base"), Some(ServiceState::Ready));
        assert_eq!(recovery_spawns.get(), 0);

        handle_exit_with_spawn(
            registry.handle_child_exit(1101, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));
        assert_eq!(recovery_spawns.get(), 1);
    }

    #[test]
    fn successful_exit_and_running_target_do_not_trigger_duplicate_starts() {
        let base =
            service_with_on_failure("base", &["recovery"], Some(RestartPolicy::OnFailure), None);
        let recovery = service("recovery");
        let coordinator = StartupCoordinator::prepare(&[base.clone(), recovery]).unwrap();
        let mut registry =
            crate::process::initialize_pending_services(&[base.clone(), service("recovery")]);

        let spawn_count = Rc::new(Cell::new(0));
        let spawn_count_for_closure = Rc::clone(&spawn_count);
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            spawn_count_for_closure.set(spawn_count_for_closure.get() + 1);
            crate::process::start_service_with(service, registry, |_service| Ok(1200))
        };

        registry.associate_pid(1199, "base".to_string());
        registry.mark_starting("base");
        handle_exit_with_spawn(
            registry.handle_child_exit(1199, 0).unwrap(),
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(spawn_count.get(), 0);

        crate::process::start_service_with(&service("recovery"), &mut registry, |_service| {
            Ok(1201)
        })
        .unwrap();
        registry.mark_failed("base");
        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);
        assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));
        assert_eq!(spawn_count.get(), 0);
    }

    #[test]
    fn missing_target_and_unsatisfied_requires_are_handled_gracefully() {
        let base = service_with_on_failure("base", &["missing", "dependent", "other"], None, None);
        let mut dependent = service("dependent");
        dependent.startup.requires = vec!["required".to_string()];
        let (coordinator, mut registry) =
            prepare(&[base, dependent, service("required"), service("other")]);

        registry.mark_failed("base");
        let mut attempts = Vec::new();
        process_failed_transitions_with_spawn(
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                attempts.push(service.name.clone());
                crate::process::start_service_with(service, registry, |service| {
                    if service.name == "required" {
                        Err(std::io::Error::other("required failed"))
                    } else {
                        Ok(1300)
                    }
                })
            },
        );

        assert_eq!(attempts, ["required", "other"]);
        assert_eq!(registry.state("dependent"), Some(ServiceState::Failed));
        assert_eq!(registry.state("other"), Some(ServiceState::Ready));
    }

    #[test]
    fn target_failure_can_trigger_its_own_on_failure_recursively() {
        let mut outer = service("outer");
        outer.supervision.on_failure = vec!["recovery".to_string()];
        let mut recovery = service("recovery");
        recovery.supervision.on_failure = vec!["alert".to_string()];
        let alert = service("alert");
        let coordinator = StartupCoordinator::prepare(&[outer.clone(), recovery, alert]).unwrap();
        let mut registry = crate::process::initialize_pending_services(&[
            outer,
            service("recovery"),
            service("alert"),
        ]);

        let mut spawn_names = Vec::new();
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            spawn_names.push(service.name.clone());
            if service.name == "recovery" {
                crate::process::start_service_with(service, registry, |_service| {
                    Err(std::io::Error::other("recovery failed"))
                })
            } else {
                crate::process::start_service_with(service, registry, |_service| Ok(1400))
            }
        };

        registry.mark_failed("outer");
        process_failed_transitions_with_spawn(&coordinator, &mut registry, &mut spawn);

        assert!(spawn_names.contains(&"recovery".to_string()));
        assert!(spawn_names.contains(&"alert".to_string()));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Failed));
        assert_eq!(registry.state("alert"), Some(ServiceState::Ready));
    }

    /// Runs normal startup until it makes no more progress, like `run` does.
    /// Services in `broken` fail to spawn. Returns the names of all attempts.
    fn start_all(
        coordinator: &StartupCoordinator,
        registry: &mut ServiceRegistry,
        broken: &[&str],
    ) -> Vec<String> {
        let mut attempts = Vec::new();
        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            attempts.push(service.name.clone());
            let pid = 2000 + attempts.len() as u32;
            crate::process::start_service_with(service, registry, |service| {
                if broken.contains(&service.name.as_str()) {
                    Err(std::io::Error::other("broken"))
                } else {
                    Ok(pid)
                }
            })
        };

        loop {
            process_failed_transitions_with_spawn(coordinator, registry, &mut spawn);
            if !coordinator
                .start_next_eligible_with_spawn(registry, &mut spawn)
                .unwrap()
            {
                return attempts;
            }
        }
    }

    fn prepare(
        configurations: &[crate::config::ServiceConfig],
    ) -> (StartupCoordinator, ServiceRegistry) {
        let coordinator = StartupCoordinator::prepare(configurations).unwrap();
        let registry = coordinator.initialize_registry(&[]);
        (coordinator, registry)
    }

    #[test]
    fn on_failure_only_target_waits_for_the_final_failure() {
        let base = service_with_on_failure(
            "base",
            &["recovery"],
            Some(RestartPolicy::OnFailure),
            Some(0),
        );
        let mut recovery = service("recovery");
        recovery.startup.after = vec!["base".to_string()];
        let (coordinator, mut registry) = prepare(&[base, recovery]);

        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["base"]);
        assert_eq!(registry.state("recovery"), Some(ServiceState::Pending));

        handle_exit_with_spawn(
            registry.handle_child_exit(2001, 1 << 8).unwrap(),
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                assert_eq!(service.name, "recovery");
                crate::process::start_service_with(service, registry, |_service| Ok(2100))
            },
        );
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));
        assert!(start_all(&coordinator, &mut registry, &[]).is_empty());
    }

    #[test]
    fn on_failure_target_pulled_in_by_an_active_service_starts_normally() {
        let base = service_with_on_failure("base", &["recovery"], None, None);
        let mut ordered = service("ordered");
        ordered.startup.after = vec!["recovery".to_string()];
        for wants in [false, true] {
            let mut web = service("web");
            let pulled_in = vec!["recovery".to_string()];
            if wants {
                web.startup.wants = pulled_in;
            } else {
                web.startup.requires = pulled_in;
            }
            let (coordinator, mut registry) =
                prepare(&[web, base.clone(), ordered.clone(), service("recovery")]);

            assert_eq!(
                start_all(&coordinator, &mut registry, &[]),
                ["base", "recovery", "ordered", "web"]
            );
        }
    }

    #[test]
    fn on_failure_target_required_only_by_a_waiting_target_also_waits() {
        let base = service_with_on_failure("base", &["recovery", "helper"], None, None);
        let mut recovery = service("recovery");
        recovery.startup.requires = vec!["helper".to_string()];
        let (coordinator, mut registry) = prepare(&[base, recovery, service("helper")]);

        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["base"]);

        registry.mark_failed("base");
        assert_eq!(
            start_all(&coordinator, &mut registry, &[]),
            ["helper", "recovery"]
        );
    }

    #[test]
    fn ordering_alone_does_not_activate_an_on_failure_target() {
        let base = service_with_on_failure("base", &["cleanup", "recovery"], None, None);
        let mut application = service("application");
        application.startup.after = vec!["recovery".to_string()];
        let mut cleanup = service("cleanup");
        cleanup.startup.before = vec!["application".to_string()];
        let (coordinator, mut registry) =
            prepare(&[application, base, cleanup, service("recovery")]);

        let mut started = start_all(&coordinator, &mut registry, &[]);
        started.sort();
        assert_eq!(started, ["application", "base"]);
        assert_eq!(registry.state("cleanup"), Some(ServiceState::Pending));
        assert_eq!(registry.state("recovery"), Some(ServiceState::Pending));
    }

    #[test]
    fn ordering_cycle_member_does_not_activate_an_on_failure_target_it_wants() {
        // "first" and "second" are rejected for their ordering cycle. "base" is healthy.
        let base = service_with_on_failure("base", &["recovery"], None, None);
        let mut first = service("first");
        first.startup.after = vec!["second".to_string()];
        first.startup.wants = vec!["recovery".to_string()];
        let mut second = service_with_on_failure("second", &["alert"], None, None);
        second.startup.after = vec!["first".to_string()];

        for (wants, expected) in [
            (false, vec!["alert", "base"]),
            (true, vec!["alert", "application", "base"]),
        ] {
            let mut application = service("application");
            let pulled_in = vec!["first".to_string()];
            if wants {
                application.startup.wants = pulled_in;
            } else {
                application.startup.requires = pulled_in;
            }
            let (coordinator, mut registry) = prepare(&[
                application,
                base.clone(),
                first.clone(),
                second.clone(),
                service("recovery"),
                service("alert"),
            ]);

            // The rejected services are Failed, so their own targets do start.
            assert_eq!(start_all(&coordinator, &mut registry, &[]), expected);
            assert_eq!(registry.state("recovery"), Some(ServiceState::Pending));

            registry.mark_failed("base");
            assert_eq!(start_all(&coordinator, &mut registry, &[]), ["recovery"]);
        }
    }

    #[test]
    fn triggered_on_failure_targets_keep_their_ordering() {
        let base = service_with_on_failure("base", &["second", "first"], None, None);
        let mut second = service("second");
        second.startup.after = vec!["first".to_string()];
        let (coordinator, mut registry) = prepare(&[base, second, service("first")]);

        assert_eq!(
            start_all(&coordinator, &mut registry, &["base"]),
            ["base", "first", "second"]
        );
    }

    #[test]
    fn on_failure_targets_are_each_attempted_once_even_if_one_fails_to_spawn() {
        let base = service_with_on_failure("base", &["broken", "one", "two"], None, None);
        let (coordinator, mut registry) =
            prepare(&[base, service("broken"), service("one"), service("two")]);

        assert_eq!(
            start_all(&coordinator, &mut registry, &["base", "broken"]),
            ["base", "broken", "one", "two"]
        );
        assert_eq!(registry.state("broken"), Some(ServiceState::Failed));
        assert_eq!(registry.state("one"), Some(ServiceState::Ready));
        assert_eq!(registry.state("two"), Some(ServiceState::Ready));
    }

    #[test]
    fn on_failure_target_start_result_distinguishes_success_from_failure() {
        let base = service_with_on_failure("base", &["broken", "recovery"], None, None);
        let (coordinator, mut registry) = prepare(&[base, service("broken"), service("recovery")]);
        registry.mark_failed("base");

        // The event loop logs a start only for Ok(true).
        let error = coordinator
            .start_on_failure_target_with_spawn(
                "broken",
                &mut registry,
                &mut |service, registry| {
                    crate::process::start_service_with(service, registry, |_service| {
                        Err(std::io::Error::other("no such executable"))
                    })
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("no such executable"));

        let mut spawn = |service: &crate::config::ServiceConfig, registry: &mut ServiceRegistry| {
            crate::process::start_service_with(service, registry, |_service| Ok(2200))
        };
        for expected in [true, false] {
            let started = coordinator
                .start_on_failure_target_with_spawn("recovery", &mut registry, &mut spawn)
                .unwrap();
            assert_eq!(started, expected);
        }
    }

    #[test]
    fn dependent_of_a_rejected_service_triggers_its_on_failure_once() {
        let mut application = service_with_on_failure("application", &["recovery"], None, None);
        application.startup.requires = vec!["base".to_string()];
        let mut base = service("base");
        base.startup.requires = vec!["missing".to_string()];
        let (coordinator, mut registry) = prepare(&[application, base, service("recovery")]);

        assert_eq!(start_all(&coordinator, &mut registry, &[]), ["recovery"]);
        assert_eq!(registry.state("application"), Some(ServiceState::Failed));
        assert_eq!(registry.state("base"), Some(ServiceState::Failed));
    }

    #[test]
    fn continuous_exit_events_do_not_starve_startup_or_due_restarts() {
        let looping = service_with_restart("looping", Some(RestartPolicy::Always));
        let delayed = service_with_restart("delayed", Some(RestartPolicy::Always));
        let (coordinator, mut registry) =
            prepare(&[looping, delayed, service("one"), service("two")]);
        let (tx, rx) = std::sync::mpsc::channel();

        // "looping" is running and has just exited, "delayed" is due for a restart.
        registry.associate_pid(3000, "looping".to_string());
        registry.mark_starting("looping");
        tx.send((3000, 0)).unwrap();
        registry.schedule_restart(
            "delayed",
            ScheduledRestart {
                due: Instant::now(),
                counts_as_unsuccessful_attempt: false,
            },
        );

        let mut startup_active = true;
        let mut pid = 3000;
        let mut orphans = 0;
        let mut exited = ExitedChildren::default();
        let mut spawned = Vec::new();
        for _pass in 0..2 {
            let made_progress = run_pass(
                &mut |registry| {
                    // The services leave orphans behind as well. Whenever the event loop
                    // looks for exited children, it finds some more.
                    let exit = reap_next(&rx, registry)?;
                    if exit.is_none() {
                        orphans += 1;
                        let orphan = ExitedChild {
                            pid: 1,
                            service: None,
                        };
                        return Ok((orphans % 10 != 0).then_some(orphan));
                    }
                    Ok(exit)
                },
                &mut exited,
                &coordinator,
                &mut registry,
                &mut startup_active,
                &mut |service, registry| {
                    pid += 1;
                    assert!(pid < 4000, "exit events are starving other work");
                    if service.name == "looping" {
                        // The new process exits before the event loop continues.
                        tx.send((pid, 0)).unwrap();
                    } else {
                        spawned.push(service.name.clone());
                    }
                    crate::process::start_service_with(service, registry, |_service| Ok(pid as u32))
                },
            );
            assert!(made_progress);
        }

        assert_eq!(spawned, ["delayed", "one", "two"]);
        assert!(
            !exited.services.is_empty(),
            "the event stream must not have ended"
        );
    }

    #[test]
    fn services_exit_and_restart_while_the_console_is_blocked() {
        use crate::console::{MAX_WAITING, QUEUE, write_messages};
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixStream,
        };

        // Nothing more fits into this console until somebody reads from the other end.
        let (mut console, other_end) = UnixStream::pair().unwrap();
        console.set_nonblocking(true).unwrap();
        while console.write(&[b'.'; 4096]).is_ok() {}
        console.set_nonblocking(false).unwrap();
        std::thread::spawn(move || write_messages(&QUEUE, move || console.try_clone()));

        // This runs on another thread, so that the test fails if the event loop is blocked.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let service = service_with_restart("restless", Some(RestartPolicy::Always));
            let (coordinator, mut registry) = prepare(&[service]);
            let (tx, rx) = std::sync::mpsc::channel();
            let mut exited = ExitedChildren::default();
            let mut pid = 0;
            // Each run causes two messages, so there are far more than can wait.
            while pid < MAX_WAITING as libc::pid_t {
                run_pass(
                    &mut |registry| reap_next(&rx, registry),
                    &mut exited,
                    &coordinator,
                    &mut registry,
                    &mut true,
                    &mut |service, registry| {
                        // The new process exits before the event loop continues.
                        pid += 1;
                        tx.send((pid, 0)).unwrap();
                        crate::process::start_service_with(service, registry, |_service| {
                            Ok(pid as u32)
                        })
                    },
                );
            }
            done.send(()).unwrap();
        });
        let result = finished.recv_timeout(Duration::from_secs(10));

        // From now on, the console works, so that no other test can be blocked by it either.
        let (arrived, arrival) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut missing = vec!["Service restless (PID ", "Restarting restless with PID "];
            for line in BufReader::new(other_end).lines().map_while(Result::ok) {
                missing.retain(|start| !line.starts_with(start));
                if missing.is_empty() {
                    let _ = arrived.send(());
                }
            }
        });

        assert_eq!(result, Ok(()), "the event loop is blocked");
        let result = arrival.recv_timeout(Duration::from_secs(10));
        assert_eq!(result, Ok(()), "some of its messages go somewhere else");
    }

    #[test]
    fn hundreds_of_services_that_exit_together_are_all_reaped_and_then_restarted() {
        let count = 300;
        let services = (0..count)
            .map(|index| {
                service_with_restart(&format!("service-{index}"), Some(RestartPolicy::Always))
            })
            .collect::<Vec<_>>();
        let (coordinator, mut registry) = prepare(&services);
        let (tx, rx) = std::sync::mpsc::channel();
        for (index, service) in services.iter().enumerate() {
            let pid = 5000 + index as libc::pid_t;
            registry.associate_pid(pid, service.name.clone());
            registry.mark_starting(&service.name);
            tx.send((pid, 0)).unwrap();
        }

        let mut restarted = 0;
        let continue_at_once = run_pass(
            &mut |registry| reap_next(&rx, registry),
            &mut ExitedChildren::default(),
            &coordinator,
            &mut registry,
            &mut true,
            &mut |service, registry| {
                assert!(rx.try_recv().is_err(), "a service is still a zombie");
                let pid = 6000 + restarted;
                restarted += 1;
                crate::process::start_service_with(service, registry, |_service| Ok(pid))
            },
        );

        assert_eq!(restarted, count);
        assert!(!continue_at_once);
    }

    #[test]
    fn exits_during_a_pass_are_handled_in_the_next_one() {
        let services =
            ["a", "b"].map(|name| service_with_restart(name, Some(RestartPolicy::Always)));
        let (coordinator, mut registry) = prepare(&services);
        let (tx, rx) = std::sync::mpsc::channel();
        for (pid, service) in (1..).zip(&services) {
            registry.associate_pid(pid, service.name.clone());
            registry.mark_starting(&service.name);
            tx.send((pid, 0)).unwrap();
        }

        let mut pid = 2;
        let mut exited = ExitedChildren::default();
        let passes = [(); 2].map(|()| {
            let mut restarted = String::new();
            let continue_at_once = run_pass(
                &mut |registry| reap_next(&rx, registry),
                &mut exited,
                &coordinator,
                &mut registry,
                &mut false,
                &mut |service, registry| {
                    pid += 1;
                    if service.name == "a" && pid == 3 {
                        // It exits again at once, and is reaped before "b" is restarted.
                        tx.send((pid, 0)).unwrap();
                    }
                    restarted += &service.name;
                    crate::process::start_service_with(service, registry, |_service| Ok(pid as u32))
                },
            );
            (restarted, continue_at_once)
        });

        // No further SIGCHLD announces the second exit of "a".
        assert_eq!(passes, [("ab".to_string(), true), ("a".to_string(), false)]);
    }

    #[test]
    fn waits_last_until_the_next_restart_but_at_most_a_minute() {
        let now = Instant::now();
        let due_in = |seconds| Some(now + Duration::from_secs(seconds));

        assert_eq!(wait_timeout(None, now), Duration::from_secs(60));
        assert_eq!(wait_timeout(due_in(5), now), Duration::from_secs(5));
        assert_eq!(wait_timeout(due_in(3600), now), Duration::from_secs(60));

        let later = now + Duration::from_secs(9);
        assert_eq!(wait_timeout(due_in(5), later), Duration::ZERO);
    }

    #[test]
    fn disconnected_channel_does_not_make_the_event_loop_spin() {
        let (wake, wakeups) = std::sync::mpsc::sync_channel(1);
        wake.try_send(()).unwrap();
        drop(wake);
        let time_waited = |timeout| {
            let start = Instant::now();
            wait_for_wakeup(&wakeups, timeout);
            start.elapsed()
        };

        // The last wake-up still arrives. After that, every wait takes its full time.
        assert!(time_waited(Duration::from_secs(60)) < Duration::from_secs(30));
        for _wait in 0..2 {
            let timeout = Duration::from_millis(5);
            assert!(time_waited(timeout) >= timeout);
        }
    }

    #[test]
    fn startup_and_scheduled_restarts_continue_without_child_exits() {
        let delayed = service_with_restart("delayed", Some(RestartPolicy::Always));
        let (coordinator, mut registry) = prepare(&[delayed, service("other")]);
        registry.schedule_restart(
            "delayed",
            ScheduledRestart {
                due: Instant::now(),
                counts_as_unsuccessful_attempt: false,
            },
        );

        assert!(run_pass(
            &mut |_registry| Ok(None),
            &mut ExitedChildren::default(),
            &coordinator,
            &mut registry,
            &mut true,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| Ok(6000))
            },
        ));

        assert_eq!(registry.state("delayed"), Some(ServiceState::Ready));
        assert_eq!(registry.state("other"), Some(ServiceState::Ready));
    }

    #[test]
    fn restarted_services_that_swap_their_pids_keep_their_own_exits() {
        let (coordinator, mut registry) = prepare(
            &["a", "b"].map(|name| service_with_restart(name, Some(RestartPolicy::Always))),
        );
        for (pid, name) in [(1, "a"), (2, "b")] {
            registry.associate_pid(pid, name.to_string());
            registry.mark_starting(name);
        }
        let (tx, rx) = std::sync::mpsc::channel();

        // Both exit together, so both PIDs are free when the services are restarted.
        // The kernel gives each service the PID that the other one had.
        tx.send((1, 0)).unwrap();
        tx.send((2, 0)).unwrap();
        let mut spawned = Vec::new();
        run_pass(
            &mut |registry| reap_next(&rx, registry),
            &mut ExitedChildren::default(),
            &coordinator,
            &mut registry,
            &mut false,
            &mut |service, registry| {
                let pid = if service.name == "a" { 2 } else { 1 };
                spawned.push((service.name.clone(), pid));
                crate::process::start_service_with(service, registry, |_service| Ok(pid))
            },
        );
        assert_eq!(spawned, [("a".to_string(), 2), ("b".to_string(), 1)]);

        // PID 2 now belongs to "a".
        tx.send((2, 0)).unwrap();
        run_pass(
            &mut |registry| reap_next(&rx, registry),
            &mut ExitedChildren::default(),
            &coordinator,
            &mut registry,
            &mut false,
            &mut |service, registry| {
                assert_eq!(service.name, "a");
                crate::process::start_service_with(service, registry, |_service| Ok(3))
            },
        );
        assert!(registry.is_pid_associated(1));
        assert!(!registry.is_pid_associated(2));
        assert!(registry.is_pid_associated(3));
    }

    #[test]
    fn exited_children_are_all_reaped_before_a_service_is_restarted() {
        let (coordinator, mut registry) =
            prepare(&[service_with_restart("base", Some(RestartPolicy::Always))]);
        registry.associate_pid(2000, "base".to_string());
        registry.mark_starting("base");
        let (tx, rx) = std::sync::mpsc::channel();
        // The other PIDs belong to processes that "base" has started itself.
        for pid in 1..=5000 {
            tx.send((pid, 0)).unwrap();
        }

        let mut restarts = 0;
        let mut exited = ExitedChildren::default();
        let continue_at_once = run_pass(
            &mut |registry| reap_next(&rx, registry),
            &mut exited,
            &coordinator,
            &mut registry,
            &mut false,
            &mut |service, registry| {
                restarts += 1;
                assert!(rx.try_recv().is_err(), "an orphan is still a zombie");
                crate::process::start_service_with(service, registry, |_service| Ok(5001))
            },
        );

        assert_eq!(restarts, 1);
        assert_eq!(exited.orphans, 4999);
        // Orphans that wait for their report must not keep the event loop busy.
        assert!(!continue_at_once);
    }

    #[test]
    fn nothing_is_started_while_an_exited_child_is_left() {
        let restarting = service_with_restart("restarting", Some(RestartPolicy::Always));
        let failing = service_with_on_failure(
            "failing",
            &["recovery"],
            Some(RestartPolicy::OnFailure),
            Some(0),
        );
        let due = service_with_restart("due", Some(RestartPolicy::Always));
        let (coordinator, mut registry) = prepare(&[
            restarting,
            failing,
            service("recovery"),
            due,
            service("new"),
        ]);
        let (tx, rx) = std::sync::mpsc::channel();
        for (pid, name) in [(1, "restarting"), (2, "failing")] {
            registry.associate_pid(pid, name.to_string());
            registry.mark_starting(name);
            tx.send((pid, 1 << 8)).unwrap();
        }
        let scheduled = ScheduledRestart {
            due: Instant::now(),
            counts_as_unsuccessful_attempt: false,
        };
        registry.schedule_restart("due", scheduled);

        let mut started = Vec::new();
        let mut pass_has_begun = false;
        let mut exited = ExitedChildren::default();
        run_pass(
            &mut |registry| {
                let exit = reap_next(&rx, registry)?;
                if exit.is_none() && !pass_has_begun {
                    // One more process exits before the first service is started.
                    pass_has_begun = true;
                    tx.send((3, 0)).unwrap();
                }
                Ok(exit)
            },
            &mut exited,
            &coordinator,
            &mut registry,
            &mut true,
            &mut |service, registry| {
                let name = service.name.clone();
                assert!(rx.try_recv().is_err(), "a zombie is left before {name}");
                // Meanwhile, another process exits.
                let pid = 10 + started.len() as libc::pid_t;
                tx.send((pid, 0)).unwrap();
                started.push(name);
                crate::process::start_service_with(service, registry, |_service| {
                    Ok(pid as u32 + 100)
                })
            },
        );

        assert_eq!(started, ["restarting", "recovery", "due", "new"]);
        // The one that exits during the last start is left for the next pass.
        assert_eq!(exited.orphans, 4);
    }

    #[test]
    fn restarts_and_on_failure_targets_wait_for_the_process_cleanup() {
        let mut failing = service_with_on_failure(
            "failing",
            &["recovery"],
            Some(RestartPolicy::OnFailure),
            Some(2),
        );
        // Every run leaves a process behind that reads from this pipe. So all of them end with
        // this test, even if it fails.
        let (reader, _writer) = std::io::pipe().unwrap();
        let pipe = format!("/proc/{}/fd/{}", std::process::id(), reader.as_raw_fd());
        failing.execution.program = "/bin/sh".to_string();
        failing.execution.args = vec!["-c".to_string(), format!("cat {pipe} & exit 1")];
        let mut recovery = service("recovery");
        recovery.execution.program = "/bin/sh".to_string();
        recovery.execution.args = vec!["-c".to_string(), "exit 0".to_string()];
        let (coordinator, mut registry) = prepare(&[failing, recovery]);
        crate::process::adopt_orphans();

        let process_groups = RefCell::new(Vec::new());
        let started = RefCell::new(Vec::new());
        let mut startup_active = true;
        let mut exited = ExitedChildren::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while registry.state("recovery") == Some(ServiceState::Pending) {
            assert!(Instant::now() < deadline, "started: {started:?}");
            run_pass(
                &mut |registry| {
                    // Other tests have children as well, so this only reaps its own ones.
                    for &group in process_groups.borrow().iter() {
                        let child = crate::process::reap_child_with(
                            libc::P_PGID,
                            group,
                            registry,
                            crate::process::kill_process_group,
                        )?;
                        if child.is_some() {
                            return Ok(child);
                        }
                    }
                    Ok(None)
                },
                &mut exited,
                &coordinator,
                &mut registry,
                &mut startup_active,
                &mut |service, registry| {
                    for &group in process_groups.borrow().iter() {
                        // Signal 0 only checks whether the group has members, dead or alive.
                        let exists = unsafe { libc::kill(-(group as libc::pid_t), 0) } == 0;
                        assert!(!exists, "an earlier run still has processes");
                    }
                    let pid = crate::process::start_service(service, registry)?;
                    process_groups.borrow_mut().push(pid);
                    started.borrow_mut().push(service.name.clone());
                    Ok(pid)
                },
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        assert_eq!(
            started.into_inner(),
            ["failing", "failing", "failing", "recovery"]
        );
        let recovery_pid = *process_groups.borrow().last().unwrap() as libc::pid_t;
        unsafe { libc::waitpid(recovery_pid, std::ptr::null_mut(), 0) };
    }

    #[test]
    fn endless_stream_of_orphans_does_not_block_the_event_loop() {
        let mut reaped = 0;
        let mut exited = ExitedChildren::default();
        let mut registry = ServiceRegistry::default();
        // The cleanup of this service is finished, because no process group has this ID.
        let service = (
            libc::pid_t::MAX,
            ("base".to_string(), ProcessExit::Normal(1)),
        );
        registry.wait_for_cleanup(service.0, service.1.clone());

        reap_children(
            &mut |_registry| {
                reaped += 1;
                assert!(reaped <= MAX_PROCESSES, "the event loop is blocked");
                Ok(Some(ExitedChild {
                    pid: 1,
                    service: None,
                }))
            },
            &mut registry,
            &mut exited,
        );

        assert_eq!(exited.orphans, MAX_PROCESSES);
        assert_eq!(exited.services, [service]);
    }

    #[test]
    fn orphans_are_reported_together_and_at_most_once_a_minute() {
        let start = Instant::now();
        let mut orphans = 0;
        let mut next_report = start;
        let mut reported_after = |seconds, new_orphans| {
            orphans += new_orphans;
            let now = start + Duration::from_secs(seconds);
            take_orphans_to_report(&mut orphans, &mut next_report, now)
        };

        assert_eq!(reported_after(0, 300), Some(300));
        assert_eq!(reported_after(1, 2), None);
        assert_eq!(reported_after(59, 1), None);
        assert_eq!(reported_after(60, 0), Some(3));

        // Without orphans there is no message, and the next one is not put off either.
        assert_eq!(reported_after(200, 0), None);
        assert_eq!(reported_after(201, 1), Some(1));
    }

    #[test]
    fn repeated_restarts_with_a_failing_exec_are_all_reported() {
        let mut broken =
            service_with_on_failure("broken", &["recovery"], Some(RestartPolicy::Always), None);
        // `Command::spawn` has to reap the child itself after the failed exec.
        broken.execution.program = "definitely-not-a-real-program".to_string();
        broken.execution.environment = vec!["PATH=/definitely/not/a/directory".to_string()];
        // As in production, the watcher runs meanwhile. That it leaves children alone is
        // tested in `process::reaper`.
        let (_wakeups, watcher, watcher_thread) = crate::process::start_child_watcher().unwrap();

        // A failed restart is not retried, so each round needs a new service.
        for _round in 0..5 {
            let (coordinator, mut registry) = prepare(&[broken.clone(), service("recovery")]);
            registry.associate_pid(710, "broken".to_string());
            registry.mark_starting("broken");

            handle_exit_with_spawn(
                registry.handle_child_exit(710, 0).unwrap(),
                &coordinator,
                &mut registry,
                &mut |service, registry| match service.name.as_str() {
                    "broken" => crate::process::start_service(service, registry),
                    _ => crate::process::start_service_with(service, registry, |_service| Ok(711)),
                },
            );

            assert_eq!(registry.state("broken"), Some(ServiceState::Failed));
            assert_eq!(registry.state("recovery"), Some(ServiceState::Ready));
        }

        watcher.close();
        watcher_thread.join().unwrap();
    }
}
