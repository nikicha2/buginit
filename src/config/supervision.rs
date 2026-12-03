use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisionConfig {
    pub service_type: ServiceType,
    pub restart: Option<RestartPolicy>,
    pub restart_delay: Option<Duration>,
    pub restart_limit: Option<u32>,
    pub on_failure: Vec<String>,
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
