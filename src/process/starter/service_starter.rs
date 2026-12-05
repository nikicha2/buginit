use std::io;
use std::process::Command;

use crate::config::ServiceConfig;

fn command_for_service(service: &ServiceConfig) -> Command {
    let mut command = Command::new(&service.execution.program);
    command.args(&service.execution.args);

    for entry in &service.execution.environment {
        if let Some((name, value)) = entry.split_once('=') {
            command.env(name, value);
        }
    }

    command
}

pub(super) fn start_service(service: &ServiceConfig) -> io::Result<u32> {
    let child = command_for_service(service).spawn()?;

    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExecutionConfig, ServiceType, StartupConfig, SupervisionConfig};

    fn service(environment: Vec<String>) -> ServiceConfig {
        ServiceConfig {
            name: "environment-test".to_string(),
            execution: ExecutionConfig {
                program: "/bin/sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    "printf '%s|%s|%s' \"$FIRST\" \"$SECOND\" \"$WITH_EQUALS\"".to_string(),
                ],
                working_directory: None,
                environment,
                environment_file: vec![],
            },
            startup: StartupConfig {
                requires: vec![],
                wants: vec![],
                after: vec![],
                before: vec![],
            },
            supervision: SupervisionConfig {
                service_type: ServiceType::Simple,
                restart: None,
                restart_delay: None,
                restart_limit: None,
                on_failure: vec![],
            },
        }
    }

    #[test]
    fn spawned_process_receives_multiple_environment_variables() {
        let service = service(vec![
            "FIRST=one".to_string(),
            "SECOND=two".to_string(),
            "WITH_EQUALS=value=with=equals".to_string(),
        ]);

        let output = command_for_service(&service).output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"one|two|value=with=equals");
    }

    #[test]
    fn duplicate_environment_variable_uses_last_value() {
        let mut service = service(vec!["FIRST=first".to_string(), "FIRST=second".to_string()]);
        service.execution.args = vec![
            "-c".to_string(),
            "printf '%s' \"$FIRST\"".to_string(),
        ];

        let output = command_for_service(&service).output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"second");
    }
}
