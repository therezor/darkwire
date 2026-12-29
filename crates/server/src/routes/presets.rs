//! What installing a preset would write.
//!
//! Read-only: it parses the file, or fetches it, and answers with the agents
//! ready to save. Saving is `PATCH /api/settings` like any other agent edit,
//! after `PUT /api/environments/:name` when the preset brings a container. So
//! there is no second way to write either, and what the operator reviewed is
//! what is stored.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use darkwire_protocol::preset::{PresetPreviewRequest, PresetPreviewResponse};
use darkwire_security::{HickoryResolver, PresetFetch, fetch_preset, parse_preset, plan_preset};
use tokio_util::sync::CancellationToken;

use crate::errors::HttpError;
use crate::routes::AppState;
use crate::schema::parse_body;

/// Reads a preset and answers with the agents it would add.
pub async fn preview(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<PresetPreviewResponse>, HttpError> {
    let raw = serde_json::from_slice(&body)
        .map_err(|error| HttpError::bad_request(format!("Invalid JSON body: {error}")))?;
    let text = match parse_body("body", raw)? {
        PresetPreviewRequest::Text { text } => text,
        PresetPreviewRequest::Url { url } => {
            let resolver = HickoryResolver::new()?;
            fetch_preset(&url, PresetFetch::new(&resolver, CancellationToken::new())).await?
        }
    };
    let preset = parse_preset(&text)?;
    Ok(Json(plan_preset(
        preset,
        &state.runtime.config(),
        &state.runtime.environments(),
    )))
}
