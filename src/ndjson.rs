use std::io;

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub const CLIENT_MAX_LINE_BYTES: usize = 1_048_576;
pub const SERVER_MAX_LINE_BYTES: usize = 8_388_608;

#[derive(Debug)]
pub enum FrameReadError {
    Eof,
    FrameTooLarge { max_bytes: usize },
    InvalidJson(String),
    Io(io::Error),
}

pub struct NdjsonReader<R> {
    inner: BufReader<R>,
    line: Vec<u8>,
}

impl<R: AsyncRead + Unpin> NdjsonReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            inner: BufReader::new(reader),
            line: Vec::new(),
        }
    }

    pub fn into_inner(self) -> R {
        self.inner.into_inner()
    }

    /// Read a single NDJSON object frame.
    ///
    /// Cancel-safe for use inside `tokio::select!`: partial line bytes consumed
    /// from the underlying `BufReader` are retained in `self.line` if the future
    /// is dropped before `\n` arrives.
    pub async fn read_object(
        &mut self,
        max_bytes: usize,
    ) -> Result<Map<String, Value>, FrameReadError> {
        loop {
            let chunk = self.inner.fill_buf().await.map_err(FrameReadError::Io)?;
            if chunk.is_empty() {
                if self.line.is_empty() {
                    return Err(FrameReadError::Eof);
                }
                self.line.clear();
                return Err(FrameReadError::InvalidJson(
                    "unexpected EOF before newline terminator".to_owned(),
                ));
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if self.line.len() + take > max_bytes {
                    self.inner.consume(take);
                    self.line.clear();
                    return Err(FrameReadError::FrameTooLarge { max_bytes });
                }
                self.line.extend_from_slice(&chunk[..take]);
                self.inner.consume(take);
                break;
            }
            let available = chunk.len();
            if self.line.len() + available > max_bytes {
                self.inner.consume(available);
                self.line.clear();
                return Err(FrameReadError::FrameTooLarge { max_bytes });
            }
            self.line.extend_from_slice(chunk);
            self.inner.consume(available);
        }

        let mut line = std::mem::take(&mut self.line);

        // Strip trailing LF and optional CR.
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            return Err(FrameReadError::InvalidJson("empty NDJSON line".to_owned()));
        }
        let text = std::str::from_utf8(&line)
            .map_err(|error| FrameReadError::InvalidJson(format!("invalid UTF-8: {error}")))?;
        let value: Value = serde_json::from_str(text)
            .map_err(|error| FrameReadError::InvalidJson(format!("invalid JSON: {error}")))?;
        match value {
            Value::Object(map) => Ok(map),
            _ => Err(FrameReadError::InvalidJson(
                "top-level JSON value must be an object".to_owned(),
            )),
        }
    }
}

#[derive(Debug)]
pub enum FrameWriteError {
    FrameTooLarge { actual: usize, max_bytes: usize },
    Io(io::Error),
}

pub async fn write_ndjson_checked<W, T>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), FrameWriteError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut bytes = serde_json::to_vec(value)
        .map_err(|error| FrameWriteError::Io(io::Error::new(io::ErrorKind::InvalidData, error)))?;
    bytes.push(b'\n');
    if bytes.len() > max_bytes {
        return Err(FrameWriteError::FrameTooLarge {
            actual: bytes.len(),
            max_bytes,
        });
    }
    writer
        .write_all(&bytes)
        .await
        .map_err(FrameWriteError::Io)?;
    writer.flush().await.map_err(FrameWriteError::Io)
}

pub async fn write_ndjson<W, T>(writer: &mut W, value: &T, max_bytes: usize) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    write_ndjson_checked(writer, value, max_bytes)
        .await
        .map_err(|error| match error {
            FrameWriteError::FrameTooLarge { actual, max_bytes } => io::Error::new(
                io::ErrorKind::InvalidData,
                format!("NDJSON frame size {actual} exceeds maximum {max_bytes} bytes"),
            ),
            FrameWriteError::Io(io_error) => io_error,
        })
}

