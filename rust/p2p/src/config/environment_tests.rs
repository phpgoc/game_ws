use super::*;
use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    process::{Command, Output},
};

const SECRET: &str = "environment-validation-secret";
const PROBE: &str = "config::environment_tests::environment_probe";
const TURN_FIELDS: &[&str] = &[
    "P2P_TURN_PUBLIC_IP",
    "P2P_TURN_BIND_IP",
    "P2P_TURN_RELAY_BIND_IP",
    "P2P_TURN_PORT",
    "P2P_TURN_RELAY_MIN_PORT",
    "P2P_TURN_RELAY_MAX_PORT",
    "P2P_TURN_REALM",
    "P2P_TURN_SECRET",
    "P2P_TURN_TTL_SECONDS",
];

fn probe_command() -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", PROBE, "--ignored", "--nocapture"])
        .env_clear()
        .env("P2P_TURN_PUBLIC_IP", "127.0.0.1")
        .env("P2P_TURN_BIND_IP", "127.0.0.1")
        .env("P2P_TURN_RELAY_BIND_IP", "127.0.0.1")
        .env("P2P_TURN_SECRET", SECRET);
    command
}

fn assert_probe_succeeded(output: Output) {
    assert!(
        output.status.success(),
        "environment probe failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn non_unicode_turn_settings_are_rejected_without_echoing_the_value() {
    let mut failures = Vec::new();
    for &key in TURN_FIELDS {
        let mut value = b"private-invalid-environment-value-".to_vec();
        value.push(0xff);
        let output = probe_command()
            .env(key, OsString::from_vec(value))
            .env("P2P_TEST_INVALID_FIELD", key)
            .output()
            .unwrap();
        if !output.status.success() {
            failures.push(format!(
                "{key}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn absent_optional_turn_settings_keep_defaults() {
    assert_probe_succeeded(probe_command().output().unwrap());
}

#[test]
fn empty_turn_settings_are_not_treated_as_absent() {
    for &key in TURN_FIELDS {
        assert_probe_succeeded(
            probe_command()
                .env(key, "")
                .env("P2P_TEST_INVALID_FIELD", key)
                .output()
                .unwrap(),
        );
    }
}

#[test]
fn missing_turn_secret_remains_a_configuration_error() {
    assert_probe_succeeded(
        probe_command()
            .env_remove("P2P_TURN_SECRET")
            .env("P2P_TEST_INVALID_FIELD", "P2P_TURN_SECRET")
            .output()
            .unwrap(),
    );
}

#[test]
#[ignore = "subprocess helper called by environment tests"]
fn environment_probe() {
    let result = P2pServiceConfig::from_env();
    if let Ok(key) = env::var("P2P_TEST_INVALID_FIELD") {
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("invalid {key} must not silently use defaults"),
        };
        let message = format!("{error:#}\n{error:?}");
        // Numeric/address errors use the complete environment name; semantic
        // validation may identify the field through its existing domain label.
        let field = match (key.as_str(), env::var(&key)) {
            (_, Err(env::VarError::NotUnicode(_))) => &key,
            ("P2P_TURN_REALM", _) => "realm",
            ("P2P_TURN_SECRET", _) => "secret",
            _ => &key,
        };
        assert!(
            message.contains(&key) || message.contains(field),
            "configuration error must identify {key}: {message}",
        );
        assert!(!message.contains("private-invalid-environment-value"));
        assert!(!message.contains(SECRET));
    } else {
        let config = result.unwrap();
        assert_eq!(config.turn.listen_addr.port(), DEFAULT_TURN_PORT);
        assert_eq!(config.turn.relay_min_port, DEFAULT_RELAY_MIN_PORT);
        assert_eq!(config.turn.relay_max_port, DEFAULT_RELAY_MAX_PORT);
        assert_eq!(config.turn.realm, DEFAULT_REALM);
        assert_eq!(config.turn.credential_ttl_seconds, DEFAULT_TTL_SECONDS);
        assert_eq!(config.turn.turn_secret, SECRET);
        config.validate().unwrap();
    }
}
