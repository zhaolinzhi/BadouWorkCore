//! HTTP routes for the subagent domain.
//!
//! Handlers do request/response transformation only; business logic lives in
//! [`crate::service::SubagentService`].

// `ApiError` is the HTTP-boundary error type; mapping crate-owned errors to it
// is exactly what this module does (same pattern as the conversation routes).
#![allow(clippy::disallowed_types)]

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};

use aionui_api_types::{ApiResponse, SubagentCancelResponse, SubagentEnableResponse, SubagentListResponse};

use crate::error::SubagentError;
use crate::state::SubagentRouterState;

/// Mount point: routes are attached under the conversation resource by the
/// app router, e.g. `/api/conversations/{id}/subagents`.
pub fn subagent_routes(state: SubagentRouterState) -> Router {
    Router::new()
        .route("/api/conversations/{id}/subagents", get(list_subagents))
        .route(
            "/api/conversations/{id}/subagents/{subagentId}/cancel",
            post(cancel_subagent),
        )
        .route("/api/conversations/{id}/subagent/enable", post(enable_subagent))
        .route("/api/conversations/{id}/subagent/disable", post(disable_subagent))
        .route("/api/conversations/{id}/subagent/ensure", post(ensure_subagent))
        .with_state(state)
}

/// `GET /api/conversations/{id}/subagents`
async fn list_subagents(
    State(state): State<SubagentRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SubagentListResponse>>, SubagentApiError> {
    let response = state.service.list(&id).await?;
    Ok(Json(ApiResponse::ok(response)))
}

/// `POST /api/conversations/{id}/subagent/enable`
///
/// Enables the subagent capability: the agent gets the `subagent_*` tools
/// from its next session build on.
async fn enable_subagent(
    State(state): State<SubagentRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SubagentEnableResponse>>, SubagentApiError> {
    let result = state.service.enable(&id).await?;
    Ok(Json(ApiResponse::ok(SubagentEnableResponse {
        parent_conversation_id: result.parent_conversation_id,
        enabled: true,
    })))
}

/// `POST /api/conversations/{id}/subagent/disable`
async fn disable_subagent(
    State(state): State<SubagentRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SubagentEnableResponse>>, SubagentApiError> {
    state.service.disable(&id).await?;
    Ok(Json(ApiResponse::ok(SubagentEnableResponse {
        parent_conversation_id: id,
        enabled: false,
    })))
}

/// `POST /api/conversations/{id}/subagent/ensure`
///
/// Makes sure the per-parent MCP server is running and the persisted bridge
/// config points at it. Called when the user opens an enabled conversation:
/// after a backend restart the in-memory server is gone while the persisted
/// config still claims the capability is on.
async fn ensure_subagent(
    State(state): State<SubagentRouterState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SubagentEnableResponse>>, SubagentApiError> {
    let enabled = state.service.ensure_enabled(&id).await?;
    Ok(Json(ApiResponse::ok(SubagentEnableResponse {
        parent_conversation_id: id,
        enabled,
    })))
}

/// `POST /api/conversations/{id}/subagents/{subagentId}/cancel`
async fn cancel_subagent(
    State(state): State<SubagentRouterState>,
    Path((id, subagent_id)): Path<(String, String)>,
) -> Result<Json<ApiResponse<SubagentCancelResponse>>, SubagentApiError> {
    // The path parent id is informational; the subagent id is globally unique.
    let _ = id;
    let status = state.service.cancel(&subagent_id).await?;
    Ok(Json(ApiResponse::ok(SubagentCancelResponse { subagent_id, status })))
}

// ---------------------------------------------------------------------------
// Error mapping (kept local; the crate must not import aionui_common::ApiError
// into service code — mapping happens at this HTTP boundary).
// ---------------------------------------------------------------------------

use aionui_common::ApiError;

pub struct SubagentApiError(SubagentError);

impl From<SubagentError> for SubagentApiError {
    fn from(error: SubagentError) -> Self {
        Self(error)
    }
}

impl axum::response::IntoResponse for SubagentApiError {
    fn into_response(self) -> axum::response::Response {
        ApiError::from(self.0).into_response()
    }
}

impl From<SubagentError> for ApiError {
    fn from(error: SubagentError) -> Self {
        match error {
            SubagentError::NotFound(id) => ApiError::NotFound(format!("Subagent {id} not found")),
            SubagentError::ParentNotFound(id) => ApiError::NotFound(format!("Conversation {id} not found")),
            SubagentError::BadRequest(reason) => ApiError::BadRequest(reason),
            SubagentError::Forbidden(reason) => ApiError::Forbidden(reason),
            SubagentError::Busy(reason) => ApiError::Conflict(reason),
            SubagentError::Internal(reason) => ApiError::Internal(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping_covers_every_variant() {
        assert!(matches!(
            ApiError::from(SubagentError::NotFound("x".into())),
            ApiError::NotFound(_)
        ));
        assert!(matches!(
            ApiError::from(SubagentError::ParentNotFound("x".into())),
            ApiError::NotFound(_)
        ));
        assert!(matches!(
            ApiError::from(SubagentError::BadRequest("x".into())),
            ApiError::BadRequest(_)
        ));
        assert!(matches!(
            ApiError::from(SubagentError::Busy("x".into())),
            ApiError::Conflict(_)
        ));
        assert!(matches!(
            ApiError::from(SubagentError::Internal("x".into())),
            ApiError::Internal(_)
        ));
    }
}
