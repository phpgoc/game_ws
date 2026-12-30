use data::{DataContext, error::DataResult};
use std::{future::Future, sync::Arc};

use share_type_public::GameId;

use crate::runtime::{P2pRuntimeOptions, P2pTurnPermissionChecker};

fn permission_lookup_failure(error: data::error::DataError) -> bool {
    let error_kind = match error {
        data::error::DataError::Db(_) => "database",
        data::error::DataError::Cache(_) => "cache",
        data::error::DataError::Json(_) => "data_format",
        data::error::DataError::SelfDefined(_) => "internal",
        data::error::DataError::InvalidInput(_) => "invalid_input",
        data::error::DataError::CommitUnconfirmed(_) => "commit_unconfirmed",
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
pub fn runtime_options(context: DataContext) -> P2pRuntimeOptions {
    let permissions = context.clone();
    let checker: P2pTurnPermissionChecker = Arc::new(move |session_id| {
        let context = permissions.clone();
        Box::pin(async move {
            let Some(session_id) = session_id.filter(|session_id| !session_id.is_empty()) else {
                return false;
            };
            match run(
                &context,
                data::service::game_room::authorize(&session_id, GameId::P2P),
            )
            .await
            {
                Ok(authorization) => authorization.has_active_membership,
                Err(error) => permission_lookup_failure(error),
            }
        })
    });
    P2pRuntimeOptions {
        official_data: Some(context),
        ..P2pRuntimeOptions::turn_permission_gated(checker)
    }
}

pub(crate) fn run<T>(
    context: &DataContext,
    work: impl Future<Output = DataResult<T>>,
) -> impl Future<Output = DataResult<T>> {
    // 先固定数据库 Future 的地址，避免每条连接的 select 和超时分支内联整条查询链。
    let work = Box::pin(work);
    async move { context.scope(work).await? }
}

#[cfg(test)]
#[path = "official/tests.rs"]
mod tests;
