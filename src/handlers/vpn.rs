/* =============================================================================
 * File          : vpn.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 21/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   VPN endpoints for WireGuard and OpenVPN: server status and capability
 *   detection, WireGuard peer management (create with client config
 *   download, list, revoke), OpenVPN profile creation and start/stop, and
 *   connection listing. Every endpoint is admin-only; peer metadata is
 *   stored via VpnPeerRepository, tunnels driven by crate::vpn.
 *
 * Dependencies:
 *   - axum (>= 0.8)
 *   - serde (>= 1.0)
 *   - serde_json (>= 1.0)
 *   - uuid (>= 1.0)
 *
 * Usage:
 *   Routes /api/vpn in src/web/mod.rs.
 * =============================================================================
 */

//! VPN endpoints for WireGuard and OpenVPN (status, peers, profiles) —
//! all admin-only.

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::handlers::AppStateArc;
use crate::storage::vpn_peer_repo::{VpnPeerRepository, VpnWireGuardPeer};
use crate::utils::response::ResponseHelper;
use crate::vpn as vpn_mod;

// Re-export VPN types for convenience
pub use crate::vpn::{OpenVPNConfig, VpnCapabilities, VpnConnection, VpnStatus, VpnType};

// ---------------------------------------------------------------------------
// API Types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct VpnListResponse {
    pub connections: Vec<VpnConnection>,
}

#[derive(Debug, Serialize)]
pub struct VpnConnectionResponse {
    pub connection: VpnConnection,
}

#[derive(Debug, Serialize)]
pub struct VpnCapabilitiesResponse {
    pub capabilities: VpnCapabilities,
}

#[derive(Debug, Serialize)]
pub struct ApiSuccess {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct ApiError {
    pub success: bool,
    pub error: String,
}

#[derive(Debug, Deserialize)]
pub struct WireGuardPeerCreateRequest {
    /// The only thing the admin has to supply — everything else (keys,
    /// address, port, endpoint) is generated/detected automatically. See
    /// `src/vpn.rs`'s WireGuard section doc comment for the full design.
    pub name: String,
}

/// One peer as shown in the list view: DB-persisted identity/name joined
/// with its live connection status from the kernel.
#[derive(Debug, Serialize)]
pub struct WireGuardPeerView {
    pub id: String,
    pub name: String,
    pub peer_ip: String,
    pub created_at: String,
    pub connected: bool,
    /// Unix epoch seconds, `None` if this peer has never completed a
    /// handshake.
    pub latest_handshake: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct OpenVPNConfigRequest {
    pub name: String,
    pub config_content: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Import a provider configuration (`.conf`) as an outbound client tunnel.
#[derive(Debug, Deserialize)]
pub struct WireGuardClientImportRequest {
    pub name: String,
    pub config_content: String,
    #[serde(default)]
    pub kill_switch: bool,
    #[serde(default = "default_true")]
    pub autostart: bool,
}

#[derive(Debug, Deserialize)]
pub struct WireGuardClientAutostartRequest {
    pub autostart: bool,
}

fn default_true() -> bool {
    true
}

type HandlerResult = Result<Json<ApiSuccess>, (axum::http::StatusCode, Json<ApiError>)>;

// ---------------------------------------------------------------------------
// Auth & validation helpers
// ---------------------------------------------------------------------------

/// Requires a valid, authenticated **admin** session.
///
/// The decision — token present, token valid, account admin, and the status
/// each failure carries — belongs to `admin_guard` (ROADMAP X.7). The VPN
/// module answers `Json<ApiError>` instead of a `Response`, so the guard's
/// status is relayed and its message re-derived from that status.
async fn guard_admin(
    state: &AppStateArc,
    headers: &HeaderMap,
) -> Result<String, (axum::http::StatusCode, Json<ApiError>)> {
    match crate::handlers::admin_guard::check_admin(state, headers).await {
        Ok(username) => Ok(username),
        Err(reason) => {
            let status = reason.status();
            if status == axum::http::StatusCode::FORBIDDEN {
                tracing::warn!("Non-admin caller denied access to the VPN API");
            }
            Err((
                status,
                Json(ApiError {
                    success: false,
                    error: reason.message().to_string(),
                }),
            ))
        }
    }
}

/// Validate and normalize a VPN connection name. Rejects anything that could be
/// used for path traversal (`/`, `..`, spaces, etc.) since the name is later
/// interpolated into filesystem paths such as `/etc/wireguard/{name}.conf`.
fn sanitize_name(name: &str) -> Result<String, (axum::http::StatusCode, Json<ApiError>)> {
    if name.is_empty() || name.len() > 64 {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            Json(ApiError {
                success: false,
                error: "Invalid connection name (must be 1-64 characters)".to_string(),
            }),
        ));
    }

    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            Json(ApiError {
                success: false,
                error: "Connection name may only contain letters, numbers, '_' and '-'".to_string(),
            }),
        ));
    }

    Ok(name.to_string())
}

