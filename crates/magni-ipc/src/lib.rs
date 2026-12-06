pub mod usn;

use anyhow::{Context, Result, bail};
use magni_core::{Query, SearchResponse, VolumeId, VolumeInfo};
use magni_index::{ContentBatchStats, IndexStatus};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    Status,
    ListVolumes,
    Search(Query),
    IndexPath {
        path: PathBuf,
        watch: bool,
        index_content: bool,
    },
    Compact,
    /// Stop watching and completely remove an indexed folder/volume and its persisted data.
    RemoveVolume { volume_id: VolumeId },
    /// Release watcher handles and mark volume offline while retaining its searchable index.
    PrepareEject { volume_id: VolumeId },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSummary {
    pub volume: VolumeInfo,
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub unchanged: u64,
    pub scan_elapsed_ms: u64,
    pub scan_backend: String,
    pub content: Option<ContentBatchStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcResponse {
    Pong,
    Status {
        index: IndexStatus,
        active_watchers: usize,
    },
    Volumes(Vec<VolumeInfo>),
    Search(SearchResponse),
    Indexed(IndexSummary),
    Ack { message: String },
    Error { message: String },
}

pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!("IPC frame too large: {} bytes", payload.len());
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("IPC frame exceeds max size: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let value = serde_json::from_slice(&buf)?;
    Ok(value)
}

/// Send a single request to the running `magnid` daemon and return its response.
pub async fn send_request(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut attempts = 0;
        let mut client = loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(231) && attempts < 20 => {
                    // ERROR_PIPE_BUSY: wait briefly and retry.
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to connect to magnid daemon at {pipe_name}")
                    });
                }
            }
        };

        write_frame(&mut client, req).await?;
        read_frame(&mut client).await
    }

    #[cfg(not(windows))]
    {
        use tokio::net::UnixStream;
        let mut stream = UnixStream::connect(pipe_name)
            .await
            .with_context(|| format!("failed to connect to magnid daemon at {pipe_name}"))?;
        write_frame(&mut stream, req).await?;
        read_frame(&mut stream).await
    }
}
