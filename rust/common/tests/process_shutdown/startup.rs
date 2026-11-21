use super::*;
use ws_common::{RuntimeShutdownSignal, runtime_stop_channel};

#[tokio::test]
async fn registered_signals_are_buffered_before_startup_and_runtime_errors_survive_drain() {
    for signal in ["-TERM", "-INT"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut child = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "startup::startup_shutdown_process_helper",
                    "--test-threads=1",
                ])
                .env(
                    "WS_COMMON_STARTUP_CONTROL_ADDR",
                    listener.local_addr().unwrap().to_string(),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        expect_marker(&mut socket, 1).await;
        assert!(
            Command::new("kill")
                .args([signal, &child.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "registered {signal} must be retained before the startup future is polled"
        );
        socket.write_all(&[2]).await.unwrap();
        expect_marker(&mut socket, 3).await;
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "startup must remain owned until its work completes"
        );
        socket.write_all(&[4]).await.unwrap();
        expect_marker(&mut socket, 5).await;
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "shutdown must wait for runtime drain"
        );
        socket.write_all(&[6]).await.unwrap();
        expect_marker(&mut socket, 7).await;
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            status.success(),
            "{signal} helper assertions must pass: {status}"
        );
    }
}

async fn expect_marker(socket: &mut TcpStream, expected: u8) {
    let mut marker = [0];
    tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut marker))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(marker, [expected]);
}

#[tokio::test]
#[ignore = "subprocess helper, started by registered_signals_are_buffered_before_startup_and_runtime_errors_survive_drain"]
async fn startup_shutdown_process_helper() {
    let address = std::env::var("WS_COMMON_STARTUP_CONTROL_ADDR").expect("child-only address");
    let shutdown = RuntimeShutdownSignal::new().unwrap();
    let (stop, mut signal) = runtime_stop_channel();
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(&[1]).await.unwrap();
    expect_marker(&mut socket, 2).await;
    let result: anyhow::Result<()> = shutdown
        .run_until_shutdown(
            async {
                socket.write_all(&[3]).await.unwrap();
                expect_marker(&mut socket, 4).await;
                signal.stopped().await;
                socket.write_all(&[5]).await.unwrap();
                expect_marker(&mut socket, 6).await;
                anyhow::bail!("preserved runtime failure after drain");
            },
            stop,
        )
        .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "preserved runtime failure after drain"
    );
    socket.write_all(&[7]).await.unwrap();
}
