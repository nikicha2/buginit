use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisionConfig {
    pub service_type: ServiceType,
    pub restart: Option<RestartPolicy>,
    pub restart_delay: Option<Duration>,
    pub restart_limit: Option<u32>,
    pub start_limit: Option<StartLimit>,
    pub on_failure: Vec<String>,
}

/// At most `burst` start attempts are allowed within any period of length `interval`.
/// The parser rejects zero for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartLimit {
    pub interval: Duration,
    /// The time of each of these attempts is stored. A `u16` limits that to 1 MiB per service.
    pub burst: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServiceType {
    #[default]
    Simple,
    Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    Always,
    OnFailure,
}
