use super::*;

#[tokio::test]
async fn capacity_evicts_the_oldest_batch_and_preserves_recent_challenges() {
    let now = Instant::now();
    let nonces =
        Mutex::new(HashMap::from_iter((0..MAX_NONCES).map(|index| {
            (index.to_string(), now + Duration::from_millis(index as u64))
        })));
    reserve_challenge(&nonces).await;
    let entries = nonces.lock().await;
    assert_eq!(entries.len(), MAX_NONCES * 3 / 4);
    for index in 0..MAX_NONCES {
        assert_eq!(
            entries.contains_key(&index.to_string()),
            index >= MAX_NONCES / 4
        );
    }
}

#[tokio::test]
async fn expired_unused_challenges_are_swept_without_removing_valid_ones() {
    let now = Instant::now();
    let nonces = Mutex::new(HashMap::from([
        ("expired".to_owned(), now - NONCE_LIFETIME),
        (
            "valid".to_owned(),
            now - NONCE_LIFETIME + Duration::from_millis(1),
        ),
        ("new".to_owned(), now),
    ]));
    maintain(&nonces, now).await;
    let entries = nonces.lock().await;
    assert_eq!(entries.len(), 2);
    assert!(entries.contains_key("valid"));
    assert!(entries.contains_key("new"));
}

#[tokio::test]
async fn capacity_evicts_one_oldest_batch_and_periodic_sweep_reclaims_expired_entries() {
    let now = Instant::now();
    let mut entries: HashMap<_, _> = (0..MAX_NONCES - 1)
        .map(|index| (index.to_string(), now - NONCE_LIFETIME))
        .collect();
    entries.insert("live".to_owned(), now);
    let nonces = Mutex::new(entries);
    reserve_challenge(&nonces).await;
    assert_eq!(nonces.lock().await.len(), MAX_NONCES * 3 / 4);

    // 未满载时的后续报文不会再次扫描整张表。
    reserve_challenge(&nonces).await;
    assert_eq!(nonces.lock().await.len(), MAX_NONCES * 3 / 4);

    maintain(&nonces, now).await;
    assert_eq!(
        *nonces.lock().await,
        HashMap::from([("live".to_owned(), now)])
    );
}
