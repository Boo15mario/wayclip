//! Unix socket IPC server.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tracing::{debug, error, info};
use wayclip_common::{decode_request, encode_response, Request, Response};

/// Maximum size of a single request line (frame). Requests are small
/// JSON objects; history *responses* can be larger but are written by
/// us, not read. Anything longer is rejected and the connection is
/// closed, so an unterminated line cannot grow memory without bound.
pub const MAX_REQUEST_LINE_BYTES: usize = 64 * 1024;

/// Maximum number of simultaneously handled client connections.
pub const MAX_CONNECTIONS: usize = 32;

/// How long a connection may take to deliver one complete line.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Event from IPC client.
pub struct IpcEvent {
    pub request: Request,
    pub response_tx: oneshot::Sender<Response>,
}

/// Start the IPC server.
pub async fn serve(socket_path: PathBuf, event_tx: mpsc::Sender<IpcEvent>) -> Result<()> {
    // Remove existing socket if present
    if socket_path.exists() {
        std::fs::remove_file(&socket_path)?;
    }

    // Create parent directory if needed (private: it holds the socket)
    if let Some(parent) = socket_path.parent() {
        wayclip_common::ensure_private_dir(parent)?;
    }

    let listener = UnixListener::bind(&socket_path)?;
    // Defense in depth: only the owner can connect.
    wayclip_common::set_private_file_permissions(&socket_path)?;
    info!("IPC server listening on {:?}", socket_path);

    let connection_slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = connection_slots.clone().try_acquire_owned() else {
                    debug!("Rejecting IPC connection: too many concurrent connections");
                    drop(stream);
                    continue;
                };
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_client(stream, tx).await {
                        debug!("Client connection ended: {}", e);
                    }
                });
            }
            Err(e) => {
                error!("Failed to accept connection: {}", e);
            }
        }
    }
}

async fn handle_client(stream: UnixStream, event_tx: mpsc::Sender<IpcEvent>) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    loop {
        // Bounded frame read: at most MAX_REQUEST_LINE_BYTES + 1 bytes
        // are ever buffered for one line.
        let mut limited = (&mut reader).take((MAX_REQUEST_LINE_BYTES + 1) as u64);
        let mut line = Vec::new();
        let read_result = tokio::time::timeout(READ_TIMEOUT, limited.read_until(b'\n', &mut line)).await;

        let bytes_read = match read_result {
            Ok(result) => result?,
            Err(_) => {
                debug!("Closing IPC connection: read timed out");
                break;
            }
        };

        if bytes_read == 0 {
            // Client disconnected
            break;
        }

        if line.len() > MAX_REQUEST_LINE_BYTES {
            let response = Response::error(
                wayclip_common::ErrorCode::InvalidRequest,
                "Request exceeds maximum frame size",
            );
            let encoded = encode_response(&response)?;
            writer.write_all(&encoded).await?;
            writer.flush().await?;
            break;
        }

        let line = String::from_utf8_lossy(&line);

        let request = match decode_request(line.trim().as_bytes()) {
            Ok(req) => req,
            Err(e) => {
                let response = Response::error(
                    wayclip_common::ErrorCode::InvalidRequest,
                    format!("Invalid request: {}", e),
                );
                let encoded = encode_response(&response)?;
                writer.write_all(&encoded).await?;
                continue;
            }
        };

        // Log the request kind only — never request payloads.
        debug!("Received request: {}", request_kind(&request));

        // Send request to main loop and wait for response
        let (response_tx, response_rx) = oneshot::channel();
        let event = IpcEvent {
            request,
            response_tx,
        };

        if event_tx.send(event).await.is_err() {
            // Main loop shut down
            break;
        }

        let response = match response_rx.await {
            Ok(resp) => resp,
            Err(_) => Response::error(
                wayclip_common::ErrorCode::InternalError,
                "Internal error: response channel closed",
            ),
        };

        let encoded = encode_response(&response)?;
        writer.write_all(&encoded).await?;
        writer.flush().await?;
    }

    Ok(())
}

fn request_kind(request: &Request) -> &'static str {
    match request {
        Request::GetHistory { .. } => "get_history",
        Request::GetContent { .. } => "get_content",
        Request::SetClipboard { .. } => "set_clipboard",
        Request::DeleteEntry { .. } => "delete_entry",
        Request::ClearHistory => "clear_history",
        Request::SetPinned { .. } => "set_pinned",
        Request::GetStatus => "get_status",
        Request::Ping => "ping",
    }
}
