//! Usage: console-control stop|continue
//!
//! Stops the terminal on standard output, like Ctrl+S, and makes this descriptor non-blocking
//! for all processes that have inherited it. Or lets the terminal continue, like Ctrl+Q.
//! BusyBox can do neither.

use std::{env, ffi::c_int, io};

unsafe extern "C" {
    fn fcntl(descriptor: c_int, command: c_int, ...) -> c_int;
    fn tcflow(descriptor: c_int, action: c_int) -> c_int;
}

const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;
const TCOOFF: c_int = 0;
const TCOON: c_int = 1;

fn main() {
    let result = match env::args().nth(1).as_deref() {
        Some("stop") => unsafe { fcntl(1, F_SETFL, O_NONBLOCK) | tcflow(1, TCOOFF) },
        Some("continue") => unsafe { tcflow(1, TCOON) },
        argument => panic!("unknown argument {argument:?}"),
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
}
