/* =============================================================================
 * File          : guided_redundancy.rs
 * Author        : Nicolas Le Roux
 * Created       : 02/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Guided redundancy endpoints: recommend a RAID layout for the disks the
 *   host actually has, and report what applying a recommendation would do.
 *
 *   Reads need a session; the apply path is admin-only and destructive — it
 *   creates the array through the shared RAID creation path, so it must stay
 *   behind the admin boundary.
 *
 * Dependencies:
 *   - axum (>= 0.8), crate::guided_redundancy
 *
 * Usage:
 *   Routes under /api/storage/guided-redundancy in src/web/mod.rs; see
 *   docs/guides/guided-redundancy.md.
 * =============================================================================
 */

//! Guided redundancy endpoints, see docs/guides/guided-redundancy.md.
//!
//! * `GET  /api/storage/guided-redundancy`            — recommendations
//! * `POST /api/storage/guided-redundancy/apply/{id}` — create the selected layout

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::Response,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::AppState;
use crate::disk::DiskService;
use crate::guided_redundancy::{
    DiskInfo, GuidedRedundancyService, LayoutRecommendation, RedundancyLevel,
};
use crate::handlers::admin_guard::{require_admin, require_auth};
use crate::utils::ResponseHelper;

/// GET /api/storage/guided-redundancy — one recommendation per viable layout.
///
/// The inventory is read live from `DiskService::get_available_devices()` and
/// in-use disks are filtered out by the engine, so a suggestion can never
/// include a disk that already belongs to an array.
pub async fn handle_recommend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<RecommendParams>,
) -> Response {
    if let Err(resp) = require_auth(&state, &headers).await {
        return resp;
    }

    let disk_infos: Vec<DiskInfo> = match DiskService::get_available_devices().await {
        Ok(devices) => devices
            .into_iter()
            .map(|device| DiskInfo {
                device: device.name,
                size_bytes: device.size,
                model: Some(device.model),
                in_use: device.in_use,
            })
            .collect(),
        Err(error) => {
            return ResponseHelper::json_error(format!(
                "The disk inventory could not be read: {error}"
            ))
        }
    };

    let min_redundancy = params
        .min_redundancy
        .and_then(|s| match s.as_str() {
            "none" => Some(RedundancyLevel::None),
            "single" => Some(RedundancyLevel::Single),
            "double" => Some(RedundancyLevel::Double),
            _ => None,
        })
        .unwrap_or(RedundancyLevel::Single);

    let recommendations = GuidedRedundancyService::recommend_layouts(&disk_infos, min_redundancy);

    ResponseHelper::json_success(RecommendationsResponse {
        recommendations,
        total_disks: disk_infos.len(),
        available_disks: disk_infos.iter().filter(|d| !d.in_use).count(),
    })
}

/// POST /api/storage/guided-redundancy/apply/{id} — create the selected layout.
///
/// The recommendation is regenerated from the current inventory (never trusted
/// from the client), mapped to the same `CreateRaidRequest` the Storage wizard
/// uses, and handed to `handle_raid_create` so every validation, device gate
/// and progress job is shared. Destructive: requires `confirmed: true`.
pub async fn handle_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(_id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_admin(&state, &headers).await {
        return resp;
    }

    // The body is parsed only after the guard, so an unauthenticated caller
    // learns nothing about the payload shape and is answered `401`.
    let request: ApplyRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return ResponseHelper::json_error(format!("Malformed request body: {error}"))
        }
    };
    if !request.confirmed {
        return ResponseHelper::json_error(
            "Creating a virtual disk is destructive: confirm the layout first".to_string(),
        );
    }

    if _id == "single" {
        return ResponseHelper::json_error(
            "A single-disk layout is not a redundant array; create it from Storage → Create"
                .to_string(),
        );
    }

    let disk_infos = match DiskService::get_available_devices().await {
        Ok(devices) => devices
            .into_iter()
            .map(|device| DiskInfo {
                device: device.name,
                size_bytes: device.size,
                model: Some(device.model),
                in_use: device.in_use,
            })
            .collect::<Vec<_>>(),
        Err(error) => {
            return ResponseHelper::json_error(format!(
                "The disk inventory could not be read: {error}"
            ))
        }
    };
    let recommendations =
        GuidedRedundancyService::recommend_layouts(&disk_infos, RedundancyLevel::None);
    let Some(recommendation) = recommendations.iter().find(|rec| rec.id == _id) else {
        return ResponseHelper::json_error(format!(
            "Unknown or no-longer-applicable layout: {_id}. Refresh the recommendations."
        ));
    };

    let mut members = Vec::new();
    let mut spares = Vec::new();
    for group in &recommendation.layout.groups {
        let target = if group.role == "spare" {
            &mut spares
        } else {
            &mut members
        };
        target.extend(group.disks.iter().cloned());
    }
    members.sort();
    members.dedup();
    spares.sort();
    spares.dedup();

    let level = format!("raid{}", recommendation.level);
    let filesystem = match recommendation.technology {
        crate::guided_redundancy::StorageTech::Mdadm => "ext4",
        crate::guided_redundancy::StorageTech::Zfs => "zfs",
        crate::guided_redundancy::StorageTech::Btrfs => "btrfs",
    };

    let request = crate::handlers::storage::CreateRaidRequest {
        name: format!("pool-{}", recommendation.id),
        level,
        devices: members,
        filesystem: filesystem.to_string(),
        spares: (!spares.is_empty()).then_some(spares),
        allow_missing: false,
    };

    crate::handlers::storage::handle_raid_create(State(state), headers, axum::Json(request)).await
}

// Request/Response types

#[derive(Debug, Deserialize)]
pub struct RecommendParams {
    pub min_redundancy: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RecommendationsResponse {
    pub recommendations: Vec<LayoutRecommendation>,
    pub total_disks: usize,
    pub available_disks: usize,
}

#[derive(Debug, Deserialize)]
pub struct ApplyRequest {
    pub confirmed: bool,
}

#[derive(Debug, Serialize)]
pub struct ApplyResponse {
    pub pool_id: String,
    pub status: String,
}
