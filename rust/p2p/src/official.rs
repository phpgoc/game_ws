use std::sync::Arc;

use share_type_public::GameId;

use crate::runtime::{P2pRuntimeOptions, P2pTurnPermissionChecker};

fn permission_lookup_failure(error: data::error::DataError) -> bool {
    let error_kind = match error {
        data::error::DataError::Db(_) => "database",
        data::error::DataError::Cache(_) => "cache",
        data::error::DataError::Json(_) => "data_format",
        data::error::DataError::SelfDefined(_) => "internal",
        data::error::DataError::Conflict(_) => "conflict",
        data::error::DataError::NotFound(_) => "not_found",
        data::error::DataError::NotInitialized => "not_initialized",
        data::error::DataError::InitializationTimeout => "initialization_timeout",
    };
    tracing::error!(error_kind, "P2P TURN permission lookup failed");
    false
}

/// Build the official runtime options backed by the private membership store.
///
/// This is public so the private workspace can exercise the real official
/// permission boundary without duplicating it in integration tests.
pub fn runtime_options() -> P2pRuntimeOptions {
    let checker: P2pTurnPermissionChecker = Arc::new(|session_id| {
        Box::pin(async move {
            let Some(session_id) = session_id.filter(|session_id| !session_id.is_empty()) else {
                return false;
            };
            match data::service::game_room::authorize(&session_id, GameId::P2P).await {
                Ok(authorization) => authorization.has_active_membership,
                Err(error) => permission_lookup_failure(error),
            }
        })
    });
    P2pRuntimeOptions {
        official_rooms: true,
        ..P2pRuntimeOptions::turn_permission_gated(checker)
    }
}

#[cfg(test)]
#[path = "official/tests.rs"]
mod tests;
