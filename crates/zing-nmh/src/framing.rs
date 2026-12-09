use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// WebExtension Native Messaging specification imposes a strict 1 MiB limit on messages sent
/// FROM the native host TO the browser (`stdout`).
pub const MAX_OUTBOUND_BROWSER_BYTES: usize = 1024 * 1024;

/// Maximum inbound message size accepted from the browser (`stdin`) — matches Named Pipe cap.
pub const MAX_INBOUND_BROWSER_BYTES: usize = 16 * 1024 * 1024;

const NATIVE_READ_CHUNK_CAP: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum NativeFramingError {
    #[error("native message exceeds limit ({len} > {limit} bytes)")]
    MessageTooLarge { len: usize, limit: usize },

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Cancel-safe stateful reader for WebExtension Native Messaging (`u32` LE length-prefixed JSON)
/// frames.
///
/// Unlike [`read_native_message`], partial header/body progress is stored on `self` rather than in
/// the future's stack frame, so dropping an in-flight [`NativeFrameReader::read_next`] future inside
/// `tokio::select!` never loses bytes or desynchronizes framing.
pub struct NativeFrameReader<R> {
    reader: R,
    len_buf: [u8; 4],
    len_pos: usize,
    expected_len: Option<usize>,
    body_buf: Vec<u8>,
    body_pos: usize,
}

impl<R> Drop for NativeFrameReader<R> {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.body_buf);
    }
}

impl<R> NativeFrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            len_buf: [0u8; 4],
            len_pos: 0,
            expected_len: None,
            body_buf: Vec::new(),
            body_pos: 0,
        }
    }

    fn reset_state(&mut self) {
        self.len_buf = [0u8; 4];
        self.len_pos = 0;
        self.expected_len = None;
        zeroize::Zeroize::zeroize(&mut self.body_buf);
        self.body_buf.clear();
        self.body_pos = 0;
    }
}

impl<R: AsyncRead + Unpin> NativeFrameReader<R> {
    /// Cancel-safely reads the next Native Messaging JSON frame.
    ///
    /// Returns `Ok(None)` on clean EOF before the 4-byte length prefix. If cancelled mid-frame
    /// (e.g., inside `tokio::select!`), calling `read_next` again resumes at the exact byte offset.
    pub async fn read_next(&mut self) -> Result<Option<Value>, NativeFramingError> {
        if self.expected_len.is_none() {
            while self.len_pos < 4 {
                let n = self.reader.read(&mut self.len_buf[self.len_pos..]).await?;
                if n == 0 {
                    if self.len_pos == 0 {
                        return Ok(None);
                    }
                    self.reset_state();
                    return Err(NativeFramingError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated native messaging length header",
                    )));
                }
                self.len_pos += n;
            }

            let frame_len = u32::from_le_bytes(self.len_buf) as usize;
            if frame_len > MAX_INBOUND_BROWSER_BYTES {
                self.reset_state();
                return Err(NativeFramingError::MessageTooLarge {
                    len: frame_len,
                    limit: MAX_INBOUND_BROWSER_BYTES,
                });
            }

            self.expected_len = Some(frame_len);
            self.body_buf = Vec::with_capacity(frame_len.min(NATIVE_READ_CHUNK_CAP));
            self.body_pos = 0;
        }

        let frame_len = self.expected_len.unwrap_or(0);
        let mut scratch = zeroize::Zeroizing::new(vec![
            0u8;
            frame_len
                .saturating_sub(self.body_pos)
                .min(NATIVE_READ_CHUNK_CAP)
        ]);
        while self.body_pos < frame_len {
            let to_read = (frame_len - self.body_pos).min(scratch.len());
            let n = self.reader.read(&mut scratch[..to_read]).await?;
            if n == 0 {
                self.reset_state();
                return Err(NativeFramingError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated native messaging body",
                )));
            }
            self.body_buf.extend_from_slice(&scratch[..n]);
            self.body_pos += n;
        }

        let val = serde_json::from_slice::<Value>(&self.body_buf);
        self.reset_state();
        Ok(Some(val?))
    }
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

    let mut body = zeroize::Zeroizing::new(Vec::with_capacity(frame_len.min(NATIVE_READ_CHUNK_CAP)));
    let mut scratch = zeroize::Zeroizing::new(vec![0u8; frame_len.min(NATIVE_READ_CHUNK_CAP)]);
    let mut remaining = frame_len;
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        let n = reader.read(&mut scratch[..to_read]).await?;
        if n == 0 {
            return Err(NativeFramingError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated native messaging body",
            )));
        }
        body.extend_from_slice(&scratch[..n]);
        remaining -= n;
    }
    let val = serde_json::from_slice::<Value>(&body);
    Ok(Some(val?))
}

