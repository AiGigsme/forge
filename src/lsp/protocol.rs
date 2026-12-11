use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;

pub fn encode_message(message: &Value) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(message).context("failed to encode JSON-RPC message")?;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(&body);
    Ok(frame)
}

pub async fn write_message<W>(writer: &mut W, message: &Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_message(message)?;
    writer
        .write_all(&frame)
        .await
        .context("failed to write LSP message")?;
    writer.flush().await.context("failed to flush LSP message")?;
    Ok(())
}

async fn read_header_line<R>(reader: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        let read = reader
            .read(&mut byte)
            .await
            .context("failed to read LSP header")?;
        if read == 0 {
            if line.is_empty() {
                return Ok(None);
            }
            bail!("unexpected EOF in LSP header line");
        }
        line.push(byte[0]);
        if line.len() > MAX_HEADER_LINE_BYTES {
            bail!("LSP header line exceeds the {MAX_HEADER_LINE_BYTES}-byte limit");
        }
        if byte[0] == b'\n' {
            return Ok(Some(line));
        }
    }
}

pub async fn read_message<R>(reader: &mut R) -> Result<Option<Value>>
where
    R: AsyncBufRead + Unpin,
{
    let mut content_length = None;
    let mut saw_input = false;
    let mut header_count = 0;
    let mut header_bytes = 0;
    loop {
        let Some(header_bytes_line) = read_header_line(reader).await? else {
            if saw_input {
                bail!("unexpected EOF in LSP headers");
            }
            return Ok(None);
        };
        saw_input = true;
        header_count += 1;
        header_bytes += header_bytes_line.len();
        if header_count > MAX_HEADERS || header_bytes > MAX_HEADER_BYTES {
            bail!("LSP headers exceed the size limit");
        }
        let header = String::from_utf8_lossy(&header_bytes_line);
        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("Content-Length") {
                let length = value
                    .trim()
                    .parse::<usize>()
                    .context("invalid LSP Content-Length")?;
                if length > MAX_MESSAGE_BYTES {
                    bail!("LSP message exceeds the {MAX_MESSAGE_BYTES}-byte limit");
                }
                content_length = Some(length);
            }
        }
    }

    let length = content_length.context("LSP frame is missing Content-Length")?;
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .await
        .context("failed to read LSP message body")?;
    serde_json::from_slice(&body)
        .map(Some)
        .context("LSP message body is not valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn framing_uses_body_byte_length() {
        let message = serde_json::json!({"jsonrpc":"2.0","method":"🦀"});
        let frame = encode_message(&message).unwrap();
        let body = serde_json::to_vec(&message).unwrap();
        assert!(frame.starts_with(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes()));
    }

    #[tokio::test]
    async fn reads_fragmented_and_coalesced_frames() {
        let first = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"ok":true}});
        let second = serde_json::json!({"jsonrpc":"2.0","method":"initialized","params":{}});
        let mut bytes = encode_message(&first).unwrap();
        bytes.extend(encode_message(&second).unwrap());

        let mut reader = BufReader::new(&bytes[..]);
        assert_eq!(read_message(&mut reader).await.unwrap(), Some(first.clone()));
        assert_eq!(read_message(&mut reader).await.unwrap(), Some(second));
        assert_eq!(read_message(&mut reader).await.unwrap(), None);

        let mut truncated = encode_message(&first).unwrap();
        truncated.pop();
        let mut reader = BufReader::new(&truncated[..]);
        assert!(read_message(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn accepts_additional_headers_and_rejects_missing_length() {
        let message = serde_json::json!({"jsonrpc":"2.0"});
        let body = serde_json::to_vec(&message).unwrap();
        let bytes = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut frame = bytes.into_bytes();
        frame.extend(body);
        let mut reader = BufReader::new(&frame[..]);
        assert_eq!(read_message(&mut reader).await.unwrap(), Some(message));

        let invalid = b"Content-Type: text/plain\r\n\r\n{}";
        let mut reader = BufReader::new(&invalid[..]);
        assert!(read_message(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn rejects_oversized_headers_before_the_body_limit() {
        let mut bytes = format!("X-Test: {}\r\n", "a".repeat(9_000)).into_bytes();
        bytes.extend(b"Content-Length: 2\r\n\r\n{}");
        let mut reader = BufReader::new(&bytes[..]);
        assert!(read_message(&mut reader).await.is_err());

        let mut bytes = Vec::new();
        for _ in 0..MAX_HEADERS + 1 {
            bytes.extend(b"X-Test: value\r\n");
        }
        bytes.extend(b"Content-Length: 2\r\n\r\n{}");
        let mut reader = BufReader::new(&bytes[..]);
        assert!(read_message(&mut reader).await.is_err());
    }
}
