//! Bounded LIPC replies and process-group child retirement backed by
//! `kindle_hw::system::CommandPool`.

use super::PlatformError;
use kindle_hw::system::{BoundedCommandOptions, CommandPool};
use std::{io, path::Path, time::Duration};

const MAX_OUTPUT_BYTES: usize = 4096;
const OPERATION_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_COMMAND_SLOTS: u32 = 8;

const COMMAND_OPTIONS: BoundedCommandOptions = BoundedCommandOptions {
    max_output_bytes: MAX_OUTPUT_BYTES,
    reject_on_overflow: true,
    kill_process_group: true,
};

static COMMANDS: CommandPool = CommandPool::new(MAX_COMMAND_SLOTS);

#[cfg(test)]
pub(super) fn exclusive_registry_fixture() -> std::sync::MutexGuard<'static, ()> {
    static FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    FIXTURE.lock().unwrap_or_else(|error| error.into_inner())
}

fn map_command_error(error: io::Error) -> PlatformError {
    match error.kind() {
        io::ErrorKind::TimedOut => PlatformError::Operation("LIPC operation timed out".into()),
        io::ErrorKind::WouldBlock => {
            PlatformError::Operation("LIPC child cleanup capacity is exhausted".into())
        }
        io::ErrorKind::InvalidData => {
            let message = error.to_string();
            if message.contains("exceeded") {
                PlatformError::Operation("LIPC output exceeds its 4096-byte budget".into())
            } else {
                PlatformError::Operation("LIPC output is not valid UTF-8".into())
            }
        }
        io::ErrorKind::Interrupted => {
            PlatformError::Operation("LIPC operation was cancelled".into())
        }
        io::ErrorKind::Other => PlatformError::Operation("LIPC operation was rejected".into()),
        _ => PlatformError::Io(error),
    }
}

fn run_in_pool(
    pool: &CommandPool,
    program: &Path,
    arguments: &[&str],
    timeout: Duration,
) -> Result<String, PlatformError> {
    let program_str = program
        .to_str()
        .ok_or_else(|| PlatformError::Operation("LIPC program path is not valid UTF-8".into()))?;
    pool.run(program_str, arguments, timeout, COMMAND_OPTIONS, || false)
        .map_err(map_command_error)
}

fn quiesce_pool(pool: &CommandPool, timeout: Duration) -> Result<(), PlatformError> {
    if pool.quiesce(timeout) {
        Ok(())
    } else {
        Err(PlatformError::Operation(
            "LIPC command ownership is still active or unconfirmed".into(),
        ))
    }
}

pub(super) fn run_command(program: &Path, arguments: &[&str]) -> Result<String, PlatformError> {
    run_in_pool(&COMMANDS, program, arguments, OPERATION_TIMEOUT)
}

pub(super) fn quiesce_commands(timeout: Duration) -> Result<(), PlatformError> {
    quiesce_pool(&COMMANDS, timeout)
}

#[cfg(test)]
#[path = "native_command_tests.rs"]
mod tests;
