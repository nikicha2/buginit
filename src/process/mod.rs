mod environment;
mod reaper;
mod starter;

pub(crate) use reaper::{ExitedChild, reap_child, start_child_watcher, take_finished_cleanups};
#[cfg(test)]
pub(crate) use reaper::{adopt_orphans, kill_process_group, reap_child_with};
pub(crate) use starter::{
    ProcessExit, ScheduledRestart, ServiceRegistry, ServiceState, initialize_pending_services,
    start_service,
};
#[cfg(test)]
pub(crate) use starter::{start_service_with, start_service_with_at};
