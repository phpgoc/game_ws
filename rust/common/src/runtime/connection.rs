//! 单条连接的有界收发、请求分发与断连清理。

use super::transport::ConnectionTasks;
use super::*;
use anyhow::Context;
use serde::Deserialize;

pub(super) struct ConnectionContext {
    pub(super) idle_timeout: Duration,
    pub(super) heartbeat_interval: Duration,
    pub(super) senders: SessionSenders,
    pub(super) registry: Arc<GameRegistry>,
    pub(super) stop_signal: StopSignal,
    pub(super) connection_permit: OwnedSemaphorePermit,
    pub(super) handshake_permit: OwnedSemaphorePermit,
}

pub(super) struct MessageRateLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl MessageRateLimiter {
    pub(super) fn new() -> Self {
        Self {
            tokens: INBOUND_MESSAGE_BURST,
            last_refill: Instant::now(),
        }
    }

    pub(super) fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens =
            (self.tokens + elapsed * INBOUND_MESSAGES_PER_SECOND).min(INBOUND_MESSAGE_BURST);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

pub(super) async fn handle_connection<S>(
    stream: S,
    peer: SocketAddr,
    session_id: SessionId,
    context: ConnectionContext,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ConnectionContext {
        idle_timeout,
        heartbeat_interval,
        senders,
        registry,
        mut stop_signal,
        connection_permit: _connection_permit,
        handshake_permit,
    } = context;
    let mut websocket_config = WebSocketConfig::default();
    websocket_config.max_message_size = Some(64 * 1024);
    websocket_config.max_frame_size = Some(16 * 1024);
    let ws = tokio::select! {
        biased;
        _ = stop_signal.stopped() => return Ok(()),
        result = accept_websocket_with_timeout(
            stream, websocket_config, WEBSOCKET_HANDSHAKE_TIMEOUT,
        ) => result?,
    };
    drop(handshake_permit);
    let (sink, mut source) = ws.split();
    let (session_sender, rx, mut disconnect_rx) = runtime_session_sender_channel_with_budget(
        OUTBOUND_QUEUE_CAPACITY,
        Arc::clone(&registry.outbound_budget),
    );
    let heartbeat_tx = session_sender.clone();
    let writer_disconnect = session_sender.disconnect.clone();
    let reader_disconnect = session_sender.disconnect.clone();
    let reader_sender = session_sender.clone();
    let (incoming_tx, mut incoming) =
        inbound_queue::channel(INBOUND_QUEUE_CAPACITY, Arc::clone(&registry.inbound_budget));

    senders
        .lock()
        .await
        .insert(session_id, session_sender.clone());

    let writer = transport::spawn(
        write_messages(sink, rx, writer_disconnect, WRITE_TIMEOUT),
        session_sender.disconnect.clone(),
    );
    // 持续读取传输层，避免异步鉴权期间漏掉 Close / EOF；应用请求仍由主循环
    // 顺序执行，有界队列和读取侧限流防止等待上游时无限缓存请求。
    let reader = transport::spawn(
        async move {
            let mut rate_limiter = MessageRateLimiter::new();
            loop {
                let frame = match tokio::time::timeout(idle_timeout, source.next()).await {
                    Ok(Some(Ok(frame))) => frame,
                    Ok(Some(Err(error))) => {
                        diagnostics::connection_reset(session_id, peer, &error);
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        debug!(session_id, peer = %peer, "idle timeout, closing connection");
                        break;
                    }
                };
                if !rate_limiter.allow() {
                    warn!(
                        target: "lan_game_security", session_id, peer = %peer,
                        "inbound message rate limit exceeded"
                    );
                    let _ = reader_sender.send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "message rate limit exceeded".into(),
                    })));
                    break;
                }
                match frame {
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => {}
                }
                if let Err(error) = incoming_tx.try_send(frame) {
                    let reason = match error {
                        inbound_queue::SendError::Full => "full",
                        inbound_queue::SendError::Closed => "closed",
                    };
                    warn!(
                        target: "lan_game_security", session_id, peer = %peer, reason,
                        "inbound request queue rejected frame"
                    );
                    break;
                }
            }
        },
        reader_disconnect,
    );
    let heartbeat = transport::spawn(
        heartbeat::run(heartbeat_tx, heartbeat_interval),
        session_sender.disconnect.clone(),
    );
    let mut tasks = ConnectionTasks {
        reader,
        writer,
        heartbeat,
    };
    let authorization_timeout = idle_timeout.min(AUTHORIZATION_TIMEOUT);
    let mut invalid_frame_diagnostics = diagnostics::InvalidFrameDiagnostics::new(session_id, peer);
    // 在调用游戏处理器前记录实际登记过会话的 slot，首次 JOIN 的回调 panic
    // 也必须能断开临时会话；捕获范围内的锁会先随 future 释放，再执行清理。
    let mut connected_slot = None;
    let handle_requests = async {
        let mut bound_slot = if registry.allow_unbound_single_game_requests {
            let slot = registry
                .first_slot()
                .expect("game registry must contain at least one handler");
            connected_slot = Some(Arc::clone(&slot));
            let Some(mut room) = lifecycle::while_connected(
                slot.room_service.lock(),
                &mut stop_signal,
                &mut disconnect_rx,
            )
            .await
            else {
                return Ok(());
            };
            room.connect(session_id);
            drop(room);
            Some(slot)
        } else {
            None
        };
        let mut bound_game_id: Option<share_type_public::GameId> = None;

        loop {
            let frame = tokio::select! {
                biased;
                _ = stop_signal.stopped() => break,
                _ = disconnect_rx.changed() => {
                    break;
                },
                frame = incoming.recv() => {
                    let Some(frame) = frame else { break };
                    frame
                }
            };
            let inbound_queue::QueuedFrame {
                message: frame,
                _budget,
            } = frame;

            let mut request = match from_message::<ClientRequest>(frame) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(err) => {
                    invalid_frame_diagnostics.record(&err);
                    continue;
                }
            };

            let request_route = request.route;
            let request_id = request_id_from_data(&request.data);

            let parsed_join = (request.route == share_type_public::Routes::JOIN as i32)
                .then(|| share_type_public::WsJoinRequest::deserialize(&request.data).ok())
                .flatten();
            let requested_game_id = request
                .data
                .get("game_id")
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .and_then(|value| share_type_public::GameId::try_from(value).ok());
            if let (Some(connected_slot), Some(cache)) =
                (bound_slot.as_ref(), registry.user_room_claim_cache.as_ref())
            {
                let identity = connected_slot
                    .room_service
                    .lock()
                    .await
                    .official_session_for_user(session_id);
                if let Some((user_id, official_session)) = identity {
                    let current = authorization::run(
                        &registry.authorization_slots,
                        authorization_timeout,
                        "SESSION",
                        cache.is_current_session(user_id, official_session),
                    )
                    .await??;
                    if !current {
                        let Some(room) = lifecycle::while_connected(
                            connected_slot.room_service.lock(),
                            &mut stop_signal,
                            &mut disconnect_rx,
                        )
                        .await
                        else {
                            break;
                        };
                        let mut dispatch = room.error_response(
                            session_id,
                            request.route,
                            share_type_public::WsResponseCode::NO_PERMISSION,
                        );
                        drop(room);
                        annotate_request_id(
                            &mut dispatch,
                            session_id,
                            request_route,
                            request_id.as_deref(),
                        );
                        deliver(dispatch, &senders).await?;
                        break;
                    }
                }
            }

            let selected_slot = if request.route == share_type_public::Routes::JOIN as i32 {
                requested_game_id
                    .and_then(|game_id| registry.slot_for_game_id(game_id))
                    .or_else(|| bound_slot.clone())
            } else {
                bound_slot.clone().or_else(|| {
                    registry
                        .allow_unbound_single_game_requests
                        .then(|| registry.first_slot())
                        .flatten()
                })
            };

            let Some(slot) = selected_slot else {
                let fallback = registry
                    .first_slot()
                    .expect("game registry must contain at least one handler");
                let code = if request.route == share_type_public::Routes::JOIN as i32 {
                    if requested_game_id.is_some() {
                        share_type_public::WsResponseCode::WRONG_GAME
                    } else {
                        share_type_public::WsResponseCode::ERROR_FORMAT
                    }
                } else {
                    share_type_public::WsResponseCode::NOT_LOGIN
                };
                let Some(room) = lifecycle::while_connected(
                    fallback.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                let mut dispatch = room.error_response(session_id, request.route, code);
                drop(room);
                annotate_request_id(
                    &mut dispatch,
                    session_id,
                    request_route,
                    request_id.as_deref(),
                );
                deliver(dispatch, &senders).await?;
                continue;
            };

            if let Some(join) = parsed_join.as_ref()
                && let Some(previous_game_id) = bound_game_id
                && previous_game_id != join.game_id
            {
                let Some(room) = lifecycle::while_connected(
                    slot.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                let mut dispatch = room.error_response(
                    session_id,
                    request.route,
                    share_type_public::WsResponseCode::WRONG_GAME,
                );
                drop(room);
                annotate_request_id(
                    &mut dispatch,
                    session_id,
                    request_route,
                    request_id.as_deref(),
                );
                deliver(dispatch, &senders).await?;
                continue;
            }

            let preparation = async {
                slot.handler
                    .lock()
                    .await
                    .normalize_common_request(&mut request);
                let valid_join = if let Some(join) = parsed_join.as_ref() {
                    let handler = slot.handler.lock().await;
                    crate::room::join_validation::is_valid(join)
                        && handler.accepts_game_id(join.game_id)
                } else {
                    false
                };
                let (join_authorization, join_claim_reservation) = if valid_join {
                    let join = parsed_join.as_ref().expect("membership join parsed");
                    let (authorization, reservation) = authorization::run(
                        &registry.authorization_slots,
                        authorization_timeout,
                        "JOIN",
                        async {
                            let authorization_future = {
                                let handler = slot.handler.lock().await;
                                handler.authorize_join(join)
                            };
                            let authorization = authorization_future.await;
                            claim_authorized_room(&registry, join, authorization).await
                        },
                    )
                    .await?;
                    (Some(authorization), reservation)
                } else {
                    (None, None)
                };
                let refresh_start_membership = if request.route
                    == share_type_public::Routes::START as i32
                    && slot
                        .handler
                        .lock()
                        .await
                        .requires_start_membership_refresh()
                {
                    let identity = slot
                        .room_service
                        .lock()
                        .await
                        .official_start_identity(session_id);
                    Some(if let Some(identity) = identity {
                        let authorized = authorization::run(
                            &registry.authorization_slots,
                            authorization_timeout,
                            "START",
                            async {
                                let authorization = slot
                                    .handler
                                    .lock()
                                    .await
                                    .refresh_start_membership(identity.clone());
                                authorization.await
                            },
                        )
                        .await?;
                        Some((identity, authorized))
                    } else {
                        None
                    })
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((
                    join_authorization,
                    join_claim_reservation,
                    refresh_start_membership,
                ))
            };
            let Some(prepared) =
                lifecycle::while_connected(preparation, &mut stop_signal, &mut disconnect_rx).await
            else {
                break;
            };
            let (join_authorization, mut join_claim_reservation, refresh_start_membership) =
                prepared?;

            let provisional_slot = if request.route == share_type_public::Routes::JOIN as i32
                && bound_slot.is_none()
            {
                connected_slot = Some(Arc::clone(&slot));
                let Some(mut room) = lifecycle::while_connected(
                    slot.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
                else {
                    break;
                };
                room.connect(session_id);
                drop(room);
                Some(Arc::clone(&slot))
            } else {
                None
            };

            // 房间状态与由它生成的消息按同一顺序提交。这里只写有界发送队列，
            // 不等待网络；后台游戏循环也须持有房间锁直到消息全部入队。
            let Some((mut room, mut handler)) = lifecycle::while_connected(
                async {
                    let room = slot.room_service.lock().await;
                    let handler = slot.handler.lock().await;
                    (room, handler)
                },
                &mut stop_signal,
                &mut disconnect_rx,
            )
            .await
            else {
                break;
            };
            let departure_claims =
                departure_claims_for_request(&registry, &room, session_id, request_route);
            let dispatch = {
                let creates_room_on_join = parsed_join
                    .as_ref()
                    .is_some_and(|join| !room.room_exists(&join.password));
                let common_failure_token = room.game_request_failure_token(session_id);
                let common_dispatch = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if join_authorization.is_some_and(|authorization| {
                        !authorization.can_join_existing_room
                            || (creates_room_on_join && !authorization.can_create_room)
                    }) {
                        Some(room.error_response(
                            session_id,
                            share_type_public::Routes::JOIN as i32,
                            share_type_public::WsResponseCode::NO_PERMISSION,
                        ))
                    } else {
                        room.handle_common_request_with_game_identity(
                            session_id,
                            &request,
                            |game_id| handler.accepts_game_id(game_id),
                            join_authorization
                                .as_ref()
                                .and_then(|authorization| authorization.user_id),
                            || handler.build_room_settings(),
                        )
                    }
                }));
                let common_dispatch = match common_dispatch {
                    Ok(dispatch) => dispatch,
                    Err(panic) => {
                        drop(handler);
                        if let Some(join) = parsed_join.as_ref() {
                            lifecycle::retire_failed_join(&mut room, &senders, session_id, join)
                                .await;
                        } else {
                            lifecycle::GameRequestFailure::new(common_failure_token, panic)
                                .retire(&mut room, &senders, session_id)
                                .await;
                        }
                        std::panic::resume_unwind(panic);
                    }
                };
                if let Some(mut dispatch) = common_dispatch {
                    // JOIN 成功后才能取得新房身份；QUIT 解绑后则沿用请求前身份。
                    // 回调可能部分修改游戏态，失败时不能只断开请求者而保留该局。
                    let completion_failure_token = room
                        .game_request_failure_token(session_id)
                        .or(common_failure_token);
                    // 通用路由的状态已提交。游戏扩展失败时，仍须把已提交的通知
                    // 按顺序交给其他成员；扩展可能改写整批消息，先保留独立快照。
                    let committed_dispatch = Dispatch {
                        messages: dispatch
                            .messages
                            .iter()
                            .filter(|message| message.recipient != session_id)
                            .cloned()
                            .collect(),
                    };
                    let mut initializing_room = false;
                    let completion = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        let join_succeeded = request.route == share_type_public::Routes::JOIN as i32
                        && dispatch.messages.iter().any(|delivery| {
                            delivery.recipient == session_id
                                && matches!(
                                    &delivery.payload,
                                    OutboundPayload::Response(RequestResponse::WithData(response))
                                        if response.route == share_type_public::Routes::JOIN as i32
                                            && response.code as i32
                                                == share_type_public::WsResponseCode::JOINED as i32
                                )
                        });
                        // 首个 JOIN 建房成功后，挂载游戏态，确保后续逻辑走具体游戏状态。
                        if join_succeeded
                            && creates_room_on_join
                            && let Some(join) = parsed_join.as_ref()
                            && room.room_key_of(session_id).as_deref()
                                == Some(join.password.as_str())
                        {
                            let room_key = join.password.clone();
                            initializing_room = true;
                            room.initialize_room_game_state(&room_key, || {
                                handler.build_game_state()
                            });
                            initializing_room = false;
                        }
                        if join_succeeded
                            && let (Some(join), Some(authorization)) =
                                (parsed_join.as_ref(), join_authorization)
                            && room.room_key_of(session_id).as_deref()
                                == Some(join.password.as_str())
                        {
                            room.set_session_active_membership(
                                session_id,
                                authorization.has_active_membership,
                            );
                        }
                        handler.after_common_request(
                            &mut room,
                            session_id,
                            &request,
                            &mut dispatch,
                        );
                    }));
                    if let Err(panic) = completion {
                        // 请求者仍沿既有 panic 出口断开，不能确认其游戏扩展已完成。
                        // 初始化未完成时移除房间，不能留下可跳过工厂的占位状态；
                        // 其余扩展先保留已提交通知，再按身份终止受损房间；
                        // 丢弃部分游戏消息，且不能终止回调中重建的同名新房间。
                        drop(handler);
                        if initializing_room {
                            if let Some(join) = parsed_join.as_ref() {
                                lifecycle::retire_failed_join(
                                    &mut room, &senders, session_id, join,
                                )
                                .await;
                            }
                        } else {
                            if let Err(error) = deliver(committed_dispatch, &senders).await {
                                warn!(
                                    session_id,
                                    ?error,
                                    "failed to deliver committed common events after game callback panic"
                                );
                            }
                            lifecycle::GameRequestFailure::new(completion_failure_token, panic)
                                .retire(&mut room, &senders, session_id)
                                .await;
                        }
                        std::panic::resume_unwind(panic);
                    }
                    dispatch
                } else {
                    match lifecycle::handle_game_request(
                        &mut room,
                        handler.as_mut(),
                        session_id,
                        request,
                        refresh_start_membership.as_ref(),
                    ) {
                        Ok(dispatch) => dispatch,
                        Err(failure) => {
                            drop(handler);
                            failure.retire(&mut room, &senders, session_id).await
                        }
                    }
                }
            };
            drop(handler);

            let joined_room = request_route == share_type_public::Routes::JOIN as i32
                && room.room_key_of(session_id).is_some();
            let accepted_join = parsed_join.as_ref().is_some_and(|join| {
                room.room_key_of(session_id).as_deref() == Some(join.password.as_str())
                    && successful_response(
                        &dispatch,
                        session_id,
                        share_type_public::Routes::JOIN as i32,
                        share_type_public::WsResponseCode::JOINED as i32,
                    )
            });
            let mut dispatch = dispatch;
            annotate_request_id(
                &mut dispatch,
                session_id,
                request_route,
                request_id.as_deref(),
            );
            let successful_departure =
                successful_common_response(&dispatch, session_id, request_route);
            if accepted_join && let Some(reservation) = &mut join_claim_reservation {
                reservation.commit();
            }
            let delivery_result = deliver(dispatch, &senders).await;
            drop(room);
            if successful_departure {
                release_user_room_claims(&registry, departure_claims).await;
            }
            if !accepted_join && let Some(reservation) = &mut join_claim_reservation {
                reservation.release().await;
            }
            delivery_result?;

            if joined_room && bound_slot.is_none() {
                bound_slot = Some(Arc::clone(&slot));
                bound_game_id = parsed_join.as_ref().map(|join| join.game_id);
            } else if provisional_slot.is_some() && !joined_room {
                let provisional = provisional_slot.expect("checked above");
                let (cleanup_dispatch, cleanup) = provisional
                    .room_service
                    .lock()
                    .await
                    .disconnect_with_cleanup_grace(session_id);
                connected_slot = None;
                deliver(cleanup_dispatch, &senders).await?;
                if let Some(cleanup) = cleanup {
                    schedule_abandoned_room_cleanup_with_claim_cache(
                        Arc::clone(&provisional.room_service),
                        Arc::clone(&senders),
                        cleanup,
                        LAST_HUMAN_DISCONNECT_GRACE,
                        registry.user_room_claim_cache.clone(),
                        registry.user_room_server_id.clone(),
                    )
                    .await;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let outcome = AssertUnwindSafe(handle_requests).catch_unwind().await;
    invalid_frame_diagnostics.finish();

    // 无论循环返回错误还是 panic，先关闭传输任务，避免已失效会话继续占用 socket。
    tasks.shutdown().await;
    // 排队请求已取消，不再等待房间锁才释放其 payload 和全服入站预算。
    // 读取任务已结束，丢弃 receiver 后不会再有新帧入队。
    drop(incoming);
    senders.lock().await.remove(&session_id);
    let cleanup_result = if let Some(slot) = connected_slot {
        let mut room = slot.room_service.lock().await;
        let (disconnect_dispatch, cleanup) = room.disconnect_with_cleanup_grace(session_id);
        let result = deliver(disconnect_dispatch, &senders).await;
        drop(room);
        if let Some(cleanup) = cleanup {
            schedule_abandoned_room_cleanup_with_claim_cache(
                Arc::clone(&slot.room_service),
                Arc::clone(&senders),
                cleanup,
                LAST_HUMAN_DISCONNECT_GRACE,
                registry.user_room_claim_cache.clone(),
                registry.user_room_server_id.clone(),
            )
            .await;
        }
        result
    } else {
        Ok(())
    };
    match outcome {
        Ok(result) => combine_connection_results(result, cleanup_result),
        Err(panic) => {
            if let Err(error) = cleanup_result {
                warn!(
                    session_id,
                    ?error,
                    "failed to deliver panicked connection cleanup"
                );
            }
            std::panic::resume_unwind(panic)
        }
    }
}

pub(super) fn combine_connection_results(
    request_result: anyhow::Result<()>,
    cleanup_result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match (request_result, cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(request_error), Err(cleanup_error)) => {
            Err(request_error.context(format!("connection cleanup also failed: {cleanup_error:#}")))
        }
    }
}

