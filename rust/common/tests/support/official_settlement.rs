//! 供各官方游戏的结算适配层回归复用；使用真实内存库和正常停服入口。
use share_type_public::{GameId, Routes};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, oneshot};
use ws_common::{
    ClientRequest, Dispatch, GameHandler, GameSettings, RoomService, SessionId, SessionSenders,
    SettingsBuilderResult,
};

struct Handler {
    game: GameId,
    context: Option<oneshot::Sender<Arc<Mutex<RoomService>>>>,
}

impl GameHandler for Handler {
    fn game_id(&self) -> GameId {
        self.game
    }
    fn build_game_state(&self) -> Box<dyn ws_common::GameState> {
        Box::new(ws_common::SharedGameState::new())
    }
    fn build_room_settings(&self) -> SettingsBuilderResult {
        (GameSettings::new(1, 6), HashMap::new())
    }
    fn handle_game_request(
        &mut self,
        _: &mut RoomService,
        _: SessionId,
        _: ClientRequest,
    ) -> Dispatch {
        Dispatch::default()
    }
    fn set_context(&mut self, _: SessionSenders, room: Arc<Mutex<RoomService>>) {
        self.context.take().unwrap().send(room).ok().unwrap();
    }
}

/// 健康对照必须实际写入一轮；同样的快照指向不存在的对局时，错误必须到达停服方。
pub async fn assert_adapter(game: GameId, count: usize, settle: impl Fn(&RoomService, &str)) {
    data::init_with_config(data::config::DataConfig {
        database_url: "sqlite::memory:".into(),
        max_connections: 1,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut users = Vec::new();
    for position in 0..count {
        users.push(
            data::service::user::create(data::input::UserCreateInput {
                name: format!("player-{position}"),
                account: format!("player-{position}"),
                email: None,
                third_platform: 2,
                avatar_url: String::new(),
                share_id: 0,
            })
            .await
            .unwrap()
            .id,
        );
    }
    let created = data::service::game_match::create(data::input::GameMatchCreateInput {
        own_user_id: users[0],
        game_id: game,
        password: "adapter".into(),
        user_ids: users.clone(),
    })
    .await
    .unwrap();
    for missing_match in [false, true] {
        let (context, room) = oneshot::channel();
        let (ready, listening) = std::sync::mpsc::sync_channel(1);
        let (stop, signal) = ws_common::runtime_stop_channel();
        let runtime = tokio::spawn(ws_common::run_room_runtime_until_stopped_with_ready(
            ws_common::RuntimeConfig {
                service_name: "settlement-adapter-test",
                listen_addr: "127.0.0.1:0".into(),
                idle_timeout: Duration::from_secs(30),
                heartbeat_interval: Duration::from_secs(30),
            },
            Handler {
                game,
                context: Some(context),
            },
            signal,
            ready,
        ));
        let room = room.await.unwrap();
        let stats = listening.try_recv().expect("runtime ready");
        {
            let mut room = room.lock().await;
            for position in 0..count {
                let joined = room.handle_common_request(
                    position as u64 + 1,
                    &ClientRequest {
                        route: Routes::JOIN as i32,
                        data: serde_json::json!({
                            "name": format!("player-{position}"), "password": "adapter",
                            "game_id": game as i32, "session_id": format!("fixture-{position}"),
                        }),
                    },
                    game,
                    || (GameSettings::new(1, 6), HashMap::new()),
                );
                assert!(joined.is_some());
            }
            room.set_room_official_match(
                "adapter",
                created.game_match.id + i32::from(missing_match),
                users.iter().copied().enumerate().collect(),
            );
            settle(&room, "adapter");
        }
        stop.stop();
        let result = tokio::time::timeout(Duration::from_secs(5), runtime)
            .await
            .unwrap()
            .unwrap();
        if missing_match {
            let error = result
                .err()
                .expect("persistence failure must reach shutdown");
            assert!(
                error
                    .to_string()
                    .contains("1 official background task(s) failed"),
                "{error:#}"
            );
        } else {
            result.unwrap();
        }
        assert!(
            tokio::net::TcpStream::connect(stats.listen_addr())
                .await
                .is_err()
        );
        for user in &users {
            assert_eq!(
                data::repository::game_user_stats::get_by_user_game(*user, game)
                    .await
                    .unwrap()
                    .round_count,
                1,
                "{game:?} user {user}"
            );
        }
    }
    data::shutdown().await;
}
