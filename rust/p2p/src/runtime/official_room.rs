//! 官方 P2P 与牌桌共用账号占房。掉线保留原位置，明确离开立即释放。
#[path = "../../../common/src/runtime/claim_tasks.rs"]
mod claim_tasks;
use claim_tasks::ClaimTasks as ClaimReleaseTasks;

use super::*;
use crate::official::run;
use data::DataContext;
use data::service::game_room::{self, UserRoomClaimResult};
use share_type_public::{GameId, WsOccupiedRoom, r#const::ROOM_RECONNECT_GRACE};

#[derive(Default)]
pub(super) struct Claims {
    active: HashMap<SessionId, Arc<Reservation>>,
    away: HashMap<RoomKey, [Option<Away>; 2]>,
    release_tasks: Arc<ClaimReleaseTasks>,
}

struct Away {
    connection: SessionId,
    reservation: Arc<Reservation>,
    expiration_task: Option<tokio::task::AbortHandle>,
}

impl Drop for Away {
    fn drop(&mut self) {
        if let Some(task) = self.expiration_task.take() {
            task.abort();
        }
    }
}

pub(super) struct Reservation {
    context: DataContext,
    user: i32,
    owner: String,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    release_tasks: Arc<ClaimReleaseTasks>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else { return };
        let user = self.user;
        let owner = self.owner.clone();
        let context = self.context.clone();
        let tasks = self.release_tasks.clone();
        self.release_tasks.spawn(async move {
            release_owner(&tasks, &mut Some(slot), context, user, owner).await;
        });
    }
}

pub(super) async fn release(reservation: Arc<Reservation>) {
    // LEAVE 随连接取消，但已经受理的退房不能重新排队或重置超时。
    // 先在当前任务尝试释放；遇到等待才把同一笔工作移交停服时会排空的任务组。
    let tasks = Arc::clone(&reservation.release_tasks);
    let mut work = Box::pin(release_claim(reservation));
    if futures_util::poll!(&mut work).is_ready() {
        return;
    }
    let (finished, wait) = tokio::sync::oneshot::channel();
    tasks.spawn(async move {
        work.await;
        let _ = finished.send(());
    });
    if wait.await.is_err() {
        tasks.record_failure();
    }
}

async fn release_claim(reservation: Arc<Reservation>) {
    if let Ok(mut reservation) = Arc::try_unwrap(reservation) {
        release_owner(
            &reservation.release_tasks,
            &mut reservation.slot,
            reservation.context.clone(),
            reservation.user,
            reservation.owner.clone(),
        )
        .await;
    }
}

async fn release_owner(
    tasks: &Arc<ClaimReleaseTasks>,
    slot: &mut Option<tokio::sync::OwnedSemaphorePermit>,
    context: DataContext,
    user: i32,
    owner: String,
) {
    tasks
        .release_tracked(slot, move || {
            let context = context.clone();
            let owner = owner.clone();
            async move { run(&context, game_room::release_user_room(user, &owner)).await }
        })
        .await;
}

impl Claims {
    fn previous(&self, key: &RoomKey, user: i32) -> Option<Arc<Reservation>> {
        self.away
            .get(key)?
            .iter()
            .flatten()
            .find(|away| away.reservation.user == user)
            .map(|away| away.reservation.clone())
    }

    pub(super) fn position(
        &self,
        key: &RoomKey,
        room: &Room,
        reservation: &Arc<Reservation>,
    ) -> Option<usize> {
        if self
            .active
            .values()
            .any(|current| Arc::ptr_eq(current, reservation))
        {
            return None;
        }
        if let Some(seats) = self.away.get(key) {
            if let Some(position) = seats.iter().position(|seat| {
                seat.as_ref()
                    .is_some_and(|away| Arc::ptr_eq(&away.reservation, reservation))
            }) {
                return Some(position);
            }
            return (0..2).find(|&pos| seats[pos].is_none() && room.peers[pos].is_none());
        }
        room.peers.iter().position(Option::is_none)
    }

    fn remove_away(&mut self, key: &RoomKey, position: usize) -> Option<Arc<Reservation>> {
        let seats = self.away.get_mut(key)?;
        let removed = seats[position].take()?;
        if seats.iter().all(Option::is_none) {
            self.away.remove(key);
        }
        Some(Arc::clone(&removed.reservation))
    }

    fn expire_away(
        &mut self,
        key: &RoomKey,
        position: usize,
        connection: SessionId,
    ) -> Option<Arc<Reservation>> {
        let seats = self.away.get_mut(key)?;
        if seats[position].as_ref()?.connection != connection {
            return None;
        }
        let mut removed = seats[position].take()?;
        let empty = seats.iter().all(Option::is_none);
        if empty {
            self.away.remove(key);
        }
        removed.expiration_task.take();
        Some(Arc::clone(&removed.reservation))
    }

    pub(super) fn attach(
        &mut self,
        key: &RoomKey,
        position: usize,
        session: SessionId,
        reservation: Arc<Reservation>,
    ) {
        self.remove_away(key, position);
        self.active.insert(session, reservation);
    }

