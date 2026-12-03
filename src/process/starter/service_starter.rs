use std::io;
use std::process::Command;

use crate::config::ServiceConfig;

pub(super) fn start_service(service: &ServiceConfig) -> io::Result<u32> {
    let child = Command::new(&service.execution.program)
        .args(&service.execution.args)
        .spawn()?;

    Ok(child.id())
}
