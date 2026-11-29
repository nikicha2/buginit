mod error;
mod execution;
mod service;
mod startup;
mod supervision;
mod test_config;

pub mod loader;
#[allow(dead_code)]
pub mod parser;
pub mod validation;

#[cfg(test)]
mod tests;

pub(crate) use error::ConfigError;
pub(crate) use execution::ExecutionConfig;
pub(crate) use service::ServiceConfig;
pub(crate) use startup::StartupConfig;
pub(crate) use supervision::{RestartPolicy, ServiceType, SupervisionConfig};
pub(crate) use test_config::ordered_processes;