pub(super) async fn accept_websocket_with_timeout<S>(
    stream: S,
    config: WebSocketConfig,
    handshake_timeout: Duration,
) -> anyhow::Result<tokio_tungstenite::WebSocketStream<S>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(
        handshake_timeout,
        accept_async_with_config(stream, Some(config)),
    )
    .await
    .context("websocket handshake timed out")?
    .context("websocket handshake failed")
}

async fn claim_authorized_room(
    registry: &GameRegistry,
    join: &share_type_public::WsJoinRequest,
    mut authorization: JoinAuthorization,
) -> (JoinAuthorization, Option<UserRoomClaimReservation>) {
    let Some(user_id) = authorization.user_id else {
        return (authorization, None);
    };
    let (Some(cache), Some(server_id)) = (
        registry.user_room_claim_cache.as_ref(),
        registry.user_room_server_id.as_ref(),
    ) else {
        return (authorization, None);
    };
    if !authorization.can_join_existing_room {
        return (authorization, None);
    }
    let claim = UserRoomClaim {
        user_id,
        game_id: join.game_id,
        room_key: join.password.clone(),
        server_id: server_id.clone(),
    };
    match cache.claim(claim.clone()).await {
        Ok(UserRoomClaimOutcome::Claimed) => (
            authorization,
            Some(UserRoomClaimReservation::new(
                Arc::clone(cache),
                claim,
                true,
            )),
        ),
        Ok(UserRoomClaimOutcome::AlreadyClaimed) => (
            authorization,
            Some(UserRoomClaimReservation::new(
                Arc::clone(cache),
                claim,
                false,
            )),
        ),
        Ok(UserRoomClaimOutcome::Conflict) => {
            authorization.can_create_room = false;
            authorization.can_join_existing_room = false;
            (authorization, None)
        }
        Err(error) => {
            warn!(%error, user_id, "official room claim check failed");
            authorization.can_create_room = false;
            authorization.can_join_existing_room = false;
            (authorization, None)
        }
    }
}

