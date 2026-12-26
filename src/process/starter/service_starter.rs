use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::config::ServiceConfig;
use crate::process::environment::{EnvironmentFileError, load_environment_file};

fn try_command_for_service(service: &ServiceConfig) -> io::Result<Command> {
    let mut command = Command::new(&service.execution.program);
    command.args(&service.execution.args);

    // Each run of a service gets its own session and thereby its own process group. The ID
    // of both is the PID of this process. Buginit cleans up the group when this process has
    // exited. `process_group` would not be enough: programs like `getty` need a session, and
    // the leader of a process group cannot start one.
    //
    // This closure runs between `fork` and `exec`, where `setsid` is allowed.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }

    if let Some(working_directory) = &service.execution.working_directory {
        command.current_dir(working_directory);
    }

    for entry in &service.execution.environment {
        if let Some((name, value)) = entry.split_once('=') {
            command.env(name, value);
        }
    }

    // EnvironmentFile values are applied after Environment assignments because
    // systemd-compatible precedence makes later sources override earlier ones.
    for configured_file in &service.execution.environment_file {
        match load_environment_file(&configured_file.path) {
            Ok(variables) => {
                for (name, value) in variables {
                    command.env(name, value);
                }
            }
            Err(error) if configured_file.optional => match error {
                EnvironmentFileError::Read(read_error)
                    if matches!(
                        read_error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::IsADirectory
                    ) =>
                {
                    continue;
                }
                error => return Err(error.into_io_error()),
            },
            Err(error) => return Err(error.into_io_error()),
        }
    }

    Ok(command)
}

fn check_working_directory(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return fs::metadata(path).map(|_| ());
    }

    fs::metadata(path.join(".")).map(|_| ())
}

fn map_spawn_error(service: &ServiceConfig, error: io::Error) -> io::Error {
    if let Some(working_directory) = &service.execution.working_directory
        && let Err(directory_error) = check_working_directory(working_directory)
    {
        return io::Error::new(
            directory_error.kind(),
            format!(
                "failed to use WorkingDirectory '{}': {directory_error}",
                working_directory.display()
            ),
        );
    }

    error
}

