/* =============================================================================
 * File          : diagnostics.rs
 * Author        : Nicolas Le Roux
 * Created       : 19/11/2026
 * Version       : 1.0.0
 *
 * Description:
 *   Admin download of the local diagnostic bundle (FIAB-21). The response is
 *   an attachment and never cached; nothing leaves the appliance unless the
 *   administrator saves the file.
 *
 * Dependencies:
 *   - crate::diagnostics, crate::handlers::admin_guard
 *
 * Usage:
 *   Route /api/settings/diagnostics in src/web/mod.rs.
 * =============================================================================
 */

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::handlers::admin_guard::require_admin;
use crate::handlers::AppState;

/// `GET /api/settings/diagnostics` — local, redacted JSON bundle.
pub async fn handle_diagnostics_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    let bundle = crate::diagnostics::build(&state).await;
    let bytes = match serde_json::to_vec_pretty(&bundle) {
        Ok(bytes) => bytes,
        Err(error) => {
            return crate::utils::ResponseHelper::json_internal_error(format!(
                "The diagnostic bundle could not be serialized: {error}"
            ))
        }
    };

    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut response = (StatusCode::OK, Body::from(bytes)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"homevault-diagnostics-{stamp}.json\""
        ))
        .unwrap_or(HeaderValue::from_static(
            "attachment; filename=\"homevault-diagnostics.json\"",
        )),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
