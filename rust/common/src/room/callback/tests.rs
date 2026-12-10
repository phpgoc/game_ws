use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Payload(Arc<AtomicUsize>);

impl Drop for Payload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn callback_success_preserves_values_and_callback_failure_drops_its_payload_once() {
    assert_eq!(catch_callback(|| Some(7)), Some(Some(7)));
    assert_eq!(catch_callback(|| None::<i32>), Some(None));
    let dropped = Arc::new(AtomicUsize::new(0));
    let payload = Payload(dropped.clone());
    assert_eq!(catch_callback(|| std::panic::panic_any(payload)), None);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}
