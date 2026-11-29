use crate::config::{ExecutionConfig, StartupConfig, SupervisionConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceConfig {
    pub name: String,
    pub execution: ExecutionConfig,
    pub startup: StartupConfig,
    pub supervision: SupervisionConfig,
}
