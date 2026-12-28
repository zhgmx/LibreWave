#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

#[test]
fn invalid_command_bytes_fail_without_printing_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(OsStr::from_bytes(b"\xff"))
        .output()
        .expect("start xtask");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert_eq!(output.stderr, b"xtask: command must be UTF-8\n");
}

#[test]
fn build_failure_names_the_requested_artifacts() {
    for (task, artifacts) in [
        ("dev-install", "CLI and daemon binaries"),
        ("dev-status", "CLI and daemon binaries"),
        ("dev-uninstall", "CLI binary"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg(task)
            .env("CARGO", "false")
            .output()
            .expect("start xtask");
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8(output.stderr).expect("diagnostic"),
            format!("xtask: cargo did not build the current runnable {artifacts}\n")
        );
    }
}
