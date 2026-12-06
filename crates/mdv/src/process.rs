//! Child commands never inherit metadata belonging to the parent's single tell request.
use std::{ffi::OsStr, process::Command};

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("PCTL_TELL_RECEIPT")
        .env_remove("PCTL_TELL_SENDER_HOST");
    command
}
