use std::{
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};

use crate::{
    event::Event,
    process::{ScheduledRestart, ServiceRegistry},
    startup::StartupCoordinator,
};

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
                            return;
                        }

                        if let Some(delay) = configuration.supervision.restart_delay
                            && !delay.is_zero()
                        {
                            let scheduled = ScheduledRestart {
                                due: now.checked_add(delay).unwrap_or(now),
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

pub(crate) fn run(
    rx: Receiver<Event>,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
) {
    let mut startup_active = true;
    let mut channel_disconnected = false;
    let mut channel_disconnect_logged = false;

    loop {
        loop {
            if channel_disconnected {
                break;
            }

            match rx.try_recv() {
                Ok(event) => process_event(event, coordinator, registry),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    channel_disconnected = true;
                    break;
                }
            }
        }

        let now = Instant::now();
        process_due_restarts(
            coordinator,
            registry,
            &mut |service, registry| crate::process::start_service(service, registry),
            now,
        );

        if advance_startup(&mut startup_active, registry, |registry| {
            coordinator.start_next_eligible(registry)
        }) {
            continue;
        }

        if channel_disconnected {
            if !channel_disconnect_logged {
                eprintln!("Event channel disconnected; PID 1 remains alive");
                channel_disconnect_logged = true;
            }

            let timeout = registry
                .next_scheduled_restart()
                .map(|due| due.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_secs(60));
            if let Ok(event) = rx.recv_timeout(timeout) {
                process_event(event, coordinator, registry);
            }
            continue;
        }

        if let Some(due) = registry.next_scheduled_restart() {
            let timeout = due.saturating_duration_since(Instant::now());
            match rx.recv_timeout(timeout) {
                Ok(event) => process_event(event, coordinator, registry),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    channel_disconnected = true;
                }
            }
        } else {
            match rx.recv() {
                Ok(event) => process_event(event, coordinator, registry),
                Err(_) => {
                    channel_disconnected = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
        let mut startup_active = true;
        let mut registry = crate::process::initialize_pending_services(&[service("base")]);
        registry.associate_pid(123, "base".to_string());
        registry.mark_starting("base");

        let _ = advance_startup(&mut startup_active, &mut registry, |_registry| {
            Err(
                crate::startup::StartupCoordinatorError::UnsupportedServiceType {
                    service: "base".to_string(),
                },
            )
        });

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
        process_event(
            Event::ReaperError("waitpid failed".to_string()),
            &coordinator,
            &mut registry,
        );

        assert_eq!(
            registry.states()["base"],
            ServiceState::Exited(crate::process::ProcessExit::Normal(0))
        );
        assert!(!startup_active);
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

        process_due_restarts(
            &coordinator,
            &mut registry,
            &mut |service, registry| {
                spawn_count += 1;
                crate::process::start_service_with(service, registry, |_service| Ok(801))
            },
            now + Duration::from_secs(6),
        );

        assert_eq!(spawn_count, 1);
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
    fn restart_limit_exhaustion_marks_service_failed_and_success_resets_counter() {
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

        registry.reset_restart_count("base");
        registry.associate_pid(922, "base".to_string());
        process_event_with_spawn(
            Event::ChildExited {
                pid: 922,
                status: 0,
            },
            &coordinator,
            &mut registry,
            &mut spawn,
        );
        assert_eq!(registry.restart_count("base"), 0);
        assert_eq!(registry.state("base"), Some(ServiceState::Ready));
    }
}