/// Validate a peer's display name. Unlike `sanitize_name` (still used for
/// OpenVPN, where the name becomes a filename), a peer name is only ever
/// stored in the database and shown in the UI — so ordinary display text
/// ("John's iPhone", "Salon TV") is fine, only empty/oversized/control-
/// character input is rejected.
fn sanitize_peer_name(name: &str) -> Result<String, (axum::http::StatusCode, Json<ApiError>)> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(err(
            axum::http::StatusCode::BAD_REQUEST,
            "Device name must be 1-64 characters".to_string(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(err(
            axum::http::StatusCode::BAD_REQUEST,
            "Device name contains invalid characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn ok(message: String) -> Json<ApiSuccess> {
    Json(ApiSuccess {
        success: true,
        message: Some(message),
        data: None,
    })
}

fn err(
    status: axum::http::StatusCode,
    message: String,
) -> (axum::http::StatusCode, Json<ApiError>) {
    (
        status,
        Json(ApiError {
            success: false,
            error: message,
        }),
    )
}

/// The new WireGuard-client endpoints answer `Response` (they need `503` and
/// `409`, which the legacy `(StatusCode, Json<ApiError>)` result cannot
/// express without changing every existing handler).
#[allow(clippy::result_large_err)]
async fn guard_admin_response(
    state: &AppStateArc,
    headers: &HeaderMap,
) -> Result<String, Response> {
    guard_admin(state, headers)
        .await
        .map_err(|(status, body)| ResponseHelper::json_error_with_status(status, body.0.error))
}

fn client_error_response(error: vpn_mod::WireGuardClientError) -> Response {
    use vpn_mod::WireGuardClientError as E;
    match error {
        E::Validation(message) => ResponseHelper::json_error(message),
        E::AlreadyExists(message) => {
            ResponseHelper::json_error_with_status(axum::http::StatusCode::CONFLICT, message)
        }
        E::NotFound => ResponseHelper::json_error_with_status(
            axum::http::StatusCode::NOT_FOUND,
            "WireGuard client not found".to_string(),
        ),
        E::Unavailable(message) => ResponseHelper::json_unavailable(message),
        E::Host(message) => ResponseHelper::json_internal_error(message),
    }
}

/// Client ids are uuids; validate the shape before the engine does any file or
/// host lookup (a path segment like `../../etc` is a 400, not a 404).
fn sanitize_client_id(id: &str) -> Result<String, (axum::http::StatusCode, Json<ApiError>)> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(err(
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid WireGuard client id".to_string(),
        ));
    }
    Ok(id.to_string())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET /api/vpn/capabilities - Get VPN capabilities
///
/// Returns the same `{success, data}` envelope every other handler in this
/// file (and the app's generic `api.ts` client) expects. This used to return
/// a bare `{"capabilities": ...}` struct with no `success` field, which the
/// frontend's `response.success && response.data` check always read as a
/// failure — the VPN page could never detect WireGuard/OpenVPN were
/// installed, regardless of the real host state.
pub async fn handle_vpn_capabilities(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;
    // Capability detection shells out (`wg --version`, `openvpn --version`)
    // — keep it off the async worker threads like every other engine call.
    let capabilities = tokio::task::spawn_blocking(vpn_mod::get_vpn_capabilities)
        .await
        .unwrap_or_default();
    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "capabilities": capabilities })),
    }))
}

/// GET /api/vpn/connections - List all VPN connections
/// See `handle_vpn_capabilities` for why this uses the `ApiSuccess` envelope.
pub async fn handle_vpn_list(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;
    let connections = tokio::task::spawn_blocking(vpn_mod::list_all_vpn_connections)
        .await
        .unwrap_or_default();
    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "connections": connections })),
    }))
}

