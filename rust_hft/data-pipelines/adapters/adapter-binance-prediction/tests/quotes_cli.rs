use std::process::Command;

#[cfg(unix)]
#[test]
fn invalid_text_is_a_usage_error_without_echoing_or_panicking() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let output = Command::new(env!("CARGO_BIN_EXE_binance-prediction-quotes"))
        .env_clear()
        .arg("detail")
        .arg(OsStr::from_bytes(b"private-\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.starts_with("Usage:"));
    assert!(!message.contains("private-"));
}

#[test]
fn missing_prediction_credentials_fail_closed_even_with_generic_binance_keys() {
    let output = Command::new(env!("CARGO_BIN_EXE_binance-prediction-quotes"))
        .env_clear()
        .env("BINANCE_API_KEY", "unrelated-key")
        .env("BINANCE_SECRET", "unrelated-secret")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("BINANCE_PREDICTION_API_KEY"));
    assert!(message.contains("BINANCE_PREDICTION_API_SECRET"));
    assert!(!message.contains("unrelated"));
}
