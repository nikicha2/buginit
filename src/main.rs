mod config;
mod event;
mod event_loop;
mod process;
mod startup;
mod startup_graph;

use std::sync::mpsc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let coordinator = startup::StartupCoordinator::new(std::path::Path::new(
        config::loader::DEFAULT_CONFIG_DIRECTORY,
    ))?;
    let services = coordinator.configurations();

    let (tx, rx) = mpsc::channel();

    let (reaper_handle, reaper_thread) = process::start_child_reaper(tx.clone())?;

    let mut registry = process::initialize_services(services);

    println!("Service states: {:?}", registry.states());

    drop(tx);

    event_loop::run(rx, &mut registry);

    reaper_handle.close();
    reaper_thread.join().expect("Reaper thread panicked");

    Ok(())
}