/// GET /api/vpn/connections/:id - Get specific VPN connection
/// See `handle_vpn_capabilities` for why this uses the `ApiSuccess` envelope.
pub async fn handle_vpn_get(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;

    let id =
        sanitize_name(&id).map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e.1 .0.error))?;

    let id_for_lookup = id.clone();
    let lookup = tokio::task::spawn_blocking(move || vpn_mod::get_vpn_connection(&id_for_lookup))
        .await
        .unwrap_or(None);
    let connection = lookup.ok_or_else(|| {
        err(
            axum::http::StatusCode::NOT_FOUND,
            format!("VPN connection '{}' not found", id),
        )
    })?;

    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "connection": connection })),
    }))
}

/// GET /api/vpn/wireguard/server - WireGuard server status (public key,
/// port, detected public endpoint). Provisions the server on first call if
/// it doesn't exist yet, so the status card has something real to show
/// even before any peer has been created.
pub async fn handle_wg_server_status(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = guard_admin_response(&state, &headers).await {
        return resp;
    }

    let server = match vpn_mod::ensure_wireguard_server().await {
        Ok(server) => server,
        Err(e) => {
            // Provisioning writes `/etc/wireguard/wg0.conf`, runs `wg-quick`
            // and touches iptables through `sudo`. A service account with no
            // grant (a development instance, a broken sudoers rule) is a
            // **capability** failure, not an internal error: the same rule
            // groups, shares and the WiFi scanner already follow
            // (`is_privilege_failure` → `503`). It used to answer `500`, which
            // read as "the server is broken" and failed the VPN screen's own
            // "no 5xx on a normal load" gate.
            return if crate::utils::process::is_privilege_failure(&e) {
                ResponseHelper::json_unavailable(crate::utils::process::describe_failure(&e))
            } else {
                ResponseHelper::json_internal_error(e)
            };
        }
    };

    ResponseHelper::json_success(serde_json::json!({ "server": server }))
}

/// GET /api/vpn/wireguard/peers - List provisioned peers with live status.
/// `GET /api/vpn/wireguard/endpoint` — the public endpoint peer configs use.
///
/// Independent of the server key, so the card can show (and warn about) the
/// endpoint before the first peer creates the server.
pub async fn handle_wg_endpoint_get(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;
    let (endpoint_host, endpoint_source) = vpn_mod::resolve_endpoint().await;
    let endpoint_warning = vpn_mod::endpoint_warning(endpoint_host.as_deref());
    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "endpoint_host": endpoint_host,
            "endpoint_source": endpoint_source,
            "endpoint_warning": endpoint_warning,
        })),
    }))
}

/// Body for `PUT /api/vpn/wireguard/endpoint`.
#[derive(Debug, Deserialize)]
pub struct WgEndpointRequest {
    /// Empty clears the override and returns to automatic (DDNS, then the
    /// detected public IP).
    pub host: String,
}

/// `PUT /api/vpn/wireguard/endpoint` — set or clear the manual override.
pub async fn handle_wg_endpoint_update(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Json(request): Json<WgEndpointRequest>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let host = vpn_mod::validate_endpoint_host(&request.host)
        .map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e))?;
    vpn_mod::save_endpoint_config(&host)
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    crate::events::log_event(format!(
        "Admin '{}' set the WireGuard public endpoint to '{}'",
        username,
        if host.is_empty() { "automatic" } else { &host }
    ));

    let (endpoint_host, endpoint_source) = vpn_mod::resolve_endpoint().await;
    let endpoint_warning = vpn_mod::endpoint_warning(endpoint_host.as_deref());
    Ok(Json(ApiSuccess {
        success: true,
        message: Some(if host.is_empty() {
            "Public endpoint reset to automatic".to_string()
        } else {
            format!("Public endpoint set to {host}")
        }),
        data: Some(serde_json::json!({
            "endpoint_host": endpoint_host,
            "endpoint_source": endpoint_source,
            "endpoint_warning": endpoint_warning,
        })),
    }))
}

