//! Buginit's messages on the console.
//!
//! Writing to a console can fail, or take any length of time, for example after Ctrl+S. The
//! event loop must not notice either. So `log!` only adds a message to a queue, and a thread
//! that does nothing else writes it.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    mem,
    os::{fd::RawFd, unix::fs::OpenOptionsExt},
    ptr,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

/// Size of the queue. When it is full, the oldest message in it is dropped. The thread can hold
/// as many messages again, which it has already taken. One message usually has less than 100
/// bytes, so all of them together never take much memory.
pub(crate) const MAX_WAITING: usize = 4096;

/// Pause after a failed attempt to open the console or to write to it.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Prints a line like `println!`, but never waits for the console and never fails.
macro_rules! log {
    ($($message:tt)*) => {
        $crate::console::QUEUE.add(format!($($message)*))
    };
}
pub(crate) use log;

/// It needs no initialization that could fail.
pub(crate) static QUEUE: Queue = Queue::new();

pub(crate) struct Queue {
    waiting: Mutex<Waiting>,
    added: Condvar,
}

/// Messages that the thread has not taken yet.
#[derive(Default)]
struct Waiting {
    /// Number of messages that were dropped before the first one in `messages`.
    lost: usize,
    messages: VecDeque<String>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            waiting: Mutex::new(Waiting {
                lost: 0,
                messages: VecDeque::new(),
            }),
            added: Condvar::new(),
        }
    }

    /// Nobody uses the console while holding the lock, so this takes only a moment.
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add(&self, message: String) {
        let mut waiting = self.lock();
        if waiting.messages.len() == MAX_WAITING {
            // The newest messages matter most, because they show the current state.
            waiting.messages.pop_front();
            waiting.lost += 1;
        }
        waiting.messages.push_back(message);
        self.added.notify_one();
    }

    /// Takes all messages. If there are none, it waits for the next one.
    fn take(&self) -> Waiting {
        let mut waiting = self
            .added
            .wait_while(self.lock(), |waiting| waiting.messages.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        mem::take(&mut waiting)
    }
}

/// Starts the thread that writes the messages. If that fails, Buginit works without them.
pub(crate) fn start() {
    let result = thread::Builder::new().spawn(|| {
        block_signals();
        write_messages(&QUEUE, || open_console(libc::STDOUT_FILENO, 0))
    });

    if let Err(error) = result {
        // The main thread must never wait for the console, so there is only this one attempt.
        let message = format!(
            "Buginit console error: no messages will follow, failed to start the logging thread: {error}\n"
        );
        let _ = open_console(libc::STDOUT_FILENO, libc::O_NONBLOCK)
            .and_then(|mut console| console.write_all(message.as_bytes()));
    }
}

/// `SIGCHLD` could interrupt a write in the middle of a line, and the output of a service could
/// end up there. The other threads still receive it.
fn block_signals() {
    unsafe {
        let mut signals = mem::zeroed();
        libc::sigfillset(&mut signals);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, ptr::null_mut());
    }
}

/// Writes all messages in their order to the console that `open` returns.
pub(crate) fn write_messages<W: Write>(
    queue: &Queue,
    mut open: impl FnMut() -> io::Result<W>,
) -> ! {
    let mut console = open().ok();
    loop {
        let Waiting { lost, messages } = queue.take();
        let report = (lost > 0).then(|| format!("Buginit console error: messages lost: {lost}"));

        for message in report.into_iter().chain(messages) {
            // Services can only write to the console between two calls, so each line gets one.
            let line = message + "\n";
            // Every error is handled in the same way, because the console may work again later.
            // After a hangup, for example, a terminal only does so if it is opened again.
            while console
                .as_mut()
                .is_none_or(|console| console.write_all(line.as_bytes()).is_err())
            {
                thread::sleep(RETRY_DELAY);
                console = open().ok();
            }
        }
    }
}

/// Opens the console that `stdout` refers to, for Buginit alone.
///
/// Services inherit `stdout`, and each of them can make it non-blocking for all others. This
/// also affects a duplicate of the descriptor, but not a console that has been opened again.
fn open_console(stdout: RawFd, flags: libc::c_int) -> io::Result<File> {
    // Appending only makes a difference if the output goes to a regular file.
    let open = |path: &str| File::options().append(true).custom_flags(flags).open(path);
    // Without /proc, there is still the console that the kernel has opened for PID 1.
    open(&format!("/proc/self/fd/{stdout}")).or_else(|_| open("/dev/console"))
}

/// Without a usable console, the kernel starts PID 1 with closed standard streams. The Rust
/// runtime then opens `/dev/null` instead, and aborts if that does not exist either. So this
/// function runs earlier and leaves no stream closed.
///
/// If it uses `/dev/null`, all messages go there, even if a console becomes available later.
extern "C" fn open_missing_streams() {
    for stream in 0..=2 {
        unsafe {
            // `open` uses the lowest free descriptor, which is this one. The root directory
            // always exists, and writing to it fails, as with a closed stream.
            if libc::fcntl(stream, libc::F_GETFD) == -1
                && libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) == -1
            {
                libc::open(c"/".as_ptr(), libc::O_RDONLY);
            }
        }
    }
}

