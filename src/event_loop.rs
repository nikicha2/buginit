use std::sync::mpsc::{Receiver, TryRecvError};

use crate::{event::Event, process::ServiceRegistry, startup::StartupCoordinator};

fn process_event(event: Event, registry: &mut ServiceRegistry) {
    match event {
        Event::ChildExited { pid, status } => {
            if let Some((service_name, process_exit)) = registry.handle_child_exit(pid, status) {
                println!("Service {service_name} (PID {pid}) {process_exit}");
            } else {
                eprintln!("Received exit event for unknown child PID {pid}");
            }
        }

        Event::ReaperError(error) => {
            eprintln!("Reaper error: {error}");
        }
    }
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
                Ok(event) => process_event(event, registry),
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
            Ok(event) => process_event(event, registry),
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
                restart: Some(RestartPolicy::Always),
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

        process_event(
            Event::ChildExited {
                pid: 123,
                status: 0,
            },
            &mut registry,
        );
        process_event(
            Event::ReaperError("waitpid failed".to_string()),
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

        process_event(
            Event::ChildExited {
                pid: 123,
                status: 0,
            },
            &mut registry,
        );

        assert_eq!(
            registry.states()["base"],
            ServiceState::Exited(crate::process::ProcessExit::Normal(0))
        );
    }
}