fn departure_claims_for_request(
    registry: &GameRegistry,
    room: &RoomService,
    session_id: SessionId,
    route: i32,
) -> Vec<UserRoomClaim> {
    if registry.user_room_claim_cache.is_none() {
        return Vec::new();
    }
    let is_quit = route == share_type_public::Routes::QUIT as i32;
    let is_disband = route == share_type_public::Routes::DISBAND as i32;
    if !is_quit && !is_disband {
        return Vec::new();
    }
    let Some(room_key) = room.room_key_of(session_id) else {
        return Vec::new();
    };
    let Some(game_id) = room.room_game_id(&room_key) else {
        return Vec::new();
    };
    let Some(server_id) = registry.user_room_server_id.as_ref() else {
        return Vec::new();
    };
    let user_ids = if is_disband || room.session_position(session_id) == Some(0) {
        room.room_official_user_ids_by_position(&room_key)
            .into_values()
            .collect::<Vec<_>>()
    } else {
        room.official_user_id_for_session(session_id)
            .into_iter()
            .collect()
    };
    user_ids
        .into_iter()
        .map(|user_id| UserRoomClaim {
            user_id,
            game_id,
            room_key: room_key.clone(),
            server_id: server_id.clone(),
        })
        .collect()
}

fn successful_response(dispatch: &Dispatch, session_id: SessionId, route: i32, code: i32) -> bool {
    dispatch.messages.iter().any(|delivery| {
        if delivery.recipient != session_id {
            return false;
        }
        match &delivery.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(response)) => {
                response.route == route && response.code as i32 == code
            }
            OutboundPayload::Response(RequestResponse::WithData(response)) => {
                response.route == route && response.code as i32 == code
            }
            OutboundPayload::Event(_) => false,
        }
    })
}

