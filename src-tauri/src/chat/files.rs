use super::{valid_filename, MAX_FILE};
use bytes::Bytes;
use reqwest::{Client, StatusCode};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

const PREVIEW_BUDGET: usize = 8 * 1024 * 1024;
pub(crate) const PREVIEW_ID: &str = "x-preview-id";

pub(crate) struct Transfers {
    url: String,
    token: String,
    client: Client,
    downloads: Semaphore,
    previews: Mutex<VecDeque<(Uuid, Bytes)>>,
}

impl Transfers {
    pub(crate) fn new(base: &str, token: &str) -> Result<Arc<Self>, String> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(2)
            .timeout(Duration::from_secs(125))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            url: format!("{}/files", base.replacen("ws://", "http://", 1)),
            token: token.into(),
            client,
            downloads: Semaphore::new(2),
            previews: Mutex::default(),
        }))
    }

    pub(crate) async fn upload(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if !valid_filename(name) {
            return Err("请缩短文件名或移除特殊字符".into());
        }
        if !(1..=MAX_FILE).contains(&data.len()) {
            return Err("文件须为 1 字节至 16 MiB".into());
        }
        let data = Bytes::copy_from_slice(data);
        let reply = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("x-filename", hex::encode(name))
            .body(data.clone())
            .send()
            .await
            .map_err(|_| "发送未确认，请先核对聊天记录")?;
        match reply.status() {
            StatusCode::OK => {
                if let Some(id) = reply
                    .headers()
                    .get(PREVIEW_ID)
                    .and_then(|h| Uuid::try_parse_ascii(h.as_bytes()).ok())
                {
                    self.remember(id, data);
                }
                Ok(())
            }
            StatusCode::TOO_MANY_REQUESTS => Err("房间正在传输多个文件，请稍后重试".into()),
            _ => Err("发送失败，请检查房间连接和文件名".into()),
        }
    }

    // One room owns this cache. Only the host assigns message IDs.
    fn remember(&self, id: Uuid, bytes: Bytes) {
        if bytes.len() > PREVIEW_BUDGET {
            return;
        }
        let mut cache = self.previews.lock().unwrap();
        cache.retain(|(key, _)| *key != id);
        cache.push_front((id, bytes));
        cache.truncate(super::HISTORY_LIMIT);
        let mut used = 0;
        cache.retain(|(_, data)| {
            used += data.len();
            used <= PREVIEW_BUDGET
        });
    }

    pub(crate) async fn read(&self, id: &str, size: usize, preview: bool) -> Result<Bytes, String> {
        let id = Uuid::parse_str(id).map_err(|_| "附件编号无效")?;
        if !(1..=MAX_FILE).contains(&size) {
            return Err("附件大小无效".into());
        }
        let cached = || {
            self.previews
                .lock()
                .unwrap()
                .iter()
                .find_map(|(key, data)| (*key == id && data.len() == size).then(|| data.clone()))
        };
        if let Some(bytes) = cached() {
            return Ok(bytes);
        }
        let _permit = self.downloads.acquire().await.map_err(|_| "房间已关闭")?;
        // A preview may have finished while this request was queued.
        if let Some(bytes) = cached() {
            return Ok(bytes);
        }
        let reply = self
            .client
            .get(format!("{}/{id}", self.url))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "下载失败，请检查房间连接")?;
        match reply.status() {
            StatusCode::OK if reply.content_length() == Some(size as u64) => (),
            StatusCode::TOO_MANY_REQUESTS => return Err("房间下载繁忙，请稍后重试".into()),
            StatusCode::NOT_FOUND => return Err("附件已过期".into()),
            _ => return Err("附件不可用".into()),
        }
        let data = reply.bytes().await.map_err(|_| "下载中断")?;
        if data.len() != size {
            return Err("下载不完整".into());
        }
        if preview {
            self.remember(id, data.clone());
        }
        Ok(data)
    }
}

#[cfg(test)]
#[tokio::test]
async fn cached_save_bypasses_both_busy_download_slots() {
    use futures_util::FutureExt;
    let files = Transfers::new("ws://localhost", "test").unwrap();
    let _busy = files.downloads.try_acquire_many(2).unwrap();
    let id = Uuid::new_v4();
    let image = Bytes::from_static(b"image");
    files.remember(id, image.clone());
    let key = id.to_string();
    let saved = files.read(&key, image.len(), false);
    assert_eq!(saved.now_or_never(), Some(Ok(image)));
}
