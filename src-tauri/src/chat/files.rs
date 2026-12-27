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
        let reply = self
            .client
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("x-filename", hex::encode(name))
            .body(data.to_vec())
            .send()
            .await
            .map_err(|_| "发送未确认，请先核对聊天记录")?;
        match reply.status() {
            StatusCode::OK => Ok(()),
            StatusCode::TOO_MANY_REQUESTS => Err("房间正在传输多个文件，请稍后重试".into()),
            _ => Err("发送失败，请检查房间连接和文件名".into()),
        }
    }

    // One room owns this cache. Saving a recently viewed image reuses its original bytes.
    pub(crate) async fn read(&self, id: &str, size: usize, preview: bool) -> Result<Bytes, String> {
        let key = Uuid::parse_str(id).map_err(|_| "附件编号无效")?;
        if !(1..=MAX_FILE).contains(&size) {
            return Err("附件大小无效".into());
        }
        let _permit = self.downloads.acquire().await.map_err(|_| "房间已关闭")?;

        if let Some((_, bytes)) = self
            .previews
            .lock()
            .unwrap()
            .iter()
            .find(|(k, data)| *k == key && data.len() == size)
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(self.download(key, size).await?);
        if preview && size <= PREVIEW_BUDGET {
            let mut cache = self.previews.lock().unwrap();
            let mut retained = bytes.len();
            cache.retain(|(k, data)| {
                if *k == key {
                    return false;
                }
                retained += data.len();
                retained <= PREVIEW_BUDGET
            });
            cache.truncate(super::HISTORY_LIMIT - 1);
            cache.push_front((key, bytes.clone()));
        }
        Ok(bytes)
    }

    async fn download(&self, id: Uuid, size: usize) -> Result<Vec<u8>, String> {
        let mut reply = self
            .client
            .get(format!("{}/{id}", self.url))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| "下载失败，请检查房间连接")?;
        if reply.status() == StatusCode::TOO_MANY_REQUESTS {
            return Err("房间下载繁忙，请稍后重试".into());
        }
        if reply.status() == StatusCode::NOT_FOUND {
            return Err("附件已过期".into());
        }
        if reply.status() != StatusCode::OK || reply.content_length() != Some(size as u64) {
            return Err("附件不可用".into());
        }
        let mut data = Vec::with_capacity(size);
        while let Some(chunk) = reply.chunk().await.map_err(|_| "下载中断")? {
            if data.len() + chunk.len() > size {
                return Err("附件大小异常".into());
            }
            data.extend_from_slice(&chunk);
        }
        if data.len() != size {
            return Err("下载不完整".into());
        }
        Ok(data)
    }
}
