use super::*;

/// 主动退房一次持锁摘除席位和占房记录，不给已离开的玩家保留重连位置。
pub(super) async fn leave_explicitly<'a>(
    shared: &'a Arc<Mutex<SignalingState>>,
    session_id: SessionId,
    sender: Sender,
    needs_leave: &mut bool,
) -> PendingDispatch<'a> {
    let mut state = shared.lock().await;
    if !sender.can_process_requests() {
        return Vec::new().into();
    }
    #[cfg(feature = "official")]
    let reservation = state.claims.take(session_id);
    let membership = state.memberships.remove(&session_id);
    let mut deliveries = remove_peer(state, membership);
    // 占房释放可能需要异步等待。在此之前提交退房，断线时无需再排队取得房间锁。
    *needs_leave = false;
    let ack = response_delivery(sender, P2pRoutes::LEAVE as i32, WsResponseCode::OK);
    #[cfg(feature = "official")]
    if let Some(reservation) = reservation {
        deliver(deliveries);
        official_room::release(reservation).await;
        return vec![ack].into();
    }
    deliveries.push(ack);
    deliveries
}

/// 被动断线保留原有重连宽限期。
pub(super) async fn leave_room(
    shared: &Arc<Mutex<SignalingState>>,
    session_id: SessionId,
) -> PendingDispatch<'_> {
    let mut state = shared.lock().await;
    let membership = state.memberships.remove(&session_id);
    #[cfg(feature = "official")]
    if let Some(member) = &membership {
        state.claims.disconnect(shared, session_id, member);
    }
    remove_peer(state, membership)
}

fn remove_peer(
    mut state: tokio::sync::MutexGuard<'_, SignalingState>,
    membership: Option<Membership>,
) -> PendingDispatch<'_> {
    let Some(membership) = membership else {
        return Vec::new().into();
    };
    let mut peer_delivery = None;
    let mut remove_room = false;
    if let Some(room) = state.rooms.get_mut(&membership.key) {
        room.peers[membership.position] = None;
        room.pairing_id = None;
        room.turn_offered = false;
        if let Some(peer) = room.peers[1 - membership.position].as_mut() {
            // 补位后需要重新直连，必要时重新申请 TURN 凭证。
            peer.direct_result = None;
            peer_delivery = Some(event_delivery(
                peer.sender.clone(),
                P2pWsCode::PEER_LEFT,
                &WsP2pPeerLeftEvent {
                    peer_position: membership.position as i32,
                },
            ));
        }
        remove_room = room.peers.iter().all(Option::is_none);
    }
    if remove_room {
        state.rooms.remove(&membership.key);
    }
    PendingDispatch::ordered(peer_delivery.into_iter().collect(), state)
}
