pub(crate) mod files;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(crate) const MAX_FILE: usize = 16 * 1024 * 1024;
pub(crate) const MAX_FILENAME: usize = 240;
const ROOM_BUDGET: usize = 64 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub(crate) struct Attachment {
    pub size: usize,
    pub image: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
    #[serde(skip)]
    pub data: Bytes,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChatMessage<Text = String> {
    pub(crate) id: Text,
    pub(crate) author_id: Text,
    pub(crate) author_name: Text,
    pub(crate) text: Text,
    pub(crate) time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attachment: Option<Attachment>,
}

#[derive(Default)]
pub(crate) struct Chat {
    messages: VecDeque<ChatMessage>,
    pub(crate) expiry_version: u64,
}

pub(crate) const HISTORY_LIMIT: usize = 100;

impl Chat {
    pub fn send(&mut self, player: &str, name: &str, text: &str) -> Result<(), &'static str> {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > 1000 {
            return Err("消息须为 1–1000 个字符");
        }
        self.push(player, name, text, None);
        Ok(())
    }

    pub fn attach(
        &mut self,
        player: &str,
        name: &str,
        filename: &str,
        data: Bytes,
    ) -> Result<(), &'static str> {
        if !valid_filename(filename) || data.is_empty() || data.len() > MAX_FILE {
            return Err("文件名或文件大小无效");
        }
        let image = data.starts_with(b"\x89PNG\r\n\x1a\n")
            || data.starts_with(b"\xff\xd8\xff")
            || data.starts_with(b"GIF87a")
            || data.starts_with(b"GIF89a")
            || (data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP"));

        let mut remaining = ROOM_BUDGET - data.len();
        for file in self
            .messages
            .iter_mut()
            .rev()
            .filter_map(|m| m.attachment.as_mut())
        {
            if file.expired {
                break;
            }
            if file.data.len() > remaining {
                file.data = Bytes::new();
                file.expired = true;
                self.expiry_version += 1;
                remaining = 0;
            } else {
                remaining -= file.data.len();
            }
        }
        self.push(
            player,
            name,
            filename,
            Some(Attachment {
                size: data.len(),
                image,
                expired: false,
                data,
            }),
        );
        Ok(())
    }

    fn push(&mut self, player: &str, name: &str, text: &str, attachment: Option<Attachment>) {
        if self.messages.len() >= HISTORY_LIMIT {
            self.messages.pop_front();
        }
        self.messages.push_back(ChatMessage {
            id: Uuid::new_v4().to_string(),
            author_id: player.into(),
            author_name: name.into(),
            text: text.into(),
            attachment,
            time: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        });
    }

    pub fn history(&self) -> &VecDeque<ChatMessage> {
        &self.messages
    }
}

pub(crate) fn valid_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FILENAME
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_budget_expires_old_bytes_without_changing_chat_cursors() {
        let mut chat = Chat::default();
        let data = Bytes::from(vec![1; MAX_FILE]);
        chat.attach("a", "A", "1.bin", data.clone()).unwrap();
        let first = serde_json::to_value(&chat.history()[0]).unwrap();
        chat.send("a", "A", "hello").unwrap();
        for _ in 0..ROOM_BUDGET / MAX_FILE {
            chat.attach("a", "A", "2.bin", data.clone()).unwrap();
        }
        let mut expired = first;
        expired["attachment"]["expired"] = true.into();
        assert_eq!(serde_json::to_value(&chat.history()[0]).unwrap(), expired);
        assert_eq!(chat.expiry_version, 1);
        assert!(chat.history()[0]
            .attachment
            .as_ref()
            .unwrap()
            .data
            .is_empty());
        assert_eq!(chat.history()[1].text, "hello");
        assert_eq!(
            chat.history()[2].attachment.as_ref().unwrap().data.len(),
            MAX_FILE
        );
        assert!(chat
            .attach("a", "A", "too-big", Bytes::from(vec![0; MAX_FILE + 1]))
            .is_err());
    }
}