pub async fn handle_wg_peers_list(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;

    let repo = VpnPeerRepository::new(state.db.pool());
    let peers = repo
        .list()
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // `wg show wg0 dump` is a process spawn — keep it off the workers.
    let live = tokio::task::spawn_blocking(vpn_mod::list_wireguard_peer_live_status)
        .await
        .unwrap_or_default();
    let now = chrono::Utc::now().timestamp() as u64;

    let views: Vec<WireGuardPeerView> = peers
        .into_iter()
        .map(|p| {
            let status = live.iter().find(|l| l.public_key == p.public_key);
            let latest_handshake = status.map(|s| s.latest_handshake).filter(|&t| t > 0);
            // WireGuard peers re-handshake at least every 3 minutes while
            // active; anything more stale than that is no longer connected.
            let connected = latest_handshake.is_some_and(|t| now.saturating_sub(t) < 180);
            WireGuardPeerView {
                id: p.id,
                name: p.name,
                peer_ip: p.peer_ip,
                created_at: p.created_at,
                connected,
                latest_handshake,
            }
        })
        .collect();

    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({ "peers": views })),
    }))
}

/// POST /api/vpn/wireguard/peers - Provision a new peer. The only input is
/// a display name; everything else (keys, address) is generated. The keys
/// are also stored (migration 026) so GET /wireguard/peers/{id}/config can
/// regenerate the client config later — the peer-list endpoint never
/// returns them (see `sqlx/migrations/025_vpn_wireguard_peers.sql`).
pub async fn handle_wg_peer_create(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Json(request): Json<WireGuardPeerCreateRequest>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let name = sanitize_peer_name(&request.name)?;

    let repo = VpnPeerRepository::new(state.db.pool());
    let existing = repo
        .list()
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let used_ips: Vec<String> = existing.iter().map(|p| p.peer_ip.clone()).collect();
    let peer_ip = vpn_mod::next_available_peer_ip(&used_ips)
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let provisioned = vpn_mod::create_wireguard_peer(&peer_ip)
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let peer = VpnWireGuardPeer {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.clone(),
        public_key: provisioned.public_key.clone(),
        private_key: provisioned.private_key.clone(),
        preshared_key: provisioned.preshared_key.clone(),
        peer_ip: provisioned.peer_ip.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: username.clone(),
    };
    if let Err(e) = repo.insert(&peer).await {
        // The peer is already live on the interface at this point; roll
        // that back rather than leaving an unregistered, unrevokable peer
        // attached to the server.
        let _ = vpn_mod::revoke_wireguard_peer(&provisioned.public_key);
        return Err(err(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
        ));
    }

    crate::events::log_event(format!(
        "Admin '{}' added WireGuard device '{}' ({})",
        username, name, peer.peer_ip
    ));

    Ok(Json(ApiSuccess {
        success: true,
        message: Some(format!("Device '{}' added", name)),
        data: Some(serde_json::json!({
            "id": peer.id,
            "name": peer.name,
            "peer_ip": peer.peer_ip,
            "client_config": provisioned.client_config,
        })),
    }))
}

/// GET /api/vpn/wireguard/peers/{id}/config - Re-display a peer's client
/// config (QR code / download). The keys were stored at creation time so
/// the config can be shown again even after the initial setup modal closes.
pub async fn handle_wg_peer_config(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> HandlerResult {
    let _username = guard_admin(&state, &headers).await?;

    let repo = VpnPeerRepository::new(state.db.pool());
    let peer = repo
        .find_by_id(&id)
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| {
            err(
                axum::http::StatusCode::NOT_FOUND,
                "Device not found".to_string(),
            )
        })?;

    // Regenerate the full client config from stored keys + live server status.
    let client_config =
        vpn_mod::get_wireguard_peer_config(&peer.peer_ip, &peer.private_key, &peer.preshared_key)
            .await
            .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(ApiSuccess {
        success: true,
        message: None,
        data: Some(serde_json::json!({
            "id": peer.id,
            "name": peer.name,
            "peer_ip": peer.peer_ip,
            "client_config": client_config,
        })),
    }))
}

/// DELETE /api/vpn/wireguard/peers/:id - Revoke a peer's access immediately.
pub async fn handle_wg_peer_revoke(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;

    let repo = VpnPeerRepository::new(state.db.pool());
    let peer = repo
        .find_by_id(&id)
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| {
            err(
                axum::http::StatusCode::NOT_FOUND,
                "Device not found".to_string(),
            )
        })?;

    let public_key = peer.public_key.clone();
    tokio::task::spawn_blocking(move || vpn_mod::revoke_wireguard_peer(&public_key))
        .await
        .map_err(|e| {
            err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("Task join error: {}", e),
            )
        })?
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    repo.delete(&id)
        .await
        .map_err(|e| err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    crate::events::log_event_warn(format!(
        "Admin '{}' revoked WireGuard device '{}'",
        username, peer.name
    ));
    Ok(ok(format!("Device '{}' revoked", peer.name)))
}

