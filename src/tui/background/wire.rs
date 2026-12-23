use anyhow::{Result, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use super::LIMIT;
use crate::config::Config;

pub(super) const VERSION: u16 = 1;
pub(super) const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Open {
    pub version: u16,
    pub width: u16,
    pub height: u16,
    pub config: Config,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Reply {
    Ready(u16),
    Draw(String),
    Error(String),
    Detached,
    Stopped,
}

pub(super) async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    item: &impl Serialize,
) -> Result<()> {
    let bytes = serde_json::to_vec(item)?;
    ensure!(bytes.len() <= MAX_FRAME, "слишком большой кадр TUI");
    timeout(LIMIT, async {
        writer.write_u32(bytes.len() as u32).await?;
        writer.write_all(&bytes).await
    })
    .await??;
    Ok(())
}

// Keep the same read future across redraws: read_exact can consume half a frame.
pub(super) async fn receive<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T> {
    let len = reader.read_u32().await? as usize;
    ensure!(len <= limit, "слишком большое сообщение TUI");
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
