/* =============================================================================
 * File          : offsite_export.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Settings API for the automatic off-machine export (FIAB-04): read the
 *   status, change the policy, or run one export now. Admin-only.
 *
 * Dependencies:
 *   - crate::offsite_export, crate::handlers::admin_guard
 *
 * Usage:
 *   Routes /api/settings/offsite-export in src/web/mod.rs.
 * =============================================================================
 */

use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::Json;

use crate::handlers::admin_guard::require_admin;
use crate::handlers::AppState;
use crate::offsite_export::{self, OffsiteExportSettings};
use crate::utils::ResponseHelper;

/// `GET /api/settings/offsite-export` — current policy and last run.
pub async fn handle_offsite_export_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }
    ResponseHelper::json_success(offsite_export::status(&state).await)
}

/// `PUT /api/settings/offsite-export` — validate and persist the policy.
pub async fn handle_offsite_export_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(settings): Json<OffsiteExportSettings>,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }
    match offsite_export::update_settings(&state, settings).await {
        Ok(status) => ResponseHelper::json_success(status),
        Err(error) => ResponseHelper::json_error(error),
    }
}

/// `POST /api/settings/offsite-export/run` — export now.
pub async fn handle_offsite_export_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let username = match require_admin(&state, &headers).await {
        Ok(username) => username,
        Err(resp) => return resp,
    };
    match offsite_export::export_now(&state).await {
        Ok(status) => {
            crate::events::log_event(format!(
                "Admin '{username}' ran an off-machine export to {}",
                status
                    .destination
                    .as_deref()
                    .unwrap_or("unknown destination")
            ));
            ResponseHelper::json_success(status)
        }
        Err(error) => ResponseHelper::json_error(error),
    }
}