// ---------------------------------------------------------------------------
// WireGuard client tunnels (outbound provider configurations)
// ---------------------------------------------------------------------------

/// GET /api/vpn/wireguard/clients — imported client tunnels + live state.
pub async fn handle_wg_clients_list(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
) -> Response {
    let _username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };

    match tokio::task::spawn_blocking(|| {
        (
            vpn_mod::wireguard_available(),
            vpn_mod::list_wireguard_clients(),
        )
    })
    .await
    {
        Ok((available, Ok(clients))) => ResponseHelper::json_success(serde_json::json!({
            "available": available,
            "clients": clients,
        })),
        Ok((_, Err(e))) => ResponseHelper::json_internal_error(e),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// POST /api/vpn/wireguard/clients — validate, persist, write the root-owned
/// config and bring the interface up (rollback on any failure).
pub async fn handle_wg_client_import(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Json(request): Json<WireGuardClientImportRequest>,
) -> Response {
    let username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let name = match sanitize_peer_name(&request.name) {
        Ok(name) => name,
        Err((status, body)) => return ResponseHelper::json_error_with_status(status, body.0.error),
    };

    let actor = username.clone();
    let result = tokio::task::spawn_blocking(move || {
        vpn_mod::import_wireguard_client(
            &name,
            &request.config_content,
            request.kill_switch,
            request.autostart,
            &actor,
        )
    })
    .await;

    match result {
        Ok(Ok(client)) => {
            crate::events::log_event(format!(
                "Admin '{}' imported WireGuard client '{}' ({})",
                username,
                client.name,
                client.endpoint.as_deref().unwrap_or("no endpoint")
            ));
            ResponseHelper::json_success(serde_json::json!({ "client": client }))
        }
        Ok(Err(error)) => client_error_response(error),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// POST /api/vpn/wireguard/clients/{id}/start — connect an imported client.
pub async fn handle_wg_client_start(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let id = match sanitize_client_id(&id) {
        Ok(id) => id,
        Err((status, body)) => return ResponseHelper::json_error_with_status(status, body.0.error),
    };

    match tokio::task::spawn_blocking(move || vpn_mod::start_wireguard_client(&id)).await {
        Ok(Ok(client)) => {
            crate::events::log_event(format!(
                "Admin '{}' connected WireGuard client '{}'",
                username, client.name
            ));
            ResponseHelper::json_success(serde_json::json!({ "client": client }))
        }
        Ok(Err(error)) => client_error_response(error),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// POST /api/vpn/wireguard/clients/{id}/stop — disconnect an imported client.
pub async fn handle_wg_client_stop(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let id = match sanitize_client_id(&id) {
        Ok(id) => id,
        Err((status, body)) => return ResponseHelper::json_error_with_status(status, body.0.error),
    };

    match tokio::task::spawn_blocking(move || vpn_mod::stop_wireguard_client(&id)).await {
        Ok(Ok(client)) => {
            crate::events::log_event(format!(
                "Admin '{}' disconnected WireGuard client '{}'",
                username, client.name
            ));
            ResponseHelper::json_success(serde_json::json!({ "client": client }))
        }
        Ok(Err(error)) => client_error_response(error),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// DELETE /api/vpn/wireguard/clients/{id} — disconnect, remove the config and
/// forget the record.
pub async fn handle_wg_client_delete(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let id = match sanitize_client_id(&id) {
        Ok(id) => id,
        Err((status, body)) => return ResponseHelper::json_error_with_status(status, body.0.error),
    };

    match tokio::task::spawn_blocking(move || vpn_mod::delete_wireguard_client(&id)).await {
        Ok(Ok(name)) => {
            crate::events::log_event_warn(format!(
                "Admin '{}' deleted WireGuard client '{}'",
                username, name
            ));
            ResponseHelper::json_success(serde_json::json!({ "success": true }))
        }
        Ok(Err(error)) => client_error_response(error),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// PUT /api/vpn/wireguard/clients/{id} — change the "start at boot" flag.
pub async fn handle_wg_client_update_autostart(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<WireGuardClientAutostartRequest>,
) -> Response {
    let username = match guard_admin_response(&state, &headers).await {
        Ok(username) => username,
        Err(response) => return response,
    };
    let id = match sanitize_client_id(&id) {
        Ok(id) => id,
        Err((status, body)) => return ResponseHelper::json_error_with_status(status, body.0.error),
    };

    match tokio::task::spawn_blocking(move || {
        vpn_mod::set_wireguard_client_autostart(&id, request.autostart)
    })
    .await
    {
        Ok(Ok(client)) => {
            crate::events::log_event(format!(
                "Admin '{}' set WireGuard client '{}' start-at-boot to {}",
                username, client.name, client.autostart
            ));
            ResponseHelper::json_success(serde_json::json!({ "client": client }))
        }
        Ok(Err(error)) => client_error_response(error),
        Err(e) => ResponseHelper::json_internal_error(format!("Task join error: {}", e)),
    }
}

/// POST /api/vpn/openvpn - Create OpenVPN connection
pub async fn handle_openvpn_create(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Json(request): Json<OpenVPNConfigRequest>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let name = sanitize_name(&request.name)
        .map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e.1 .0.error))?;

    // The daemon started from this file runs as root: a profile carrying
    // script/exec hooks is a privilege escalation and gets a 400 naming the
    // offending directive (the engine re-checks at save time).
    vpn_mod::validate_openvpn_config_content(&request.config_content)
        .map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e))?;

    // Refuse to overwrite a profile a daemon is currently running from:
    // replacing it under a live tunnel makes stop semantics ambiguous and
    // would swap credentials on the fly. Stop the connection first.
    let running_probe_path = format!("{}/{}.ovpn", vpn_mod::OPENVPN_CONFIG_DIR, name);
    let exists_and_running = tokio::task::spawn_blocking(move || {
        std::path::Path::new(&running_probe_path).exists()
            && vpn_mod::is_openvpn_running_for_config(&running_probe_path)
    })
    .await
    .unwrap_or(false);
    if exists_and_running {
        return Err(err(
            axum::http::StatusCode::CONFLICT,
            format!(
                "OpenVPN connection '{}' is currently running — stop it before replacing its configuration",
                name
            ),
        ));
    }

    let name_for_save = name.clone();
    let config_path = match tokio::task::spawn_blocking(move || {
        vpn_mod::save_openvpn_config(&name_for_save, &request.config_content)
    })
    .await
    {
        Ok(Ok(path)) => path,
        Ok(Err(e)) => {
            crate::events::log_event_warn(format!(
                "Admin '{}' failed to save OpenVPN connection '{}': {}",
                username, name, e
            ));
            return Err(err(
                axum::http::StatusCode::BAD_REQUEST,
                format!(
                    "The VPN configuration could not be written: {}",
                    crate::utils::process::describe_failure(&e)
                ),
            ));
        }
        Err(e) => {
            return Err(err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("Task join error: {}", e),
            ));
        }
    };

    crate::events::log_event(format!(
        "Admin '{}' created OpenVPN connection '{}'",
        username, name
    ));
    Ok(Json(ApiSuccess {
        success: true,
        message: Some(format!("OpenVPN connection '{}' created", name)),
        data: Some(serde_json::json!({
            "config_path": config_path,
        })),
    }))
}

/// POST /api/vpn/openvpn/:name/start - Start OpenVPN connection
pub async fn handle_openvpn_start(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let name =
        sanitize_name(&name).map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e.1 .0.error))?;

    let config_file = format!("{}/{}.ovpn", vpn_mod::OPENVPN_CONFIG_DIR, name);

    let auth_user_pass = if let (Some(user), Some(pass)) = (
        payload.get("username").and_then(|v| v.as_str()),
        payload.get("password").and_then(|v| v.as_str()),
    ) {
        Some((user.to_string(), pass.to_string()))
    } else {
        None
    };

    let config = vpn_mod::OpenVPNConfig {
        name: name.clone(),
        config_file,
        auth_user_pass,
    };

    // `start_openvpn_connection` verifies the tunnel and can block for the
    // full start grace — it must never run on the async worker threads.
    let started =
        tokio::task::spawn_blocking(move || vpn_mod::start_openvpn_connection(&config)).await;

    match started {
        Ok(Ok(())) => {
            crate::events::log_event(format!(
                "Admin '{}' started OpenVPN connection '{}'",
                username, name
            ));
            Ok(ok(format!("OpenVPN connection '{}' started", name)))
        }
        Ok(Err(e)) => {
            crate::events::log_event_warn(format!(
                "Admin '{}' failed to start OpenVPN connection '{}': {}",
                username, name, e
            ));
            Err(err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))
        }
        Err(e) => {
            crate::events::log_event_warn(format!(
                "Admin '{}' failed to start OpenVPN connection '{}': task join error {}",
                username, name, e
            ));
            Err(err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("Task join error: {}", e),
            ))
        }
    }
}

