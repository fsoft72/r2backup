//! The binary itself: commands that need no bucket, and exit codes.

use std::process::{Command, Output};

/// Runs r2backup with the given arguments.
fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_r2backup"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn help_exits_zero() {
    let out = run(&["help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("r2backup cvf"));
}

#[test]
fn keygen_prints_a_key_pair() {
    let out = run(&["keygen"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert!(text.contains("AGE-SECRET-KEY-1") && text.contains("public key: age1"));
}

#[test]
fn errors_exit_two() {
    let out = run(&["tf", "--config", "/no/such/config.toml"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/no/such/config.toml"));
    let out = run(&["nonsense"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"));
}
