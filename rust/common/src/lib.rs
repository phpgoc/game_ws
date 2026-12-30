#[macro_export]
macro_rules! dlog {
    ($level:path, $($arg:tt)+) => {{
        $crate::tracing::event!(
            target: module_path!(),
            $level,
            source_file = file!(),
            source_line = line!(),
            message = %format_args!($($arg)+),
        );
    }};
    ($message:expr, $level:expr $(,)?) => {{
        $crate::tracing::event!(
            target: module_path!(),
            $level,
            source_file = file!(),
            source_line = line!(),
            message = %$message,
        );
    }};
}

mod android;
mod automatic;
mod callback;
mod cli;
mod client;
mod game_setting;
mod game_state;
mod logging;
mod net;
mod official;
mod room;
mod runtime;
mod transport;
mod turn_clock;

pub use turn_clock::HumanTurnClock;

pub use automatic::{AutomaticCalculation, calculate_automatic_action};
pub use client::{WsClientEvent, WsClientHandle, WsClientSendError, connect_ws_client};
pub use game_setting::GameSettings;
pub use game_state::{CommonGameState, GameState, SharedGameState};
pub use logging::init_server_logging;
pub use official::{
    OfficialCreationOutput, OfficialFinalizerOutput, OfficialMatchHandle, OfficialMatchInfo,
    OfficialPlayerSession, OfficialTaskFuture, OfficialTaskScope,
};
pub use room::{
    ClientRequest, Delivery, Dispatch, GameLoopGuard, GameLoopRegistration, OfficialStartIdentity,
    OutboundPayload, RequestResponse, RoomIdentity, RoomService, SessionId, SettingsBuilderResult,
};
pub use runtime::{
    GameHandler, GameRegistry, GameRegistryListener, JoinAuthorization, JoinAuthorizationFuture,
    RuntimeConfig, RuntimeShutdownSignal, RuntimeStats, RuntimeStopHandle, SessionSender,
    SessionSenders, StartAuthorizationFuture, StopSignal, UserRoomClaim, UserRoomClaimCache,
    UserRoomClaimFuture, UserRoomClaimOutcome, deliver_dispatch, run_game_registry_server_with_cli,
    run_game_registry_server_with_cli_until_stopped, run_multi_game_runtime,
    run_multi_game_runtime_until_stopped, run_multi_game_runtime_until_stopped_with_ready,
    run_room_runtime, run_room_runtime_until_stopped, run_room_runtime_until_stopped_with_ready,
    runtime_stop_channel, session_sender_channel,
};
pub use share_type_public::WsOccupiedRoom;
pub use tracing;

pub use transport::{TransportError, from_message, to_text_message};

#[cfg(test)]
mod tests;
