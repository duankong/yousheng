use super::{Core, Member, Shared};
use crate::chat::{files::PREVIEW_ID, valid_filename, MAX_FILE};
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

fn session(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn member(core: &Core, token: Uuid) -> Result<(&String, &Member), StatusCode> {
    core.members
        .iter()
        .find(|(_, m)| m.session == token)
        .ok_or(StatusCode::FORBIDDEN)
}

fn permit(slots: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, StatusCode> {
    slots
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)
}

pub(super) async fn upload(
    State(state): State<Shared>,
    axum::Extension(slots): axum::Extension<Arc<Semaphore>>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let token = session(&headers)?;
    if let Some(length) = headers.get("content-length") {
        let size = length
            .to_str()
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or(StatusCode::BAD_REQUEST)?;
        if !(1..=MAX_FILE).contains(&size) {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    let name = headers
        .get("x-filename")
        .filter(|raw| raw.len() <= 2 * crate::chat::MAX_FILENAME)
        .and_then(|raw| hex::decode(raw.as_bytes()).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|name| valid_filename(name))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let (id, _upload) = {
        let core = state.core.lock().await;
        let (id, member) = member(&core, token)?;
        (id.clone(), permit(member.upload.clone())?)
    };
    let _permit = permit(slots)?;
    let data = tokio::time::timeout(Duration::from_secs(120), to_bytes(body, MAX_FILE))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let mut core = state.core.lock().await;
    if *state.stop.borrow() || !core.active(&id, token) {
        return Err(StatusCode::FORBIDDEN);
    }
    let author = core.members[&id].name.clone();
    let preview_id = core
        .chat
        .attach(&id, &author, &name, data)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    core.notify();
    let headers = preview_id.map(|id| [(PREVIEW_ID, id.to_string())]);
    Ok((headers, StatusCode::OK))
}

// Axum returns before the transport drains the response. Keep both permits on the
// bytes themselves so a slow reader cannot pin unlimited evicted files.
struct Download {
    data: Bytes,
    _room: OwnedSemaphorePermit,
    _member: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Download {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

pub(super) async fn download(
    axum::Extension(slots): axum::Extension<Arc<Semaphore>>,
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Bytes, StatusCode> {
    let token = session(&headers)?;
    let core = state.core.lock().await;
    if *state.stop.borrow() {
        return Err(StatusCode::FORBIDDEN);
    }
    let (_, member) = member(&core, token)?;
    let data = core
        .chat
        .history()
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.attachment.as_ref())
        .filter(|file| !file.data.is_empty())
        .map(|file| file.data.clone())
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Bytes::from_owner(Download {
        data,
        _room: permit(slots)?,
        _member: permit(member.downloads.clone())?,
    }))
}
