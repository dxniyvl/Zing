use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// WebExtension Native Messaging specification imposes a strict 1 MiB limit on messages sent
/// FROM the native host TO the browser (`stdout`).
pub const MAX_OUTBOUND_BROWSER_BYTES: usize = 1024 * 1024;

/// Maximum inbound message size accepted from the browser (`stdin`) — matches Named Pipe cap.
pub const MAX_INBOUND_BROWSER_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum NativeFramingError {
    #[error("native message exceeds limit ({len} > {limit} bytes)")]
    MessageTooLarge { len: usize, limit: usize },

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Reads one WebExtension Native Messaging length-prefixed (`u32` little-endian) UTF-8 JSON
/// message from `reader`. Returns `Ok(None)` on clean EOF before the 4-byte header.
pub async fn read_native_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, NativeFramingError> {
    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let n = reader.read(&mut len_buf[read_so_far..]).await?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            return Err(NativeFramingError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated native messaging length header",
            )));
        }
        read_so_far += n;
    }

    let frame_len = u32::from_le_bytes(len_buf) as usize;
    if frame_len > MAX_INBOUND_BROWSER_BYTES {
        return Err(NativeFramingError::MessageTooLarge {
            len: frame_len,
            limit: MAX_INBOUND_BROWSER_BYTES,
        });
    }

    let mut body = vec![0u8; frame_len];
    if let Err(e) = reader.read_exact(&mut body).await {
        zeroize::Zeroize::zeroize(&mut body);
        return Err(NativeFramingError::Io(e));
    }
    let val = serde_json::from_slice::<Value>(&body);
    zeroize::Zeroize::zeroize(&mut body);
    Ok(Some(val?))
}

/// Writes one WebExtension Native Messaging length-prefixed (`u32` little-endian) UTF-8 JSON
/// message to `writer` in a single syscall, enforcing the strict 1 MiB browser outbound frame limit
/// and zeroizing the transient buffer before drop.
pub async fn write_native_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> Result<(), NativeFramingError> {
    use zeroize::Zeroize;

    let mut frame = Vec::with_capacity(256);
    frame.extend_from_slice(&[0u8; 4]);
    if let Err(e) = serde_json::to_writer(&mut frame, msg) {
        frame.zeroize();
        return Err(NativeFramingError::Json(e));
    }
    let payload_len = frame.len() - 4;
    if payload_len > MAX_OUTBOUND_BROWSER_BYTES {
        frame.zeroize();
        return Err(NativeFramingError::MessageTooLarge {
            len: payload_len,
            limit: MAX_OUTBOUND_BROWSER_BYTES,
        });
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let io_res = writer.write_all(&frame).await;
    frame.zeroize();
    io_res?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn roundtrips_u32_le_native_messages_and_handles_clean_eof() {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let msg = json!({
            "v": 1,
            "kind": "req",
            "id": "ext-1",
            "client": "nmh_chrome",
            "method": "system.ping",
            "params": {}
        });
        write_native_message(&mut tx, &msg).await.expect("write");
        let got = read_native_message(&mut rx)
            .await
            .expect("read")
            .expect("some");
        assert_eq!(got, msg);

        drop(tx);
        assert!(read_native_message(&mut rx).await.expect("eof").is_none());
    }

    #[tokio::test]
    async fn enforces_1mib_outbound_limit_and_rejects_truncated_frames() {
        let (mut tx, _rx) = tokio::io::duplex(64);
        let oversized = json!({ "blob": "a".repeat(MAX_OUTBOUND_BROWSER_BYTES + 128) });
        let err = write_native_message(&mut tx, &oversized)
            .await
            .expect_err("must reject > 1 MiB outbound");
        assert!(matches!(
            err,
            NativeFramingError::MessageTooLarge { limit, .. } if limit == MAX_OUTBOUND_BROWSER_BYTES
        ));

        // Truncated 2-byte header
        let (mut w1, mut r1) = tokio::io::duplex(64);
        w1.write_all(&[0x05, 0x00]).await.expect("write");
        drop(w1);
        assert!(matches!(
            read_native_message(&mut r1).await,
            Err(NativeFramingError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));

        // Truncated body
        let (mut w2, mut r2) = tokio::io::duplex(128);
        w2.write_all(&64u32.to_le_bytes()).await.expect("write len");
        w2.write_all(b"{\"partial\":").await.expect("write body");
        drop(w2);
        assert!(matches!(
            read_native_message(&mut r2).await,
            Err(NativeFramingError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }
}
