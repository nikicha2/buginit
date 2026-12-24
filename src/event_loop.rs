use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crate::{
    event::Event,
    process::{ScheduledRestart, ServiceRegistry},
    startup::StartupCoordinator,
};

/// Most events handled before due restarts and startup get their turn. Immediate
/// restarts can produce new exit events as fast as they are handled, so waiting
/// for an empty queue could take forever.
const MAX_EVENTS_PER_PASS: usize = 16;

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
        Ok(new_pid) => println!("Restarting {service_name} with PID {new_pid}"),
        Err(error) => eprintln!(
            "Buginit process error: failed to restart service '{service_name}' executable '{}': {error}",
            configuration.execution.program
        ),
    }
}

fn process_event_with_spawn_at<F>(
    event: Event,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
    now: Instant,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    match event {
        Event::ChildExited { pid, status } => {
            if let Some((service_name, process_exit)) = registry.handle_child_exit(pid, status) {
                println!("Service {service_name} (PID {pid}) {process_exit}");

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
                            eprintln!(
                                "Buginit restart limit exhausted for service '{service_name}' at limit {limit}; no further restart will be attempted"
                            );
                        } else {
                            if let Some(delay) = configuration.supervision.restart_delay
                                && !delay.is_zero()
                            {
                                // The parser rejects such delays, but time has passed since then.
                                let Some(due) = now.checked_add(delay) else {
                                    registry.mark_failed(&service_name);
                                    eprintln!(
                                        "Buginit cannot schedule a restart of service '{service_name}': its RestartSec is outside the representable range"
                                    );
                                    process_failed_transitions_with_spawn(
                                        coordinator,
                                        registry,
                                        spawn,
                                    );
                                    return;
                                };
                                let scheduled = ScheduledRestart {
                                    due,
                                    counts_as_unsuccessful_attempt,
                                };
                                if !registry.schedule_restart(&service_name, scheduled) {
                                    println!(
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
                    eprintln!(
                        "Received exit event for unknown service configuration {service_name}"
                    );
                }
            } else {
                eprintln!("Received exit event for unknown child PID {pid}");
            }
        }

        Event::ReaperError(error) => {
            eprintln!("Reaper error: {error}");
        }
    }

    process_failed_transitions_with_spawn(coordinator, registry, spawn);
}

fn process_event_with_spawn<F>(
    event: Event,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    process_event_with_spawn_at(event, coordinator, registry, spawn, Instant::now());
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
            eprintln!("Scheduled restart has unknown service configuration {service_name}");
        }
    }

    process_failed_transitions_with_spawn(coordinator, registry, spawn);
}

fn process_event(event: Event, coordinator: &StartupCoordinator, registry: &mut ServiceRegistry) {
    process_event_with_spawn(event, coordinator, registry, &mut |service, registry| {
        crate::process::start_service(service, registry)
    });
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
            eprintln!("Buginit fatal startup error: {error}");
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
                    Ok(true) => println!(
                        "OnFailure target '{target_name}' started as a consequence of '{failed_name}'"
                    ),
                    Ok(false) => eprintln!(
                        "OnFailure target '{target_name}' for failed service '{failed_name}' was not started (missing, invalid, already active/failed, or its dependencies are not ready)"
                    ),
                    Err(error) => eprintln!(
                        "OnFailure target '{target_name}' for failed service '{failed_name}' failed to start: {error}"
                    ),
                }
            }
        }
    }
}

/// Handles a bounded number of queued events, then due restarts, then one startup
/// step. Returns whether startup made progress.
fn run_pass<F>(
    rx: Option<&Receiver<Event>>,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    startup_active: &mut bool,
    spawn: &mut F,
) -> bool
where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    if let Some(rx) = rx {
        for event in rx.try_iter().take(MAX_EVENTS_PER_PASS) {
            process_event_with_spawn(event, coordinator, registry, spawn);
        }
    }

    process_due_restarts(coordinator, registry, spawn, Instant::now());

    let made_progress = advance_startup(startup_active, registry, |registry| {
        coordinator.start_next_eligible_with_spawn(registry, spawn)
    });
    process_failed_transitions_with_spawn(coordinator, registry, spawn);

    made_progress
}

