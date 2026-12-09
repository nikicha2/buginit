use crate::{config::RestartPolicy, process::ProcessExit};

/// Determines whether a service should be restarted based on its restart policy
/// and how its process exited.
#[allow(dead_code)]
pub fn should_restart(policy: Option<RestartPolicy>, exit: &ProcessExit) -> bool {
    match policy {
        None => false,
        Some(RestartPolicy::Always) => true,
        Some(RestartPolicy::OnFailure) => !is_successful_exit(exit),
    }
}

/// Returns `true` if the process exit status indicates a successful exit.
///
/// A process is considered to have exited successfully if it terminated normally
/// with an exit code of 0.
pub fn is_successful_exit(exit: &ProcessExit) -> bool {
    matches!(exit, ProcessExit::Normal(0))
}

#[cfg(test)]
mod tests {
    use super::{is_successful_exit, should_restart};
    use crate::{config::RestartPolicy, process::ProcessExit};

    #[test]
    fn no_policy_never_restarts_on_successful_exit() {
        assert!(!should_restart(None, &ProcessExit::Normal(0)));
    }

    #[test]
    fn no_policy_never_restarts_on_unsuccessful_exit() {
        assert!(!should_restart(None, &ProcessExit::Normal(1)));
    }

    #[test]
    fn always_policy_restarts_on_successful_exit() {
        assert!(should_restart(
            Some(RestartPolicy::Always),
            &ProcessExit::Normal(0)
        ));
    }

    #[test]
    fn always_policy_restarts_on_unsuccessful_exit() {
        assert!(should_restart(
            Some(RestartPolicy::Always),
            &ProcessExit::Normal(1)
        ));
    }

    #[test]
    fn on_failure_policy_does_not_restart_on_successful_exit() {
        assert!(!should_restart(
            Some(RestartPolicy::OnFailure),
            &ProcessExit::Normal(0)
        ));
    }

    #[test]
    fn on_failure_policy_restarts_on_unsuccessful_exit() {
        assert!(should_restart(
            Some(RestartPolicy::OnFailure),
            &ProcessExit::Normal(1)
        ));
    }

    #[test]
    fn signal_termination_is_treated_as_unsuccessful_exit() {
        let signaled_exit = ProcessExit::Signaled(libc::SIGTERM);

        assert!(!should_restart(None, &signaled_exit));
        assert!(should_restart(Some(RestartPolicy::Always), &signaled_exit));
        assert!(should_restart(
            Some(RestartPolicy::OnFailure),
            &signaled_exit
        ));
    }

    #[test]
    fn unknown_exit_status_is_treated_as_unsuccessful_exit() {
        let unknown_exit = ProcessExit::Unknown(0);

        assert!(!should_restart(None, &unknown_exit));
        assert!(should_restart(Some(RestartPolicy::Always), &unknown_exit));
        assert!(should_restart(
            Some(RestartPolicy::OnFailure),
            &unknown_exit
        ));
    }

    #[test]
    fn successful_exit_is_recognized() {
        assert!(is_successful_exit(&ProcessExit::Normal(0)));
    }

    #[test]
    fn unsuccessful_exit_is_recognized() {
        assert!(!is_successful_exit(&ProcessExit::Normal(1)));
    }

    #[test]
    fn signal_exit_is_recognized_as_unsuccessful() {
        let signaled_exit = ProcessExit::Signaled(libc::SIGTERM);
        assert!(!is_successful_exit(&signaled_exit));
    }

    #[test]
    fn unknown_exit_status_is_recognized_as_unsuccessful() {
        let unknown_exit = ProcessExit::Unknown(0);
        assert!(!is_successful_exit(&unknown_exit));
    }
}