fn successful_common_response(dispatch: &Dispatch, session_id: SessionId, route: i32) -> bool {
    successful_response(
        dispatch,
        session_id,
        route,
        share_type_public::WsResponseCode::OK as i32,
    )
}

async fn release_user_room_claims(registry: &GameRegistry, claims: Vec<UserRoomClaim>) {
    let Some(cache) = registry.user_room_claim_cache.as_ref() else {
        return;
    };
    for claim in claims {
        if let Err(error) = cache.release(claim).await {
            warn!(%error, "failed to release official room claim after departure");
        }
    }
}

/// 将请求 payload 中的可选 request_id 回显到同一路由的私有响应，覆盖
/// common handler 和具体游戏 handler 的成功、失败分支。
pub(super) fn annotate_request_id(
    dispatch: &mut Dispatch,
    session_id: SessionId,
    route: i32,
    request_id: Option<&str>,
) {
    let Some(request_id) = request_id else {
        return;
    };
    for delivery in &mut dispatch.messages {
        if delivery.recipient != session_id {
            continue;
        }
        match &mut delivery.payload {
            OutboundPayload::Response(RequestResponse::WithoutData(response))
                if response.route == route =>
            {
                response.request_id = Some(request_id.to_owned());
            }
            OutboundPayload::Response(RequestResponse::WithData(response))
                if response.route == route =>
            {
                response.request_id = Some(request_id.to_owned());
            }
            _ => {}
        }
    }
}

pub(super) fn request_id_from_data(data: &serde_json::Value) -> Option<String> {
    data.get("request_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64 && value.is_ascii())
        .map(ToOwned::to_owned)
}