/// POST /api/vpn/openvpn/:name/stop - Stop OpenVPN connection
pub async fn handle_openvpn_stop(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let name =
        sanitize_name(&name).map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e.1 .0.error))?;

    let name_for_stop = name.clone();
    match tokio::task::spawn_blocking(move || vpn_mod::stop_openvpn_connection(&name_for_stop))
        .await
    {
        Ok(Ok(())) => {
            crate::events::log_event(format!(
                "Admin '{}' stopped OpenVPN connection '{}'",
                username, name
            ));
            Ok(ok(format!("OpenVPN connection '{}' stopped", name)))
        }
        Ok(Err(e)) => Err(err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e)),
        Err(e) => Err(err(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Task join error: {}", e),
        )),
    }
}

/// DELETE /api/vpn/openvpn/:name - Delete OpenVPN connection
pub async fn handle_openvpn_delete(
    State(state): State<AppStateArc>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> HandlerResult {
    let username = guard_admin(&state, &headers).await?;
    let name =
        sanitize_name(&name).map_err(|e| err(axum::http::StatusCode::BAD_REQUEST, e.1 .0.error))?;

    let name_for_delete = name.clone();
    match tokio::task::spawn_blocking(move || vpn_mod::delete_openvpn_connection(&name_for_delete))
        .await
    {
        Ok(Ok(())) => {
            crate::events::log_event_warn(format!(
                "Admin '{}' deleted OpenVPN connection '{}'",
                username, name
            ));
            Ok(ok(format!("OpenVPN connection '{}' deleted", name)))
        }
        Ok(Err(e)) => Err(err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e)),
        Err(e) => Err(err(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Task join error: {}", e),
        )),
    }
}

