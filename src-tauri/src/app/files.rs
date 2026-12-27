use super::{Desktop, State};
use crate::{
    chat::{files::Transfers, valid_filename},
    client::ClientCommands,
};
use std::{path::Path, sync::Arc};
use tauri::{
    ipc::{InvokeBody, Request, Response},
    AppHandle, Manager,
};

async fn current(
    state: &Desktop,
    session_id: &str,
) -> Result<(Arc<Transfers>, ClientCommands), String> {
    let slot = state.rooms.current.read().await;
    let session = slot
        .as_ref()
        .filter(|s| s.id == session_id && s.client.is_connected())
        .ok_or("房间已断开或切换")?;
    let transfers = session
        .client
        .files
        .clone()
        .ok_or("请房主更新客户端后再发送附件")?;
    Ok((transfers, session.client.commands.clone()))
}

#[tauri::command]
pub(super) async fn send_attachment(
    state: State<'_, Desktop>,
    request: Request<'_>,
) -> Result<(), String> {
    let header = |key: &str| {
        request
            .headers()
            .get(key)
            .and_then(|h| h.to_str().ok())
            .ok_or("缺少附件信息")
    };
    let (files, commands) = current(&state, header("x-session")?).await?;
    let name = String::from_utf8(hex::decode(header("x-filename")?).map_err(|_| "文件名无效")?)
        .map_err(|_| "文件名无效")?;
    let InvokeBody::Raw(data) = request.body() else {
        return Err("文件读取失败".into());
    };
    tokio::select! {
        biased;
        _ = commands.closed() => Err("房间已断开，请先核对聊天记录".into()),
        result = files.upload(&name, data) => result,
    }
}

#[tauri::command]
pub(super) async fn read_attachment(
    app: AppHandle,
    state: State<'_, Desktop>,
    session_id: String,
    id: String,
    size: usize,
    save_as: Option<String>,
) -> Result<Response, String> {
    if save_as.as_deref().is_some_and(|name| !valid_filename(name)) {
        return Err("文件名无效".into());
    }
    let (files, commands) = current(&state, &session_id).await?;
    let data = tokio::select! {
        biased;
        _ = commands.closed() => return Err("房间已断开或切换".into()),
        result = files.read(&id, size, save_as.is_none()) => result?,
    };

    // Recheck after the body arrives, before any filesystem side effect.
    current(&state, &session_id).await?;
    let Some(name) = save_as else {
        return Ok(Response::new(Vec::from(data)));
    };
    let directory = app
        .path()
        .download_dir()
        .map_err(|_| "无法找到下载文件夹")?;
    let saved = tokio::task::spawn_blocking(move || save(&directory, &name, &data))
        .await
        .map_err(|_| "保存任务中断")??;
    Ok(Response::new(saved.into_bytes()))
}

fn save(directory: &Path, name: &str, data: &[u8]) -> Result<String, String> {
    use std::io::{ErrorKind, Write};
    if !valid_filename(name) {
        return Err("文件名无效".into());
    }
    // Only publish a complete file. persist_noclobber also protects concurrent saves.
    let mut staged =
        tempfile::NamedTempFile::new_in(directory).map_err(|e| format!("保存失败（{e}）"))?;
    staged
        .write_all(data)
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|e| format!("保存失败（{e}）"))?;
    let (stem, ext) = name
        .rsplit_once('.')
        .map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
    for n in 0..1000 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let filename = format!("友声-{stem}{suffix}{ext}");
        let path = directory.join(&filename);
        match staged.persist_noclobber(&path) {
            Ok(_) => return Ok(filename),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => staged = e.file,
            Err(e) => return Err(format!("保存失败（{}）", e.error)),
        }
    }
    Err("下载文件夹中同名文件过多".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_confined_and_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for name in [
            "../escape",
            r"C:\test.txt",
            "a.txt:stream",
            "..",
            "a\u{202e}txt.exe",
        ] {
            assert!(save(dir, name, b"x").is_err());
        }
        let first = save(dir, "地图.png", b"first").unwrap();
        let second = save(dir, "地图.png", b"second").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(dir.join(first)).unwrap(), b"first");
        assert_eq!(std::fs::read(dir.join(second)).unwrap(), b"second");
    }
}
