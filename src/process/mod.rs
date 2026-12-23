mod environment;
mod reaper;
mod starter;

pub(crate) use reaper::start_child_reaper;
#[cfg(test)]
pub(crate) use starter::start_service_with;
pub(crate) use starter::{
    ProcessExit, ScheduledRestart, ServiceRegistry, ServiceState, initialize_pending_services,
    start_service,
};