// ---------------------------------------------------------------------------
// Router helper
// ---------------------------------------------------------------------------

pub fn create_vpn_router(state: AppStateArc) -> Router {
    Router::new()
        // Capabilities
        .route("/capabilities", axum::routing::get(handle_vpn_capabilities))
        // List connections
        .route("/connections", axum::routing::get(handle_vpn_list))
        .route("/connections/{id}", axum::routing::get(handle_vpn_get))
        // WireGuard (server + provisioned peers)
        .route(
            "/wireguard/server",
            axum::routing::get(handle_wg_server_status),
        )
        // Public endpoint (DDNS / manual / detected), independent of the key.
        .route(
            "/wireguard/endpoint",
            axum::routing::get(handle_wg_endpoint_get).put(handle_wg_endpoint_update),
        )
        .route("/wireguard/peers", axum::routing::get(handle_wg_peers_list))
        .route(
            "/wireguard/peers",
            axum::routing::post(handle_wg_peer_create),
        )
        .route(
            "/wireguard/peers/{id}",
            axum::routing::get(handle_wg_peer_config),
        )
        .route(
            "/wireguard/peers/{id}",
            axum::routing::delete(handle_wg_peer_revoke),
        )
        // WireGuard client tunnels (imported provider configurations)
        .route(
            "/wireguard/clients",
            axum::routing::get(handle_wg_clients_list).post(handle_wg_client_import),
        )
        .route(
            "/wireguard/clients/{id}",
            axum::routing::delete(handle_wg_client_delete).put(handle_wg_client_update_autostart),
        )
        .route(
            "/wireguard/clients/{id}/start",
            axum::routing::post(handle_wg_client_start),
        )
        .route(
            "/wireguard/clients/{id}/stop",
            axum::routing::post(handle_wg_client_stop),
        )
        // OpenVPN
        .route("/openvpn", axum::routing::post(handle_openvpn_create))
        .route(
            "/openvpn/{name}/start",
            axum::routing::post(handle_openvpn_start),
        )
        .route(
            "/openvpn/{name}/stop",
            axum::routing::post(handle_openvpn_stop),
        )
        .route(
            "/openvpn/{name}",
            axum::routing::delete(handle_openvpn_delete),
        )
        .with_state(state)
}