/// Waits for the next event, but no longer than until `next_restart`.
///
/// Once the channel is disconnected, no event can ever arrive again. `rx` is then
/// set to `None`, and later calls only sleep until the next restart.
fn wait_for_event(
    rx: &mut Option<Receiver<Event>>,
    next_restart: Option<Instant>,
    sleep: impl FnOnce(Duration),
) -> Option<Event> {
    let timeout = next_restart.map(|due| due.saturating_duration_since(Instant::now()));

    let Some(receiver) = rx else {
        sleep(timeout.unwrap_or(Duration::from_secs(60)));
        return None;
    };

    let result = match timeout {
        Some(timeout) => receiver.recv_timeout(timeout),
        None => receiver.recv().map_err(RecvTimeoutError::from),
    };

    match result {
        Ok(event) => Some(event),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => {
            eprintln!(
                "Event channel disconnected; child exits are no longer handled. PID 1 remains alive"
            );
            *rx = None;
            None
        }
    }
}

pub(crate) fn run(
    rx: Receiver<Event>,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
) {
    let mut rx = Some(rx);
    let mut startup_active = true;

    loop {
        let made_progress = run_pass(
            rx.as_ref(),
            coordinator,
            registry,
            &mut startup_active,
            &mut |service, registry| crate::process::start_service(service, registry),
        );
        if made_progress {
            continue;
        }

        let next_restart = registry.next_scheduled_restart();
        if let Some(event) = wait_for_event(&mut rx, next_restart, std::thread::sleep) {
            process_event(event, coordinator, registry);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    use super::*;
    use crate::config::{
        ExecutionConfig, RestartPolicy, ServiceType, StartupConfig, SupervisionConfig,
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
        let (coordinator, mut registry) = prepare(&[service("base"), service("not-started")]);
        registry.associate_pid(123, "base".to_string());
        registry.mark_starting("base");
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Event::ReaperError("waitpid failed".to_string()))
            .unwrap();
        tx.send(Event::ChildExited {
            pid: 123,
            status: 0,
        })
        .unwrap();

        let made_progress = run_pass(
            Some(&rx),
            &coordinator,
            &mut registry,
            &mut false,
            &mut |_service, _registry| panic!("startup is halted"),
        );

        assert!(!made_progress);
        assert_eq!(
            registry.states()["base"],
            ServiceState::Exited(crate::process::ProcessExit::Normal(0))
        );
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

        process_event(
            Event::ChildExited {
                pid: 123,
                status: 0,
            },
            &coordinator,
            &mut registry,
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
            process_event_with_spawn(
                Event::ChildExited {
                    pid: old_pid,
                    status: case.status,
                },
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

        process_event_with_spawn(
            Event::ChildExited {
                pid: 600,
                status: 0,
            },
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                crate::process::start_service_with(service, registry, |_service| Ok(601))
            },
        );

        assert!(!registry.is_pid_associated(600));
        assert!(registry.is_pid_associated(601));
        assert_eq!(registry.states()["base"], ServiceState::Ready);

        process_event_with_spawn(
            Event::ChildExited {
                pid: 601,
                status: 1 << 8,
            },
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

        process_event_with_spawn(
            Event::ChildExited {
                pid: 700,
                status: 0,
            },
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

        process_event_with_spawn_at(
            Event::ChildExited {
                pid: 800,
                status: 0,
            },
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

        process_event_with_spawn_at(
            Event::ChildExited {
                pid: 900,
                status: 0,
            },
            &coordinator,
            &mut registry,
            &mut |_, _| Ok(902),
            now,
        );
        process_event_with_spawn_at(
            Event::ChildExited {
                pid: 901,
                status: 0,
            },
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

        process_event_with_spawn_at(
            Event::ChildExited {
                pid: 910,
                status: 1 << 8,
            },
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
        process_event_with_spawn(
            Event::ChildExited {
                pid: 920,
                status: 1 << 8,
            },
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(registry.restart_count("base"), 1);
        assert_eq!(registry.state("base"), Some(ServiceState::Ready));

        process_event_with_spawn(
            Event::ChildExited {
                pid: 921,
                status: 1 << 8,
            },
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
            process_event_with_spawn(
                Event::ChildExited { pid, status },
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

    #[test]
    fn unrepresentable_restart_deadline_fails_the_service_instead_of_restarting_it() {
        let mut base =
            service_with_on_failure("base", &["recovery"], Some(RestartPolicy::Always), None);
        base.supervision.restart_delay = Some(Duration::MAX);
        let (coordinator, mut registry) = prepare(&[base, service("recovery")]);
        registry.associate_pid(940, "base".to_string());
        registry.mark_starting("base");

        let mut spawned = Vec::new();
        process_event_with_spawn(
            Event::ChildExited {
                pid: 940,
                status: 0,
            },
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
            tx.send(Event::ChildExited { pid, status }).unwrap();
        };

        // Returns the spawned services and whether the startup step made progress.
        let mut pid = 100;
        let mut pass = |registry: &mut ServiceRegistry| {
            let mut spawned = Vec::new();
            let made_progress = run_pass(
                Some(&rx),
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
        process_event_with_spawn_at(
            Event::ChildExited {
                pid: 1100,
                status: 1 << 8,
            },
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

        process_event_with_spawn(
            Event::ChildExited {
                pid: 1101,
                status: 1 << 8,
            },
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
        process_event_with_spawn(
            Event::ChildExited {
                pid: 1199,
                status: 0,
            },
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

        process_event_with_spawn(
            Event::ChildExited {
                pid: 2001,
                status: 1 << 8,
            },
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
        tx.send(Event::ChildExited {
            pid: 3000,
            status: 0,
        })
        .unwrap();
        registry.schedule_restart(
            "delayed",
            ScheduledRestart {
                due: Instant::now(),
                counts_as_unsuccessful_attempt: false,
            },
        );

        let mut startup_active = true;
        let mut pid = 3000;
        let mut spawned = Vec::new();
        for _pass in 0..2 {
            let made_progress = run_pass(
                Some(&rx),
                &coordinator,
                &mut registry,
                &mut startup_active,
                &mut |service, registry| {
                    pid += 1;
                    assert!(pid < 4000, "exit events are starving other work");
                    if service.name == "looping" {
                        // The new process exits before the event loop continues.
                        tx.send(Event::ChildExited { pid, status: 0 }).unwrap();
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
            rx.try_recv().is_ok(),
            "the event stream must not have ended"
        );
    }

    #[test]
    fn queued_exit_events_beyond_one_pass_are_all_handled() {
        let count = MAX_EVENTS_PER_PASS * 2 + 1;
        let services = (0..count)
            .map(|index| service(&format!("service-{index}")))
            .collect::<Vec<_>>();
        let (coordinator, mut registry) = prepare(&services);
        let (tx, rx) = std::sync::mpsc::channel();
        for (index, service) in services.iter().enumerate() {
            let pid = 5000 + index as libc::pid_t;
            registry.associate_pid(pid, service.name.clone());
            registry.mark_starting(&service.name);
            tx.send(Event::ChildExited { pid, status: 0 }).unwrap();
        }

        let exited_after_each_pass = [(); 3].map(|()| {
            run_pass(
                Some(&rx),
                &coordinator,
                &mut registry,
                &mut true,
                &mut |_service, _registry| panic!("nothing may be spawned"),
            );
            registry
                .states()
                .values()
                .filter(|state| matches!(state, ServiceState::Exited(_)))
                .count()
        });

        assert_eq!(
            exited_after_each_pass,
            [MAX_EVENTS_PER_PASS, MAX_EVENTS_PER_PASS * 2, count]
        );
    }

    #[test]
    fn disconnected_channel_is_dropped_and_later_waits_sleep() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Event::ReaperError("waitpid failed".to_string()))
            .unwrap();
        drop(tx);
        let mut rx = Some(rx);
        let no_sleep = |_duration| panic!("must wait on the channel");

        // The reaper's last message still arrives, then the channel is given up.
        assert!(matches!(
            wait_for_event(&mut rx, None, no_sleep),
            Some(Event::ReaperError(_))
        ));
        assert!(wait_for_event(&mut rx, None, no_sleep).is_none());
        assert!(rx.is_none());

        let mut slept = Vec::new();
        assert!(wait_for_event(&mut rx, None, |duration| slept.push(duration)).is_none());
        let next_restart = Instant::now() + Duration::from_secs(5);
        assert!(
            wait_for_event(&mut rx, Some(next_restart), |duration| slept.push(duration)).is_none()
        );
        assert_eq!(slept[0], Duration::from_secs(60));
        assert!(slept[1] > Duration::from_secs(4) && slept[1] <= Duration::from_secs(5));
    }

    #[test]
    fn startup_and_scheduled_restarts_continue_without_a_channel() {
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
            None,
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
}