/// Writes one WebExtension Native Messaging length-prefixed (`u32` little-endian) UTF-8 JSON
/// message to `writer` in a single syscall, enforcing the strict 1 MiB browser outbound frame limit
/// and zeroizing the transient buffer before drop (including on async cancellation).
pub async fn write_native_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> Result<(), NativeFramingError> {
    let mut frame = zeroize::Zeroizing::new(Vec::with_capacity(256));
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut *frame, msg)?;
    let payload_len = frame.len() - 4;
    if payload_len > MAX_OUTBOUND_BROWSER_BYTES {
        return Err(NativeFramingError::MessageTooLarge {
            len: payload_len,
            limit: MAX_OUTBOUND_BROWSER_BYTES,
        });
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    writer.write_all(&frame).await?;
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

    #[tokio::test]
    async fn native_frame_reader_is_cancel_safe_across_select_interruptions() {
        let (mut tx, rx) = tokio::io::duplex(4096);
        let mut reader = NativeFrameReader::new(rx);

        let msg1 = json!({ "id": "m1", "method": "system.ping", "params": { "seq": 1 } });
        let msg2 = json!({ "id": "m2", "method": "ext.get_status", "params": { "seq": 2 } });
        let bytes1 = serde_json::to_vec(&msg1).unwrap();
        let len1 = (bytes1.len() as u32).to_le_bytes();

        // 1. Write only 2 of the 4 length-prefix bytes, then cancel `read_next()` via `select!`.
        tx.write_all(&len1[..2]).await.unwrap();
        let (cancel_tx1, cancel_rx1) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            let _ = cancel_tx1.send(());
        });
        let cancelled = tokio::select! {
            _ = cancel_rx1 => true,
            _ = reader.read_next() => false,
        };
        assert!(cancelled, "expected select! to cancel mid-header");

        // 2. Write remaining 2 header bytes + half the JSON body, then cancel again mid-body.
        let split = bytes1.len() / 2;
        tx.write_all(&len1[2..]).await.unwrap();
        tx.write_all(&bytes1[..split]).await.unwrap();
        let (cancel_tx2, cancel_rx2) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            let _ = cancel_tx2.send(());
        });
        let cancelled2 = tokio::select! {
            _ = cancel_rx2 => true,
            _ = reader.read_next() => false,
        };
        assert!(cancelled2, "expected select! to cancel mid-body");

        // 3. Write the rest of msg1 plus a full msg2 — both must decode cleanly with zero corruption.
        tx.write_all(&bytes1[split..]).await.unwrap();
        write_native_message(&mut tx, &msg2).await.unwrap();

        let got1 = reader.read_next().await.expect("read1").expect("some1");
        let got2 = reader.read_next().await.expect("read2").expect("some2");
        assert_eq!(got1, msg1);
        assert_eq!(got2, msg2);

        drop(tx);
        assert!(reader.read_next().await.expect("eof").is_none());
    }

    #[tokio::test]
    async fn incremental_reader_does_not_preallocate_16mib_on_truncated_header() {
        let huge_header = (MAX_INBOUND_BROWSER_BYTES as u32).to_le_bytes();
        let mut reader = NativeFrameReader::new(&huge_header[..]);
        let err = reader.read_next().await.expect_err("truncated 16 MiB body");
        assert!(matches!(err, NativeFramingError::Io(_)));
        assert!(reader.body_buf.capacity() <= NATIVE_READ_CHUNK_CAP);

        let mut slice = &huge_header[..];
        let err2 = read_native_message(&mut slice)
            .await
            .expect_err("truncated 16 MiB body");
        assert!(matches!(err2, NativeFramingError::Io(_)));
    }
}
