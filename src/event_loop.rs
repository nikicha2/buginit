use std::sync::mpsc::{Receiver, TryRecvError};

use crate::{event::Event, process::ServiceRegistry, startup::StartupCoordinator};

fn process_event_with_spawn<F>(
    event: Event,
    coordinator: &StartupCoordinator,
    registry: &mut ServiceRegistry,
    spawn: &mut F,
) where
    F: FnMut(&crate::config::ServiceConfig, &mut ServiceRegistry) -> std::io::Result<u32>,
{
    match event {
        Event::ChildExited { pid, status } => {
            if let Some((service_name, process_exit)) = registry.handle_child_exit(pid, status) {
                println!("Service {service_name} (PID {pid}) {process_exit}");

                let configuration = coordinator
                    .configurations()
                    .iter()
                    .find(|configuration| configuration.name == service_name);

                if let Some(configuration) = configuration {
                    if crate::supervision::restart::should_restart(
                        configuration.supervision.restart,
                        &process_exit,
                    ) {
                        match spawn(configuration, registry) {
                            Ok(new_pid) => {
                                println!("Restarting {service_name} with PID {new_pid}");
                            }
                            Err(error) => eprintln!(
                                "Buginit process error: failed to restart service '{service_name}' executable '{}': {error}",
                                configuration.execution.program
                            ),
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
            std::thread::sleep(std::time::Duration::from_secs(60));
            continue;
        }

        match rx.recv() {
            Ok(event) => process_event(event, coordinator, registry),
            Err(_) => {
                channel_disconnected = true;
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
                restart_delay: None,
                restart_limit: None,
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
}
