use super::*;
use std::{ffi::OsString, io::Read, os::unix::ffi::OsStringExt, time::Instant};

#[test]
fn non_unicode_arguments_fail_cleanly_without_leaking_values_or_creating_database() {
    let mut invalid = b"private-invalid-argument-".to_vec();
    invalid.push(0xff);
    let invalid = OsString::from_vec(invalid);
    for arguments in [
        vec![OsString::from("--host"), invalid.clone()],
        vec![OsString::from("--port"), invalid.clone()],
        vec![invalid],
    ] {
        let directory = TestDirectory::new();
        let mut child = ChildGuard(
            Command::new(env!("CARGO_BIN_EXE_p2p"))
                .args(&arguments)
                .current_dir(&directory.0)
                .env("P2P_TURN_SECRET", "p2p-arguments-test-secret")
                .env("P2P_TURN_PUBLIC_IP", "127.0.0.1")
                .env("P2P_TURN_BIND_IP", "127.0.0.1")
                .env("P2P_TURN_RELAY_BIND_IP", "127.0.0.1")
                .env("P2P_TURN_PORT", "0")
                .env("P2P_TURN_REALM", "p2p-arguments-test")
                .env("P2P_TURN_TTL_SECONDS", "600")
                .env("P2P_TURN_RELAY_MIN_PORT", "55000")
                .env("P2P_TURN_RELAY_MAX_PORT", "60000")
                .env("DATA_DATABASE_URL", "sqlite://arguments.data?mode=rwc")
                .env("DATA_CACHE_TYPE", "memory")
                .env("DATA_AUTO_MIGRATE", "true")
                .env("DATA_MAX_CONNECTIONS", "3")
                .env("DATA_MIN_CONNECTIONS", "1")
                .env("RUNTIME_DIR", &directory.0)
                .env("RUST_LOG", "error")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "invalid arguments must fail promptly"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut output = String::new();
        child
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        #[cfg(feature = "official")]
        for entry in std::fs::read_dir(directory.0.join("logs/p2p")).unwrap() {
            output.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
        }
        assert_eq!(
            status.code(),
            Some(2),
            "invalid arguments must return a normal startup error: {output}"
        );
        assert!(
            output.contains("Unicode"),
            "error must identify invalid encoding: {output}"
        );
        assert!(
            !output.contains("panicked"),
            "argument parsing must not panic: {output}"
        );
        assert!(
            !output.contains("private-invalid-argument"),
            "error must not echo raw invalid arguments"
        );
        assert!(
            !directory.0.join("arguments.data").exists(),
            "argument errors must precede data initialization"
        );
    }
}
