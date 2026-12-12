use super::*;

#[tokio::test(start_paused = true)]
async fn handshake_rejection_tail_flushes_after_the_listener_becomes_idle() {
    let mut admission = HandshakeAdmission::new();
    admission.slots = Arc::new(Semaphore::new(0));
    for _ in 0..3 {
        assert!(admission.try_acquire().is_none());
    }
    assert_eq!(admission.rejected, 3);

    tokio::time::advance(REPORT_INTERVAL).await;
    admission.report_if_due();
    assert_eq!(admission.rejected, 0);
    assert_eq!(admission.last_report, Instant::now());
}

#[tokio::test(start_paused = true)]
async fn handshake_report_tick_does_not_emit_an_empty_summary() {
    let mut admission = HandshakeAdmission::new();
    let last_report = admission.last_report;

    tokio::time::advance(REPORT_INTERVAL).await;
    admission.report_if_due();

    assert_eq!(admission.rejected, 0);
    assert_eq!(admission.last_report, last_report);
}
