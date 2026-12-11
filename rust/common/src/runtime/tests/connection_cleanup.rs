use super::connection::combine_connection_results;

#[test]
fn connection_cleanup_error_is_preserved_when_request_also_failed() {
    let result = combine_connection_results(
        Err(anyhow::anyhow!("request failed")),
        Err(anyhow::anyhow!("cleanup failed")),
    )
    .unwrap_err();
    let message = format!("{result:#}");
    assert!(message.contains("request failed"), "{message}");
    assert!(
        message.contains("connection cleanup also failed"),
        "{message}"
    );
    assert!(message.contains("cleanup failed"), "{message}");
}

#[test]
fn connection_result_keeps_the_single_failure_without_extra_context() {
    let request_error =
        combine_connection_results(Err(anyhow::anyhow!("request failed")), Ok(())).unwrap_err();
    assert_eq!(format!("{request_error:#}"), "request failed");

    let cleanup_error =
        combine_connection_results(Ok(()), Err(anyhow::anyhow!("cleanup failed"))).unwrap_err();
    assert_eq!(format!("{cleanup_error:#}"), "cleanup failed");
}
