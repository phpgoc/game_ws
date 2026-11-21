use super::*;

fn parse(args: &[&str]) -> anyhow::Result<String> {
    parse_arguments(args.iter().map(OsString::from))
}

#[test]
fn defaults_and_explicit_arguments_preserve_existing_behavior() {
    assert_eq!(parse(&[]).unwrap(), "0.0.0.0:9005");
    assert_eq!(parse(&["--host", "127.0.0.1"]).unwrap(), "127.0.0.1:9005");
    assert_eq!(parse(&["--port", "0"]).unwrap(), "0.0.0.0:0");
    assert_eq!(
        parse(&["--port", "65535", "--host", "localhost"]).unwrap(),
        "localhost:65535"
    );
    assert_eq!(
        parse(&["--host", "[::1]", "--port", "19005"]).unwrap(),
        "[::1]:19005"
    );
    assert_eq!(
        parse(&["--port", "9005", "--port", "19005"]).unwrap(),
        "0.0.0.0:19005"
    );
}

#[test]
fn missing_values_and_invalid_ports_return_field_errors() {
    for flag in ["--host", "--port"] {
        let error = parse(&[flag]).unwrap_err();
        assert!(error.to_string().contains(flag));
        assert!(error.to_string().contains("requires a value"));
    }
    for port in ["", "-1", "65536", "abc", "1.5", " 9005", "9005 "] {
        let error = parse(&["--port", port]).unwrap_err();
        assert!(error.to_string().contains("--port"));
    }
    assert!(
        parse(&["--unknown"])
            .unwrap_err()
            .to_string()
            .contains("unknown argument")
    );
}

#[cfg(any(unix, windows))]
fn assert_non_unicode_arguments(invalid: OsString) {
    for (args, field) in [
        (vec![OsString::from("--host"), invalid.clone()], "--host"),
        (vec![OsString::from("--port"), invalid.clone()], "--port"),
        (vec![invalid], "argument names"),
    ] {
        let error = parse_arguments(args).unwrap_err();
        for message in [
            error.to_string(),
            format!("{error:#}"),
            format!("{error:?}"),
        ] {
            assert!(message.contains(field), "{message}");
            assert!(message.contains("Unicode"), "{message}");
            assert!(!message.contains("private-invalid-argument"), "{message}");
        }
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_names_and_values_return_sanitized_errors() {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = b"private-invalid-argument-".to_vec();
    bytes.push(0xff);
    assert_non_unicode_arguments(OsString::from_vec(bytes));
}

#[cfg(windows)]
#[test]
fn unpaired_utf16_names_and_values_return_sanitized_errors() {
    use std::os::windows::ffi::OsStringExt;
    let mut wide = "private-invalid-argument-"
        .encode_utf16()
        .collect::<Vec<_>>();
    wide.push(0xd800);
    assert_non_unicode_arguments(OsString::from_wide(&wide));
}
