use super::Shared;
use crate::chat::{valid_filename, MAX_FILE};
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

pub(super) async fn upload(
    State(state): State<Shared>,
    axum::Extension(slots): axum::Extension<Arc<Semaphore>>,
    headers: HeaderMap,
    body: Body,
) -> Result<(), StatusCode> {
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
    let raw = headers.get("x-filename").ok_or(StatusCode::BAD_REQUEST)?;
    if raw.as_bytes().len() > 2 * crate::chat::MAX_FILENAME {
        return Err(StatusCode::BAD_REQUEST);
    }
    let name = String::from_utf8(hex::decode(raw.as_bytes()).map_err(|_| StatusCode::BAD_REQUEST)?)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if !valid_filename(&name) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (id, _upload) = {
        let core = state.core.lock().await;
        let (id, member) = core
            .members
            .iter()
            .find(|(_, m)| m.session == token)
            .ok_or(StatusCode::FORBIDDEN)?;
        let permit = member
            .upload
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        (id.clone(), permit)
    };
    let _permit = slots
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let data = tokio::time::timeout(Duration::from_secs(120), to_bytes(body, MAX_FILE))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let mut core = state.core.lock().await;
    if *state.stop.borrow() || !core.active(&id, token) {
        return Err(StatusCode::FORBIDDEN);
    }
    let author = core.members[&id].name.clone();
    core.chat
        .attach(&id, &author, &name, data)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    core.notify();
    Ok(())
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
    let member = core
        .members
        .values()
        .find(|m| m.session == token)
        .ok_or(StatusCode::FORBIDDEN)?;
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
        _room: slots
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?,
        _member: member
            .downloads
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?,
    }))
}
