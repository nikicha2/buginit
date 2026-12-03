mod config;
mod event;
mod event_loop;
mod process;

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

    let (tx, rx) = mpsc::channel();

    let (reaper_handle, reaper_thread) = match process::start_child_reaper(tx.clone()) {
        Ok(reaper) => reaper,
        Err(error) => {
            eprintln!("Buginit process error: failed to start the child reaper: {error}");
            keep_pid1_alive();
        }
    };

    let mut registry = process::initialize_services(&report.services);

    println!("Service states: {:?}", registry.states());

    drop(tx);

    event_loop::run(rx, &mut registry);

    reaper_handle.close();
    if let Err(error) = reaper_thread.join() {
        eprintln!("Buginit process error: child reaper thread panicked: {error:?}");
    }

    keep_pid1_alive();
}
