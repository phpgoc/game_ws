//! 单条连接的有界收发、请求分发与断连清理。

use super::request_deadline::RequestDeadline;
use super::transport::ConnectionTasks;
use super::*;
use anyhow::Context;
use serde::Deserialize;

impl RequestDeadline {
    /// 只包住提交前的等待。取到锁或鉴权结果时再复查，避免同一次轮询内刚好到期。
    async fn while_connected<T>(
        self,
        work: impl Future<Output = T>,
        stop: &mut StopSignal,
        disconnect: &mut watch::Receiver<bool>,
    ) -> Option<T> {
        let result = self
            .run(lifecycle::while_connected(work, stop, disconnect))
            .await??;
        (!self.expired()).then_some(result)
    }
}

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
    websocket_config.read_buffer_size = budgeted_io::READ_CHUNK_BYTES;
    let (stream, read_budget) =
        budgeted_io::BudgetedIo::new(stream, Arc::clone(&registry.inbound_transport));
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
                let frame = match read_budget
                    .read_with_timeout(idle_timeout, source.next())
                    .await
                {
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
                // 消息入队后由应用层预算继续计费。未完成的后续分片仍留在传输预算内。
                let _transport = read_budget.take();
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
            read_budget.clear();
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
            let registration = RequestDeadline::from_enqueue(tokio::time::Instant::now());
            let Some(mut room) = registration
                .while_connected(
                    slot.room_service.lock(),
                    &mut stop_signal,
                    &mut disconnect_rx,
                )
                .await
            else {
                return Ok(());
            };
            connected_slot = Some(Arc::clone(&slot));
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
                queued_at,
                _budget,
            } = frame;
            let deadline = RequestDeadline::from_enqueue(queued_at);
            if deadline.expired() {
                break;
            }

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
                let Some(room) = deadline
                    .while_connected(
                        connected_slot.room_service.lock(),
                        &mut stop_signal,
                        &mut disconnect_rx,
                    )
                    .await
                else {
                    break;
                };
                let identity = room.official_session_for_user(session_id);
                drop(room);
                if let Some((user_id, official_session)) = identity {
                    // 与 JOIN、START 共用名额；排队时不构造查询，断线或停服即取消复核。
                    let check = authorization::run(
                        &registry.authorization_slots,
                        authorization_timeout,
                        "SESSION",
                        async { cache.is_current_session(user_id, official_session).await },
                    );
                    let Some(current) = deadline
                        .while_connected(check, &mut stop_signal, &mut disconnect_rx)
                        .await
                    else {
                        break;
                    };
                    let current = current??;
                    if !current {
                        let Some(room) = deadline
                            .while_connected(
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
                let Some(room) = deadline
                    .while_connected(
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
                let Some(room) = deadline
                    .while_connected(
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
                let (join_authorization, join_claim_reservation, occupied) = if valid_join {
                    let join = parsed_join.as_ref().expect("membership join parsed");
                    let (authorization, reservation, occupied) = authorization::run(
                        &registry.authorization_slots,
                        authorization_timeout,
                        "JOIN",
                        async {
                            let authorization_future = {
                                let handler = slot.handler.lock().await;
                                handler.authorize_join(join)
                            };
                            let authorization =
                                registry.bind_authorization(authorization_future).await;
                            claim_authorized_room(
                                &registry,
                                &slot.room_service,
                                session_id,
                                join,
                                authorization,
                            )
                            .await
                        },
                    )
                    .await?;
                    (Some(authorization), reservation, occupied)
                } else {
                    (None, None, None)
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
                                registry.bind_authorization(authorization).await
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
                    occupied,
                    refresh_start_membership,
                ))
            };
            let Some(prepared) = deadline
                .while_connected(preparation, &mut stop_signal, &mut disconnect_rx)
                .await
            else {
                break;
            };
            let (
                join_authorization,
                mut join_claim_reservation,
                occupied,
                refresh_start_membership,
            ) = prepared?;

            let provisional_slot = if request.route == share_type_public::Routes::JOIN as i32
                && bound_slot.is_none()
            {
                let Some(mut room) = deadline
                    .while_connected(
                        slot.room_service.lock(),
                        &mut stop_signal,
                        &mut disconnect_rx,
                    )
                    .await
                else {
                    break;
                };
                // 尚未登记时取消，无需在清理出口再次等待这把锁。
                connected_slot = Some(Arc::clone(&slot));
                room.connect(session_id);
                drop(room);
                Some(Arc::clone(&slot))
            } else {
                None
            };

            // 房间状态与由它生成的消息按同一顺序提交。这里只写有界发送队列，
            // 不等待网络；后台游戏循环也须持有房间锁直到消息全部入队。
            let Some((mut room, mut handler)) = deadline
                .while_connected(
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
            let departure_claims = room.departure_claims(session_id, request_route);
            let dispatch = {
                let creates_room_on_join = parsed_join
                    .as_ref()
                    .is_some_and(|join| !room.room_exists(&join.password));
                let common_failure_token = room.game_request_failure_token(session_id);
                let common_dispatch = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if let Some(location) = occupied {
                        let mut dispatch = Dispatch::default();
                        room.push_response_with_data(
                            session_id,
                            request_route,
                            share_type_public::WsResponseCode::ROOM_OCCUPIED,
                            location,
                            &mut dispatch,
                        );
                        Some(dispatch)
                    } else if join_authorization.is_some_and(|authorization| {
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
                            room.refresh_session_membership(
                                session_id,
                                authorization.has_active_membership,
                                &mut dispatch,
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
            if accepted_join && let Some(reservation) = join_claim_reservation.take() {
                room.attach_claim(reservation);
            }
            if departure_claims.is_empty() && join_claim_reservation.is_none() {
                deliver(dispatch, &senders).await?;
                drop(room);
            } else {
                // 先按房间顺序提交成员通知，再在锁外释放占房，最后确认退房或拒绝入房。
                let (private, others) = dispatch
                    .messages
                    .into_iter()
                    .partition(|item| item.recipient == session_id);
                deliver(Dispatch { messages: others }, &senders).await?;
                drop(room);
                let mut release = Box::pin(super::user_room_claim::release_all(
                    departure_claims.into_iter().chain(join_claim_reservation),
                ));
                let finished = tokio::select! {
                    biased;
                    _ = stop_signal.stopped() => false,
                    _ = disconnect_rx.changed() => false,
                    _ = &mut release => true,
                };
                if !finished {
                    // 成员通知已提交。把原释放任务连同剩余期限移交通用清理队列，
                    // 不能取消后重发，也不能让已断开的连接等缓存返回。
                    registry.user_room_claim_tasks.spawn(release);
                    break;
                }
                deliver(Dispatch { messages: private }, &senders).await?;
            }

            if joined_room && bound_slot.is_none() {
                bound_slot = Some(Arc::clone(&slot));
                bound_game_id = parsed_join.as_ref().map(|join| join.game_id);
            } else if provisional_slot.is_some() && !joined_room {
                let provisional = provisional_slot.expect("checked above");
                // 仍未取到锁就超时，交给断线出口清理已登记的临时会话。
                let Some(mut room) = deadline
                    .while_connected(
                        provisional.room_service.lock(),
                        &mut stop_signal,
                        &mut disconnect_rx,
                    )
                    .await
                else {
                    break;
                };
                let (cleanup_dispatch, cleanup) = room.disconnect_with_cleanup_grace(session_id);
                drop(room);
                connected_slot = None;
                deliver(cleanup_dispatch, &senders).await?;
                if let Some(cleanup) = cleanup {
                    schedule_abandoned_room_cleanup(
                        Arc::clone(&provisional.room_service),
                        Arc::clone(&senders),
                        cleanup,
                        ROOM_RECONNECT_GRACE,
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
        let claim_reservation = room.session_claim_reservation(session_id);
        let deadline = tokio::time::Instant::now() + ROOM_RECONNECT_GRACE;
        let (disconnect_dispatch, cleanup) = room.disconnect_with_cleanup_grace(session_id);
        if let Some(claim_reservation) = claim_reservation {
            let claim = claim_reservation.claim.clone();
            let service = Arc::downgrade(&slot.room_service);
            let task = registry.user_room_claim_tasks.spawn(async move {
                tokio::time::sleep_until(deadline).await;
                let Some(service) = service.upgrade() else {
                    return;
                };
                let expired = service.lock().await.expire_claim(&claim, session_id);
                if let Some(reservation) = expired {
                    reservation.finish_expiration_task();
                    if let Ok(mut removed) = Arc::try_unwrap(reservation) {
                        removed.release().await;
                    }
                }
            });
            if let Some(task) = task {
                claim_reservation.replace_expiration_task(task);
            }
        }
        let result = deliver(disconnect_dispatch, &senders).await;
        drop(room);
        if let Some(cleanup) = cleanup {
            schedule_abandoned_room_cleanup(
                Arc::clone(&slot.room_service),
                Arc::clone(&senders),
                cleanup,
                ROOM_RECONNECT_GRACE,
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
    service: &Mutex<RoomService>,
    session_id: SessionId,
    join: &share_type_public::WsJoinRequest,
    mut authorization: JoinAuthorization,
) -> (
    JoinAuthorization,
    Option<Arc<UserRoomClaimReservation>>,
    Option<share_type_public::WsOccupiedRoom>,
) {
    let (Some(cache), Some(server_id)) = (
        registry.user_room_claim_cache.as_ref(),
        registry.user_room_server_id.as_ref(),
    ) else {
        return (authorization, None, None);
    };
    let Some(user_id) = authorization
        .user_id
        .filter(|_| authorization.can_join_existing_room)
    else {
        authorization.can_join_existing_room = false;
        return (authorization, None, None);
    };
    let previous = service
        .lock()
        .await
        .claim_for_rejoin(&join.password, user_id, session_id);
    let prior_owner = previous.as_ref().map(|r| r.claim.owner.clone());
    // 重连暂时借用原占房。只有房间和所有在途 JOIN 都放弃该对象才释放它。
    let fresh = previous.is_none();
    let mut reservation = if let Some(previous) = previous {
        previous
    } else {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let claim = UserRoomClaim {
            user_id,
            game_id: join.game_id,
            room_key: join.password.clone(),
            owner: format!("{server_id}-{session_id}-{seq}"),
        };
        let Some(reservation) = UserRoomClaimReservation::try_new(
            Arc::clone(cache),
            Arc::clone(&registry.user_room_claim_tasks),
            claim,
        ) else {
            authorization.can_create_room = false;
            authorization.can_join_existing_room = false;
            return (authorization, None, None);
        };
        Arc::new(reservation)
    };
    let outcome = cache
        .claim(
            reservation.claim.clone(),
            join.session_id.clone(),
            prior_owner,
        )
        .await;
    // 只有新申请且明确未写入时才免除清理。重连借用的旧席位可能在等待中刚被移除，
    // 即使此时只剩最后一个引用，也必须保留它原来的释放责任。
    if fresh
        && matches!(
            outcome,
            Ok(UserRoomClaimOutcome::Inactive | UserRoomClaimOutcome::Conflict(_))
        )
        && let Some(candidate) = Arc::get_mut(&mut reservation)
    {
        candidate.mark_unclaimed();
    }
    let occupied = match outcome {
        Ok(UserRoomClaimOutcome::Claimed) => return (authorization, Some(reservation), None),
        Ok(UserRoomClaimOutcome::Conflict(location)) => Some(location),
        Ok(UserRoomClaimOutcome::Inactive) => None,
        Err(error) => {
            warn!(%error, user_id, "official room claim check failed");
            None
        }
    };
    authorization.can_create_room = false;
    authorization.can_join_existing_room = false;
    (authorization, None, occupied)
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
