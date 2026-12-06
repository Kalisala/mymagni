use anyhow::{Context, Result, bail};
use magni_fs::ntfs::{MftSnapshot, UsnDeltaBatch, UsnJournalInfo, UsnPathDeltaBatch};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_USN_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Strictly metadata-only IPC protocol between unprivileged `magnid` and elevated `magni-usn-svc`.
/// File contents are NEVER requested or transmitted over this channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UsnRequest {
    Ping,
    QueryJournal {
        drive: char,
    },
    EnumMft {
        drive: char,
        excluded_dir_names: Vec<String>,
    },
    ReadDeltas {
        drive: char,
        journal_id: u64,
        start_usn: i64,
    },
    ReadPathDeltas {
        drive: char,
        journal_id: u64,
        start_usn: i64,
        scope_root: PathBuf,
        excluded_dir_names: Vec<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UsnResponse {
    Pong { service_version: String },
    Journal(UsnJournalInfo),
    MftSnapshot(MftSnapshot),
    Deltas(UsnDeltaBatch),
    PathDeltas(UsnPathDeltaBatch),
    Ack { message: String },
    Error { message: String },
}

pub async fn write_bin_frame<W, T>(writer: &mut W, value: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = bincode::serialize(value)?;
    if payload.len() > MAX_USN_FRAME_BYTES {
        bail!("USN IPC frame too large: {} bytes", payload.len());
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_bin_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_USN_FRAME_BYTES {
        bail!("USN IPC frame exceeds max size: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let value = bincode::deserialize(&buf)?;
    Ok(value)
}

/// Send a binary-framed metadata request to `magni-usn-svc`.
pub async fn send_usn_request(pipe_name: &str, req: &UsnRequest) -> Result<UsnResponse> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut attempts = 0;
        let mut client = loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(231) && attempts < 20 => {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to connect to magni-usn-svc at {pipe_name}")
                    });
                }
            }
        };

        write_bin_frame(&mut client, req).await?;
        read_bin_frame(&mut client).await
    }

    #[cfg(not(windows))]
    {
        use tokio::net::UnixStream;
        let mut stream = UnixStream::connect(pipe_name)
            .await
            .with_context(|| format!("failed to connect to magni-usn-svc at {pipe_name}"))?;
        write_bin_frame(&mut stream, req).await?;
        read_bin_frame(&mut stream).await
    }
}