/// Generate an opaque non-empty packet identifier (UUIDv4 format).
pub fn new_packet_id() -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn ndjson_reader_accepts_lf_and_crlf_and_rejects_invalid_frames() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        writer.write_all(b"{\"a\":1}\n{\"b\":2}\r\n").await.unwrap();
        drop(writer);

        let mut ndjson = NdjsonReader::new(reader);
        let first = ndjson.read_object(CLIENT_MAX_LINE_BYTES).await.unwrap();
        assert_eq!(first.get("a"), Some(&Value::from(1)));
        let second = ndjson.read_object(CLIENT_MAX_LINE_BYTES).await.unwrap();
        assert_eq!(second.get("b"), Some(&Value::from(2)));
        assert!(matches!(
            ndjson.read_object(CLIENT_MAX_LINE_BYTES).await,
            Err(FrameReadError::Eof)
        ));
    }

    #[tokio::test]
    async fn ndjson_reader_rejects_empty_non_object_invalid_utf8_and_oversized_lines() {
        for payload in [
            &b"\n"[..],
            &b"\r\n"[..],
            &b"[1,2,3]\n"[..],
            &b"\"str\"\n"[..],
            &b"123\n"[..],
            &b"\xff\xfe\n"[..],
            &b"{\"unterminated\":1"[..],
        ] {
            let (mut writer, reader) = tokio::io::duplex(1024);
            writer.write_all(payload).await.unwrap();
            drop(writer);
            let mut ndjson = NdjsonReader::new(reader);
            assert!(
                matches!(
                    ndjson.read_object(CLIENT_MAX_LINE_BYTES).await,
                    Err(FrameReadError::InvalidJson(_))
                ),
                "payload={payload:?}"
            );
        }

        let (mut writer, reader) = tokio::io::duplex(1024);
        writer
            .write_all(b"{\"key\":\"0123456789\"}\n")
            .await
            .unwrap();
        drop(writer);
        let mut ndjson = NdjsonReader::new(reader);
        assert!(matches!(
            ndjson.read_object(10).await,
            Err(FrameReadError::FrameTooLarge { max_bytes: 10 })
        ));
    }

    #[test]
    fn packet_ids_are_nonempty_and_distinct() {
        let a = new_packet_id();
        let b = new_packet_id();
        assert_eq!(a.len(), 36);
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn ndjson_reader_is_cancel_safe_across_select_interruptions() {
        let (mut writer, reader) = tokio::io::duplex(65536);
        let mut ndjson = NdjsonReader::new(reader);

        let payload = "x".repeat(20_000);
        let frame = format!("{{\"chunk\":\"{payload}\"}}\n");
        let split_a = 4096;
        let split_b = 12_000;

        writer
            .write_all(&frame.as_bytes()[..split_a])
            .await
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        tx.send(()).await.unwrap();

        // First read_object consumes the first chunk into self.line, then gets cancelled by select!.
        let interrupted = tokio::select! {
            biased;
            res = ndjson.read_object(CLIENT_MAX_LINE_BYTES) => {
                panic!("frame was incomplete, should not resolve: {res:?}");
            }
            Some(()) = rx.recv() => true,
        };
        assert!(interrupted);

        // Write a second partial chunk and interrupt again.
        writer
            .write_all(&frame.as_bytes()[split_a..split_b])
            .await
            .unwrap();
        tx.send(()).await.unwrap();
        let interrupted = tokio::select! {
            biased;
            res = ndjson.read_object(CLIENT_MAX_LINE_BYTES) => {
                panic!("frame was still incomplete, should not resolve: {res:?}");
            }
            Some(()) = rx.recv() => true,
        };
        assert!(interrupted);

        // Finish writing the frame and verify the complete object is decoded intact.
        writer
            .write_all(&frame.as_bytes()[split_b..])
            .await
            .unwrap();
        let obj = ndjson.read_object(CLIENT_MAX_LINE_BYTES).await.unwrap();
        assert_eq!(
            obj.get("chunk").and_then(Value::as_str),
            Some(payload.as_str())
        );
    }

    #[tokio::test]
    async fn write_ndjson_checked_reports_oversized_frames_distinctly() {
        let (mut writer, _reader) = tokio::io::duplex(64);
        let value = serde_json::json!({ "big": "0123456789abcdef" });
        let err = write_ndjson_checked(&mut writer, &value, 16)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            FrameWriteError::FrameTooLarge {
                actual,
                max_bytes: 16
            } if actual > 16
        ));
    }
}
