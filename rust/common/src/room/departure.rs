use super::{
    CommonEvent, Delivery, Dispatch, OutboundPayload, RoomService, SessionId, SessionState, Value,
    WsCode, WsNameEvent, callback::catch_callback,
};

impl RoomService {
    pub(super) fn disband_room(&mut self, session_id: SessionId, dispatch: &mut Dispatch) {
        let Some(room_key) = self.room_key_of(session_id) else {
            return;
        };
        let actor = self.session_name(session_id);
        if let Some(retired) = self.retire_room(&room_key, true, Some((session_id, actor))) {
            dispatch.messages.extend(retired.messages);
        }
    }

    pub(super) fn quit_room(&mut self, session_id: SessionId, dispatch: &mut Dispatch) {
        let Some(mut session) = self.sessions.remove(&session_id) else {
            return;
        };
        self.remove_from_current_room(session_id, &mut session, dispatch);
        self.sessions.insert(session_id, session);
    }

    pub(super) fn remove_from_current_room(
        &mut self,
        session_id: SessionId,
        session: &mut SessionState,
        dispatch: &mut Dispatch,
    ) {
        let Some(room_key) = session.room_key.take() else {
            return;
        };
        session.official_session_id = None;
        session.official_user_id = None;
        let mut position = session.position.take();
        let mut leave_name = session.name.clone().unwrap_or_default();
        let has_other_connected_human = !self.connected_session_ids(&room_key).is_empty();
        // 不在回调完成前发送部分退房事件；损坏状态必须整房终止，不能继续重连。
        let departure = catch_callback(|| {
            let mut recipients = Vec::new();
            if let Some(entry) = self.rooms.get_mut(&room_key) {
                let players = entry.state.players();
                if position.is_none()
                    && let Some((pos, (_, name))) =
                        players.iter().find(|(_, (sid, _))| *sid == session_id)
                {
                    position = Some(*pos);
                    if leave_name.is_empty() {
                        leave_name = name.clone();
                    }
                }
                if let Some(pos) = position {
                    entry.state.remove_player(pos);
                    if let Some(user) = entry.official_user_ids_by_position.remove(&pos) {
                        entry.claims.remove(&user);
                    }
                    entry.rejoin_tokens_by_position.remove(&pos);
                }
                recipients.extend(entry.state.players().values().map(|(sid, _)| *sid));
                // 主动退出终止当前游戏；普通断线仍走独立的 away/reconnect 流程。
                entry.state.set_turn_countdown(0);
                entry.state.request_stop();
                if let Some(official_match) = &entry.official_match {
                    official_match.finish();
                }
                if !has_other_connected_human {
                    self.rooms.remove(&room_key);
                }
            }
            recipients
        });
        let recipients = match departure {
            Some(recipients) => recipients,
            None => {
                tracing::error!(
                    session_id,
                    "game callback panicked during departure; retiring room"
                );
                if let Some(retired) = self.retire_room(&room_key, true, None) {
                    dispatch.messages.extend(retired.messages);
                }
                return;
            }
        };
        let event = CommonEvent {
            code: WsCode::QUIT as i32,
            data: serde_json::to_value(WsNameEvent { name: leave_name }).unwrap_or(Value::Null),
        };
        for recipient in recipients {
            dispatch.messages.push(Delivery {
                recipient,
                payload: OutboundPayload::Event(event.clone()),
            });
        }
    }
}
