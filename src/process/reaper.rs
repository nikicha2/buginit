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
/// If a service has left other processes behind, they are killed, and the registry keeps its
/// exit until `take_finished_cleanups` finds them gone. Restarts and `OnFailure` therefore
/// always follow the cleanup. In this case, the next child follows at once.
///
/// Only the thread that starts services may call this.
pub(crate) fn reap_child(registry: &mut ServiceRegistry) -> io::Result<Option<ExitedChild>> {
    reap_child_with(libc::P_ALL, 0, registry, kill_process_group)
}

/// Like `reap_child`, but `id_type` and `id` select the children to reap, as for `waitid`,
/// and `kill` receives the ID of each process group to kill.
pub(crate) fn reap_child_with(
    id_type: libc::idtype_t,
    id: libc::id_t,
    registry: &mut ServiceRegistry,
    mut kill: impl FnMut(libc::pid_t),
) -> io::Result<Option<ExitedChild>> {
    while let Some(child) = reap(id_type, id, |pid, status| {
        let service = registry.handle_child_exit(pid, status);
        if service.is_some() {
            // This must happen while the child is a zombie. Later, another process group
            // could have the same ID.
            kill(pid);
        }
        ExitedChild { pid, service }
    })? {
        match child.service {
            Some(exit) if has_child_in(child.pid) => registry.wait_for_cleanup(child.pid, exit),
            _ => return Ok(Some(child)),
        }
    }

    Ok(None)
}

/// Returns the PID, name and exit of each service that `reap_child` has held back, and whose
/// other processes are gone now.
pub(crate) fn take_finished_cleanups(
    registry: &mut ServiceRegistry,
) -> Vec<(libc::pid_t, (String, ProcessExit))> {
    registry.take_finished_cleanups(|process_group| !has_child_in(process_group))
}

/// Kills all processes in the group. They may still take a moment to end.
///
/// One signal is enough: it reaches all of them at the same time, and a process that has
/// received it cannot start new ones any more.
pub(crate) fn kill_process_group(process_group: libc::pid_t) {
    // 0 and -1 would address Buginit's own group and all processes of the system.
    if process_group > 1 {
        // An error only means that the group is empty.
        unsafe { libc::kill(-process_group, libc::SIGKILL) };
    }
}

/// Whether Buginit has a child in this process group, running or exited.
///
/// When a process ends, Buginit adopts its children, so none is overlooked while others are
/// still ending. `kill` with signal 0 would also find exited processes whose parent has
/// left the group. Buginit cannot reap those, and might wait for them forever.
fn has_child_in(process_group: libc::pid_t) -> bool {
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };

    // It fails with `ECHILD` if there is none.
    unsafe {
        libc::waitid(
            libc::P_PGID,
            process_group as libc::id_t,
            &mut info,
            options,
        ) == 0
    }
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

/// Lets the test process adopt orphans like PID 1, so that it can reap what a service
/// leaves behind.
#[cfg(test)]
pub(crate) fn adopt_orphans() {
    let result = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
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
    fn exit_of_a_service_is_held_back_until_its_other_processes_are_gone() {
        adopt_orphans();
        let mut other_service = shell("read line")
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();

        for (last_command, expected_exit) in [
            ("exit 0", ProcessExit::Normal(0)),
            ("exit 1", ProcessExit::Normal(1)),
            ("kill -KILL $$", ProcessExit::Signaled(libc::SIGKILL)),
        ] {
            // It leaves a child behind, and another one with children of its own. They ignore
            // SIGTERM and read from a pipe that is closed when this test ends, even if it fails.
            let script =
                format!("trap '' TERM; exec 3<&0; cat <&3 & (cat <&3 & cat <&3) & {last_command}");
            let mut service = shell(&script)
                .stdin(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let process_group = service.id() as libc::pid_t;
            let mut registry = ServiceRegistry::default();
            registry.associate_pid(process_group, "base".to_string());
            wait_for_exit(&service);

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut reaped_before = 0;
            let mut finished = Vec::new();
            while finished.is_empty() {
                assert!(Instant::now() < deadline, "the cleanup does not end");
                thread::sleep(Duration::from_millis(1));
                let group = service.id();
                while let Some(child) =
                    reap_child_with(libc::P_PGID, group, &mut registry, kill_process_group).unwrap()
                {
                    assert_eq!(child.service, None, "the exit was not held back");
                    reaped_before += 1;
                }
                finished = take_finished_cleanups(&mut registry);
            }

            let exit = ("base".to_string(), expected_exit);
            assert_eq!(finished, [(process_group, exit)]);
            assert!(reaped_before >= 2, "only {reaped_before} were left behind");
            // Signal 0 only checks whether the group has members, dead or alive.
            let group_exists = unsafe { libc::kill(-process_group, 0) } == 0;
            assert!(!group_exists, "the service still has processes");
            service
                .wait()
                .expect_err("the service must have been reaped");
        }

        let running = other_service.try_wait().unwrap().is_none();
        assert!(running, "the cleanup must not reach other services");
        other_service.wait().unwrap();
    }

    #[test]
    fn only_process_groups_of_services_are_killed_and_never_after_their_leader_is_reaped() {
        let service = shell("exit 0").process_group(0).spawn().unwrap();
        let service_pid = service.id() as libc::pid_t;
        let orphan = shell("exit 0").process_group(0).spawn().unwrap();
        let mut registry = ServiceRegistry::default();
        registry.associate_pid(service_pid, "base".to_string());

        let mut killed = Vec::new();
        for mut child in [service, orphan] {
            wait_for_exit(&child);
            reap_child_with(libc::P_PID, child.id(), &mut registry, |process_group| {
                // While the leader exists, no other group can have this ID. Signal 0 only
                // checks whether it does.
                let leader_exists = unsafe { libc::kill(process_group, 0) } == 0;
                killed.push((process_group, leader_exists));
            })
            .unwrap();
            child.wait().expect_err("the child must have been reaped");
        }

        assert_eq!(killed, [(service_pid, true)]);
    }

    #[test]
    fn exit_of_a_service_without_other_processes_is_returned_at_once() {
        // The second one is not even in a process group of its own.
        let alone_in_its_group = shell("exit 3").process_group(0).spawn().unwrap();
        let without_group = shell("exit 3").spawn().unwrap();

        for mut service in [alone_in_its_group, without_group] {
            let mut registry = ServiceRegistry::default();
            registry.associate_pid(service.id() as libc::pid_t, "base".to_string());
            wait_for_exit(&service);

            let child =
                reap_child_with(libc::P_PID, service.id(), &mut registry, kill_process_group);

            let child = child.unwrap().expect("there is nothing to wait for");
            let exit = ("base".to_string(), ProcessExit::Normal(3));
            assert_eq!(child.service, Some(exit));
            service
                .wait()
                .expect_err("the service must have been reaped");
        }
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