    pub(super) fn disconnect(
        &mut self,
        state: &Arc<Mutex<SignalingState>>,
        session: SessionId,
        membership: &Membership,
    ) {
        let Some(reservation) = self.active.remove(&session) else {
            return;
        };
        let Membership { key, position } = membership.clone();
        self.away.entry(key.clone()).or_default()[position] = Some(Away {
            connection: session,
            reservation,
            expiration_task: None,
        });
        let state = Arc::downgrade(state);
        let timer_key = key.clone();
        let deadline = tokio::time::Instant::now() + ROOM_RECONNECT_GRACE;
        let task = self.release_tasks.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let Some(state) = state.upgrade() else { return };
            let expired = {
                let mut state = state.lock().await;
                state.claims.expire_away(&timer_key, position, session)
            };
            if let Some(expired) = expired {
                release_claim(expired).await;
            }
        });
        if let Some(task) = task {
            if let Some(away) = self
                .away
                .get_mut(&key)
                .and_then(|seats| seats[position].as_mut())
                .filter(|away| away.connection == session)
            {
                away.expiration_task = Some(task);
            } else {
                task.abort();
            }
        }
    }

    pub(super) fn take(&mut self, session: SessionId) -> Option<Arc<Reservation>> {
        self.active.remove(&session)
    }

    pub(super) async fn shutdown(self) {
        let release_tasks = Arc::clone(&self.release_tasks);
        // 先丢弃所有 Away，取消重连定时器，再等待第一批缓存请求。
        let mut reservations: Vec<_> = self.active.into_values().collect();
        reservations.extend(
            self.away
                .into_values()
                .flatten()
                .flatten()
                .map(|away| Arc::clone(&away.reservation)),
        );
        release_tasks.begin_shutdown();
        futures_util::stream::iter(reservations)
            .for_each_concurrent(claim_tasks::MAX_RELEASES, release_claim)
            .await;
        release_tasks.drain().await;
    }
}

#[cfg(test)]
#[path = "official_room/tests.rs"]
mod tests;

pub(super) async fn authorize(
    context: &DataContext,
    state: &Arc<Mutex<SignalingState>>,
    slots: Arc<Semaphore>,
    key: &RoomKey,
    session: Option<&str>,
    sender: &Sender,
) -> Result<(bool, Arc<Reservation>), Delivery> {
    let route = P2pRoutes::JOIN as i32;
    let deny = || response_delivery(sender.clone(), route, WsResponseCode::NO_PERMISSION);
    let session = session.ok_or_else(deny)?;
    let game = match key.game.as_str() {
        "quoridor" => "quridor",
        "xiangqi" | "jieqi" | "paper_battleship" | "connect_four" => &key.game,
        _ => return Err(deny()),
    };
    let location = WsOccupiedRoom {
        game: game.to_owned(),
        room: key.room.clone(),
    };
    authorization::bounded(slots, async {
        let auth = run(context, game_room::authorize(session, GameId::P2P))
            .await
            .map_err(|_| deny())?;
        let user = auth.user_id;
        let (previous, release_tasks) = {
            let state = state.lock().await;
            (
                state.claims.previous(key, user),
                Arc::clone(&state.claims.release_tasks),
            )
        };
        let prior_owner = previous.as_ref().map(|held| held.owner.clone());
        let mut reservation = if let Some(previous) = previous {
            previous
        } else {
            Arc::new(Reservation {
                slot: Some(release_tasks.reserve().ok_or_else(deny)?),
                context: context.clone(),
                user,
                owner: format!("p2p-{:032x}", rand::random::<u128>()),
                release_tasks,
            })
        };
        let outcome = run(
            context,
            game_room::claim_user_room(
                user,
                session,
                &location,
                &reservation.owner,
                prior_owner.as_deref(),
            ),
        )
        .await;
        // 新申请明确被拒时没有需要释放的占房；重连借用旧席位或写入结果未知时仍需兜底。
        if prior_owner.is_none()
            && matches!(
                outcome,
                Ok(UserRoomClaimResult::Inactive | UserRoomClaimResult::Conflict(_))
            )
            && let Some(candidate) = Arc::get_mut(&mut reservation)
        {
            candidate.slot = None;
        }
        match outcome {
            Ok(UserRoomClaimResult::Claimed) => Ok((auth.has_active_membership, reservation)),
            Ok(UserRoomClaimResult::Conflict(data)) => Err(serialized_delivery(
                sender.clone(),
                &WsResponse {
                    route,
                    request_id: None,
                    code: WsResponseCode::ROOM_OCCUPIED,
                    data,
                },
            )),
            _ => Err(deny()),
        }
    })
    .await
    .unwrap_or_else(|| Err(deny()))
}

/// 签发或续期 TURN 前验证双方仍持有原占房，重新登录后旧连接失效。
pub(super) async fn current(
    context: &DataContext,
    state: &Arc<Mutex<SignalingState>>,
    session: SessionId,
) -> bool {
    let (slots, pairing, claims) = {
        let state = state.lock().await;
        let Some(member) = state.memberships.get(&session) else {
            return false;
        };
        let Some(room) = state.rooms.get(&member.key) else {
            return false;
        };
        let mut claims = Vec::with_capacity(2);
        for peer in room.peers.iter().flatten() {
            let Some(claim) = state.claims.active.get(&peer.session_id) else {
                return false;
            };
            claims.push((peer.session_id, claim.user, claim.owner.clone()));
        }
        (
            state.turn_permission_slots.clone(),
            room.pairing_id.clone(),
            claims,
        )
    };
    authorization::bounded(slots, async {
        for (_, user, owner) in &claims {
            if !run(context, game_room::owns_user_room(*user, owner))
                .await
                .unwrap_or(false)
            {
                return false;
            }
        }
        let state = state.lock().await;
        let Some(room) = state
            .memberships
            .get(&session)
            .and_then(|member| state.rooms.get(&member.key))
        else {
            return false;
        };
        // 排队或复核期间另一位玩家可能刚入房，不能把单人时的结果用于新配对。
        room.pairing_id == pairing
            && claims.iter().all(|(id, _, owner)| {
                state
                    .claims
                    .active
                    .get(id)
                    .is_some_and(|current| current.owner == *owner)
            })
    })
    .await
    .unwrap_or(false)
}
