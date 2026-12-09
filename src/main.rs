mod config;
mod event;
mod event_loop;
mod process;
mod startup;
mod startup_graph;
mod supervision;

use std::sync::mpsc;

fn keep_pid1_alive() -> ! {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

fn main() {
    let report = match config::loader::load_service_configs(std::path::Path::new(
        config::loader::DEFAULT_CONFIG_DIRECTORY,
    )) {
        Ok(report) => report,
        Err(error) => {
            eprintln!(
                "Buginit configuration error: failed to load service configurations from {}: {error}",
                config::loader::DEFAULT_CONFIG_DIRECTORY
            );
            keep_pid1_alive();
        }
    };

    for error in &report.errors {
        eprintln!("Buginit configuration error: {error}");
    }

    let coordinator = match startup::StartupCoordinator::prepare(&report.services) {
        Ok(coordinator) => coordinator,
        Err(error) => {
            if matches!(
                error,
                startup::StartupCoordinatorError::GraphConstruction(_)
            ) {
                eprintln!("Buginit fatal startup graph error: {error}");
                eprintln!("No services were started and service states are unavailable.");
            } else {
                eprintln!("Buginit fatal startup error: {error}");
                eprintln!("No service states will be reported. PID 1 will remain alive.");
                keep_pid1_alive();
            }
            eprintln!("PID 1 will remain alive.");
            keep_pid1_alive();
        }
    };

    let (tx, rx) = mpsc::channel();

    let (reaper_handle, reaper_thread) = match process::start_child_reaper(tx.clone()) {
        Ok(reaper) => reaper,
        Err(error) => {
            eprintln!("Buginit process error: failed to start the child reaper: {error}");
            keep_pid1_alive();
        }
    };

    let failed_service_names = report
        .errors
        .iter()
        .filter_map(|error| error.service_name.clone())
        .collect::<Vec<_>>();

    match coordinator.start_services_with_failed(&failed_service_names) {
        Ok(mut registry) => {
            println!("Service states: {:?}", registry.states());

            drop(tx);

            event_loop::run(rx, &mut registry);
        }
        Err(error) => {
            eprintln!("Buginit fatal startup error: {error}");
            eprintln!("No service states will be reported. PID 1 will remain alive.");
            keep_pid1_alive();
        }
    };

    reaper_handle.close();
    if let Err(error) = reaper_thread.join() {
        eprintln!("Buginit process error: child reaper thread panicked: {error:?}");
    }

    keep_pid1_alive();
}