/// The C library calls the functions in this section before the Rust runtime starts.
#[used]
#[unsafe(link_section = ".init_array")]
static BEFORE_RUNTIME: extern "C" fn() = open_missing_streams;

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        net::Shutdown,
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::{
                net::{UnixDatagram, UnixStream},
                process::CommandExt,
            },
        },
        process::Command,
        sync::mpsc,
        time::Instant,
    };

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// A console, and the lines that arrive there.
    fn console() -> (UnixStream, impl Iterator<Item = String>) {
        let (console, output) = UnixStream::pair().unwrap();
        output.set_read_timeout(Some(TIMEOUT)).unwrap();
        (console, BufReader::new(output).lines().map(Result::unwrap))
    }

    #[test]
    fn messages_are_written_although_the_console_fails() {
        // With a pipe, a process that another test starts could still have a copy of the reader.
        let (broken, other_end) = UnixStream::pair().unwrap();
        other_end.shutdown(Shutdown::Read).unwrap();
        let (mut full, _other_end) = UnixStream::pair().unwrap();
        full.set_nonblocking(true).unwrap();
        while full.write(&[0; 4096]).is_ok() {}
        for (mut console, expected) in [(&broken, libc::EPIPE), (&full, libc::EAGAIN)] {
            let error = console.write(b"x").unwrap_err();
            assert_eq!(error.raw_os_error(), Some(expected));
        }

        let (first, mut first_lines) = console();
        let hang_up = first.try_clone().unwrap();
        let (second, mut second_lines) = console();
        let mut consoles = [
            Err(io::ErrorKind::NotFound.into()),
            Ok(broken),
            Ok(full),
            Ok(first),
            Ok(second),
        ]
        .into_iter();
        static QUEUE: Queue = Queue::new();
        let start = Instant::now();
        thread::spawn(move || write_messages(&QUEUE, move || consoles.next().unwrap()));

        for message in ["one", "two"] {
            QUEUE.add(message.to_string());
            assert_eq!(first_lines.next().unwrap(), message);
        }
        // Without a pause after each of the three failures, the thread would keep a CPU busy.
        assert!(start.elapsed() >= 3 * RETRY_DELAY);

        hang_up.shutdown(Shutdown::Write).unwrap();
        for message in ["three", "four"] {
            QUEUE.add(message.to_string());
            assert_eq!(second_lines.next().unwrap(), message);
        }
    }

    #[test]
    fn each_line_is_written_with_one_call() {
        // Between two calls, the output of a service could end up in the middle of the line.
        // Each call arrives as a datagram of its own here.
        let (console, output) = UnixDatagram::pair().unwrap();
        output.set_read_timeout(Some(TIMEOUT)).unwrap();
        let console = File::from(OwnedFd::from(console));
        static QUEUE: Queue = Queue::new();
        thread::spawn(move || write_messages(&QUEUE, move || console.try_clone()));

        QUEUE.add("message".to_string());
        let mut buffer = [0; 100];
        let length = output.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], b"message\n");
    }

    #[test]
    fn full_queue_drops_the_oldest_messages_and_reports_how_many() {
        // Nobody takes any messages, as if the console was blocked, or as if the thread could
        // not be started.
        static QUEUE: Queue = Queue::new();
        let (done, all_added) = mpsc::channel();
        thread::spawn(move || {
            (0..3 * MAX_WAITING).for_each(|number| QUEUE.add(number.to_string()));
            done.send(()).unwrap();
        });
        assert_eq!(all_added.recv_timeout(TIMEOUT), Ok(()), "adding blocks");

        let (console, mut lines) = console();
        thread::spawn(move || write_messages(&QUEUE, move || console.try_clone()));

        let lost = 2 * MAX_WAITING;
        assert_eq!(
            lines.next().unwrap(),
            format!("Buginit console error: messages lost: {lost}")
        );
        let newest = (lost..3 * MAX_WAITING).map(|number| number.to_string());
        assert!(lines.by_ref().take(MAX_WAITING).eq(newest));

        // The loss is reported only once.
        QUEUE.add("next".to_string());
        assert_eq!(lines.next().unwrap(), "next");
    }

    #[test]
    fn child_processes_cannot_change_the_flags_of_the_console() {
        let (_reader, inherited) = io::pipe().unwrap();
        let console = open_console(inherited.as_raw_fd(), 0).unwrap();

        let mut child = Command::new("/bin/true");
        child.stdout(inherited.try_clone().unwrap());
        unsafe {
            // This runs in the child process.
            child.pre_exec(|| match libc::fcntl(1, libc::F_SETFL, libc::O_NONBLOCK) {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        assert!(child.status().unwrap().success());

        let is_non_blocking =
            |descriptor| unsafe { libc::fcntl(descriptor, libc::F_GETFL) & libc::O_NONBLOCK != 0 };
        assert!(is_non_blocking(inherited.as_raw_fd()));
        assert!(!is_non_blocking(console.as_raw_fd()));
        // Child processes do not even inherit this one.
        let flags = unsafe { libc::fcntl(console.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags, libc::FD_CLOEXEC);
    }
}
