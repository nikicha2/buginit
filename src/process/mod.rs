mod environment;
mod reaper;
mod starter;

pub(crate) use reaper::{ExitedChild, reap_child, start_child_watcher};
#[cfg(test)]
pub(crate) use starter::start_service_with;
pub(crate) use starter::{
    ProcessExit, ScheduledRestart, ServiceRegistry, ServiceState, initialize_pending_services,
    start_service,
};
