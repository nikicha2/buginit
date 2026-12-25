use std::{
    io, mem, ptr,
    sync::mpsc::{self, Receiver, TrySendError},
    thread::{self, JoinHandle},
};

use signal_hook::{
    consts::SIGCHLD,
    iterator::{Handle as SignalsHandle, Signals},
};

use super::{ProcessExit, ServiceRegistry};

/// A child that has exited and has been reaped.
pub(crate) struct ExitedChild {
    /// Only for messages: the PID may already belong to another process.
    pub(crate) pid: libc::pid_t,
    /// The service it was running and how it exited. `None` if Buginit did not start
    /// it as a service, for example an adopted orphan.
    pub(crate) service: Option<(String, ProcessExit)>,
}

/// Starts a thread that wakes the event loop on `SIGCHLD`, through the returned channel.
///
/// The thread must never reap children. `Command::spawn` waits for its own child if
/// `exec` fails, and panics if somebody else has already reaped it.
pub(crate) fn start_child_watcher() -> io::Result<(Receiver<()>, SignalsHandle, JoinHandle<()>)> {
    // One pending wake-up is enough, because the event loop then looks for all exited
    // children. Further signals change nothing until it has taken that wake-up.
    let (wake, wakeups) = mpsc::sync_channel(1);

    // Register the SIGCHLD listener.
    let mut signals = Signals::new([SIGCHLD])?;

    let handle = signals.handle();

    let thread = thread::Builder::new().spawn(move || {
        for _signal in signals.forever() {
            if let Err(TrySendError::Disconnected(())) = wake.try_send(()) {
                return;
            }
        }
    })?;

    Ok((wakeups, handle, thread))
}

/// Records the exit of one child in the registry, then reaps the child. Returns
/// `None` if no child has exited.
///
/// Only the thread that starts services may call this.
pub(crate) fn reap_child(registry: &mut ServiceRegistry) -> io::Result<Option<ExitedChild>> {
    reap(libc::P_ALL, 0, |pid, status| ExitedChild {
        pid,
        service: registry.handle_child_exit(pid, status),
    })
}

/// Passes the PID and wait status of one exited child to `record`, then reaps the
/// child. It remains a zombie until then, so the kernel cannot reuse its PID.
///
/// `id_type` and `id` select the children to consider, as for `waitid`.
fn reap<T>(
    id_type: libc::idtype_t,
    id: libc::id_t,
    record: impl FnOnce(libc::pid_t, libc::c_int) -> T,
) -> io::Result<Option<T>> {
    // `WNOWAIT` leaves the child as it is. `waitpid` would free the PID right away.
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };

    if unsafe { libc::waitid(id_type, id, &mut info, options) } == -1 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            // There are no children at the moment.
            Some(libc::ECHILD) => Ok(None),
            _ => Err(error),
        };
    }

    let (pid, code_or_signal) = unsafe { (info.si_pid(), info.si_status()) };
    if pid == 0 {
        // There are children, but none of them have exited.
        return Ok(None);
    }

    let status = match info.si_code {
        libc::CLD_EXITED => libc::W_EXITCODE(code_or_signal, 0),
        _ => libc::W_EXITCODE(0, code_or_signal),
    };
    let recorded = record(pid, status);

    // This cannot fail: the child is a zombie, and only this thread reaps children.
    unsafe { libc::waitpid(pid, ptr::null_mut(), libc::WNOHANG) };

    Ok(Some(recorded))
}

#[cfg(test)]
mod tests {
    // Other tests in this process have children as well, so each test here only ever
    // reaps its own ones.

    use std::{
        os::unix::process::CommandExt,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    /// Waits until the child has exited, but does not reap it.
    fn wait_for_exit(child: &Child) {
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        let options = libc::WEXITED | libc::WNOWAIT;
        let result = unsafe { libc::waitid(libc::P_PID, child.id(), &mut info, options) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    #[test]
    fn watcher_reports_exited_children_but_does_not_reap_them() {
        // It has exited before the watcher starts, so a watcher that reaps children
        // would certainly have reaped it by the time of the first wake-up.
        let mut earlier_child = shell("exit 7").spawn().unwrap();
        wait_for_exit(&earlier_child);
        let (wakeups, watcher, watcher_thread) = start_child_watcher().unwrap();
        let mut child = shell("exit 8").spawn().unwrap();

        // `try_recv` does not wait, so this also checks that the channel keeps a wake-up
        // that is sent while the event loop is busy.
        let deadline = Instant::now() + Duration::from_secs(10);
        while wakeups.try_recv().is_err() {
            assert!(Instant::now() < deadline, "no wake-up for an exited child");
            thread::sleep(Duration::from_millis(1));
        }

        // `Command::spawn` waits for its own child in the same way if `exec` fails.
        for (child, code) in [(&mut earlier_child, 7), (&mut child, 8)] {
            let status = child.wait().expect("the watcher must not reap children");
            assert_eq!(status.code(), Some(code));
        }
        watcher.close();
        watcher_thread.join().unwrap();
    }

    #[test]
    fn child_is_reaped_only_after_its_exit_is_recorded() {
        let mut other_child = shell("exit 1").spawn().unwrap();
        wait_for_exit(&other_child);

        for (script, expected_status) in [
            ("exit 0", 0),
            ("exit 255", 255 << 8),
            ("kill -KILL $$", libc::SIGKILL),
        ] {
            let mut child = shell(script).spawn().unwrap();
            let child_pid = child.id() as libc::pid_t;
            wait_for_exit(&child);

            let recorded = reap(libc::P_PID, child.id(), |pid, status| {
                let pid_is_taken = unsafe { libc::kill(pid, 0) } == 0;
                assert!(pid_is_taken, "the PID was already free");
                (pid, status)
            });

            assert_eq!(recorded.unwrap(), Some((child_pid, expected_status)));
            child.wait().expect_err("the child must have been reaped");
        }
        other_child.wait().expect("no other child may be reaped");
    }

    #[test]
    fn running_child_is_left_alone() {
        let mut child = shell("read line").stdin(Stdio::piped()).spawn().unwrap();

        let recorded = reap(libc::P_PID, child.id(), |pid, _status| pid);

        assert_eq!(recorded.unwrap(), None);
        // This closes stdin, so that the shell exits.
        child.wait().expect("the child must not have been reaped");
    }

    #[test]
    fn children_that_exited_together_are_attributed_to_their_own_services() {
        let mut registry = ServiceRegistry::default();
        // Their own process group separates them from the children of other tests.
        let mut group = 0;
        let mut children = Vec::new();
        for code in 1..=5 {
            let child = shell(&format!("exit {code}"))
                .process_group(group)
                .spawn()
                .unwrap();
            let pid = child.id() as libc::pid_t;
            registry.associate_pid(pid, format!("service-{code}"));
            if group == 0 {
                group = pid;
            }
            children.push(child);
        }
        children.iter().for_each(wait_for_exit);

        let mut exits = Vec::new();
        while let Some(exit) = reap(libc::P_PGID, group as libc::id_t, |pid, status| {
            registry.handle_child_exit(pid, status)
        })
        .unwrap()
        {
            exits.push(exit.expect("each child belongs to a service"));
        }

        // `waitid` does not report them in the order of their exits.
        exits.sort_by(|left, right| left.0.cmp(&right.0));
        let expected = (1..=5).map(|code| (format!("service-{code}"), ProcessExit::Normal(code)));
        assert_eq!(exits, expected.collect::<Vec<_>>());
        for mut child in children {
            child.wait().expect_err("the child must have been reaped");
        }
    }
}