pub(super) fn start_service(service: &ServiceConfig) -> io::Result<u32> {
    let mut command = try_command_for_service(service)?;
    let child = command
        .spawn()
        .map_err(|error| map_spawn_error(service, error))?;

    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        EnvironmentFile, ExecutionConfig, ServiceConfig, ServiceType, StartupConfig,
        SupervisionConfig,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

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
                start_limit: None,
                on_failure: vec![],
            },
        }
    }

    fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "buginit-environment-{name}-{}-{id}",
            std::process::id()
        ));
        fs::write(&path, contents).unwrap();
        path
    }

    fn temp_directory(name: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "buginit-working-directory-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        fs::canonicalize(&path).unwrap()
    }

    fn environment_file(path: std::path::PathBuf, optional: bool) -> EnvironmentFile {
        EnvironmentFile { path, optional }
    }

    #[test]
    fn service_process_leads_its_own_session_and_process_group() {
        let mut service = service(vec![]);
        service.execution.args = vec!["-c".to_string(), "exit 0".to_string()];

        let pid = start_service(&service).unwrap() as libc::pid_t;
        // Even if it has already exited, it keeps both until it is reaped.
        let (session, process_group) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };

        assert_eq!((session, process_group), (pid, pid));
    }

    #[test]
    fn spawned_process_receives_multiple_environment_variables() {
        let service = service(vec![
            "FIRST=one".to_string(),
            "SECOND=two".to_string(),
            "WITH_EQUALS=value=with=equals".to_string(),
        ]);

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"one|two|value=with=equals");
    }

    #[test]
    fn duplicate_environment_variable_uses_last_value() {
        let mut service = service(vec!["FIRST=first".to_string(), "FIRST=second".to_string()]);
        service.execution.args = vec!["-c".to_string(), "printf '%s' \"$FIRST\"".to_string()];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"second");
    }

    #[test]
    fn environment_file_loads_multiple_variables() {
        let path = temp_file(
            "multiple",
            "FIRST=from-file\nSECOND=second-file\nWITH_EQUALS=a=b=c\n",
        );
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), false)];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"from-file|second-file|a=b=c");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn later_environment_file_overrides_earlier_file() {
        let first = temp_file("first", "FIRST=first-file\nSECOND=from-first\n");
        let second = temp_file("second", "FIRST=second-file\n");
        let mut service = service(vec![]);
        service.execution.environment_file = vec![
            environment_file(first.clone(), false),
            environment_file(second.clone(), false),
        ];
        service.execution.args = vec![
            "-c".to_string(),
            "printf '%s|%s' \"$FIRST\" \"$SECOND\"".to_string(),
        ];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"second-file|from-first");
        fs::remove_file(first).unwrap();
        fs::remove_file(second).unwrap();
    }

    #[test]
    fn environment_file_overrides_environment_assignment() {
        let path = temp_file("precedence", "FIRST=from-file\n");
        let mut service = service(vec!["FIRST=from-environment".to_string()]);
        service.execution.environment_file = vec![environment_file(path.clone(), false)];
        service.execution.args = vec!["-c".to_string(), "printf '%s' \"$FIRST\"".to_string()];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"from-file");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_required_environment_file_returns_error() {
        let mut service = service(vec![]);
        let path = std::env::temp_dir().join(format!(
            "buginit-missing-environment-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        service.execution.environment_file = vec![environment_file(path, false)];

        let error = try_command_for_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn missing_optional_environment_file_is_ignored() {
        let mut service = service(vec![]);
        let path = std::env::temp_dir().join(format!(
            "buginit-missing-optional-environment-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        service.execution.environment_file = vec![environment_file(path, true)];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
    }

    #[test]
    fn environment_file_supports_quoted_and_comment_lines() {
        let path = temp_file(
            "quoted",
            "# comment\n; comment\nFIRST=\"from_file\"\nSECOND='second_value'\n",
        );
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), false)];
        service.execution.args = vec![
            "-c".to_string(),
            "printf '%s|%s' \"$FIRST\" \"$SECOND\"".to_string(),
        ];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"from_file|second_value");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn unreadable_environment_file_returns_error() {
        let path = std::env::temp_dir().join(format!(
            "buginit-environment-directory-{}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), false)];

        let error = try_command_for_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn optional_directory_environment_file_is_ignored() {
        let path = temp_directory("optional-directory");
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), true)];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        fs::remove_dir_all(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn optional_permission_denied_environment_file_is_ignored() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_file("optional-permission", "FIRST=should-not-load\n");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o0);
        fs::set_permissions(&path, permissions).unwrap();

        match fs::read_to_string(&path) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            _ => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                fs::remove_file(&path).unwrap();
                return;
            }
        }

        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), true)];
        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn optional_non_utf8_environment_file_fails() {
        let path = std::env::temp_dir().join(format!(
            "buginit-environment-invalid-utf8-{}",
            std::process::id()
        ));
        fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), true)];

        let error = try_command_for_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn spawned_process_starts_in_configured_working_directory() {
        let directory = temp_directory("valid");
        let mut service = service(vec![]);
        service.execution.working_directory = Some(directory.clone());
        service.execution.args = vec!["-c".to_string(), "pwd".to_string()];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            format!("{}\n", directory.display()).as_bytes()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn nonexistent_working_directory_prevents_spawn() {
        let directory = std::env::temp_dir().join(format!(
            "buginit-missing-working-directory-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        let mut service = service(vec![]);
        service.execution.working_directory = Some(directory.clone());

        let error = start_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("WorkingDirectory"));
        assert!(error.to_string().contains(&directory.display().to_string()));
    }

    #[test]
    fn file_working_directory_prevents_spawn() {
        let path = temp_file("not-a-directory", "not a directory");
        let mut service = service(vec![]);
        service.execution.working_directory = Some(path.clone());

        let error = start_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
        assert!(error.to_string().contains("WorkingDirectory"));
        assert!(error.to_string().contains(&path.display().to_string()));
        fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_working_directory_prevents_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp_directory("permission-denied");
        let mut permissions = fs::metadata(&directory).unwrap().permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&directory, permissions).unwrap();

        match check_working_directory(&directory) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            _ => {
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
                fs::remove_dir_all(&directory).unwrap();
                return;
            }
        }

        let mut service = service(vec![]);
        service.execution.working_directory = Some(directory.clone());

        let error = start_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("WorkingDirectory"));
        assert!(error.to_string().contains(&directory.display().to_string()));
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn valid_working_directory_with_missing_executable_preserves_spawn_error() {
        let directory = temp_directory("valid-dir-missing-exe");
        let mut service = service(vec![]);
        service.execution.program = "/definitely/not/a/real/executable".to_string();
        service.execution.args = vec![];
        service.execution.working_directory = Some(directory.clone());

        let error = start_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!error.to_string().contains("WorkingDirectory"));
        assert!(!error.to_string().contains(&directory.display().to_string()));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn working_directory_does_not_alter_absolute_executable_path() {
        let directory = temp_directory("absolute-executable");
        let mut service = service(vec![]);
        service.execution.program = "/bin/sh".to_string();
        service.execution.working_directory = Some(directory.clone());
        service.execution.args = vec!["-c".to_string(), "pwd".to_string()];

        let mut command = try_command_for_service(&service).unwrap();

        assert_eq!(command.get_program(), "/bin/sh");
        assert_eq!(command.get_current_dir(), Some(directory.as_path()));

        let output = command.output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            format!("{}\n", directory.display()).as_bytes()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn working_directory_does_not_alter_relative_executable_path() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp_directory("relative-executable");
        let executable = directory.join("helper");
        fs::write(&executable, "#!/bin/sh\nprintf 'relative-ok'\n").unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();

        let mut service = service(vec![]);
        service.execution.program = "./helper".to_string();
        service.execution.args = vec![];
        service.execution.working_directory = Some(directory.clone());

        let mut command = try_command_for_service(&service).unwrap();

        assert_eq!(command.get_program(), "./helper");
        assert_eq!(command.get_current_dir(), Some(directory.as_path()));

        let output = command.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"relative-ok");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_optional_environment_file_still_returns_error() {
        let path = temp_file("optional-malformed", "FIRST=valid\nmalformed line\n");
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), true)];

        let error = try_command_for_service(&service).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("line 2"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn optional_environment_file_with_valid_contents_is_loaded() {
        let path = temp_file("optional-valid", "FIRST=optional-value\n");
        let mut service = service(vec![]);
        service.execution.environment_file = vec![environment_file(path.clone(), true)];
        service.execution.args = vec!["-c".to_string(), "printf '%s' \"$FIRST\"".to_string()];

        let output = try_command_for_service(&service).unwrap().output().unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"optional-value");
        fs::remove_file(path).unwrap();
    }
}
