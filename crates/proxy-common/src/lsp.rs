use serde::Serialize;
use std::{
    io::{self, Read, Write},
    sync::Mutex,
};

#[cfg(feature = "tokio")]
use tokio::io::{AsyncRead, AsyncReadExt};

pub const CONTENT_LENGTH: &str = "Content-Length";
pub const HEADER_SEP: &[u8] = b"\r\n\r\n";

/// Longest header block of a message. Real ones are under 100 bytes.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Largest message body. Not every peer is the editor or the server (the
/// debug relays read from loopback sockets), so the announced length is
/// never trusted beyond this.
pub const MAX_BODY_BYTES: usize = 1 << 30;
/// Room reserved for a body before it arrives; a larger one grows with what
/// is actually sent.
const BODY_PREALLOCATION: usize = 16 * 1024 * 1024;

fn invalid_frame(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

fn check_header_size(header: &[u8]) -> io::Result<()> {
    if header.len() >= MAX_HEADER_BYTES {
        return Err(invalid_frame("message header too long"));
    }
    Ok(())
}

/// The body length a complete header block announces.
fn body_length(header: &[u8]) -> io::Result<usize> {
    let content_length = parse_content_length(header);
    if content_length > MAX_BODY_BYTES {
        return Err(invalid_frame("message body too large"));
    }
    Ok(content_length)
}

fn check_body_complete(read: usize, content_length: usize) -> io::Result<()> {
    if read != content_length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

pub struct LspReader<R> {
    reader: R,
}

impl<R: Read> LspReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    pub fn read_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut header_buf = Vec::with_capacity(64);
        loop {
            let mut byte = [0u8; 1];
            match self.reader.read(&mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => header_buf.push(byte[0]),
                Err(e) => return Err(e),
            }
            if header_buf.ends_with(HEADER_SEP) {
                break;
            }
            check_header_size(&header_buf)?;
        }

        // Read the body straight behind the header: one allocation and no
        // second copy, which matters for multi-megabyte `didOpen` texts and
        // completion lists.
        let content_length = body_length(&header_buf)?;
        let mut message = header_buf;
        message.reserve(content_length.min(BODY_PREALLOCATION));
        let read = (&mut self.reader)
            .take(content_length as u64)
            .read_to_end(&mut message)?;
        check_body_complete(read, content_length)?;
        Ok(Some(message))
    }
}

#[cfg(feature = "tokio")]
pub struct AsyncLspReader<R> {
    reader: R,
}

#[cfg(feature = "tokio")]
impl<R: AsyncRead + Unpin> AsyncLspReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    pub async fn read_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut header_buf = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match self.reader.read(&mut byte).await {
                Ok(0) => return Ok(None),
                Ok(_) => header_buf.push(byte[0]),
                Err(e) => return Err(e),
            }
            if header_buf.ends_with(HEADER_SEP) {
                break;
            }
            check_header_size(&header_buf)?;
        }

        let content_length = body_length(&header_buf)?;
        let mut message = header_buf;
        message.reserve(content_length.min(BODY_PREALLOCATION));
        let read = (&mut self.reader)
            .take(content_length as u64)
            .read_to_end(&mut message)
            .await?;
        check_body_complete(read, content_length)?;
        Ok(Some(message))
    }
}

/// Parse the `Content-Length` value from a complete LSP header block (the bytes
/// up to and including the `\r\n\r\n` separator). Returns `0` when absent.
///
/// Shared by the synchronous [`LspReader`] and the bridge's async reader, which
/// differ only in how they read bytes off the wire, not in how they frame them.
pub fn parse_content_length(header: &[u8]) -> usize {
    String::from_utf8_lossy(header)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            if name.eq_ignore_ascii_case(CONTENT_LENGTH) {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

/// The JSON body of a raw LSP message — everything after the `\r\n\r\n` header
/// separator — or `None` if the framing is absent.
pub fn lsp_body(raw: &[u8]) -> Option<&[u8]> {
    let sep_pos = raw.windows(4).position(|w| w == HEADER_SEP)?;
    Some(&raw[sep_pos + 4..])
}

/// DAP frames start with their `Content-Length` header. Anything else (for
/// example an HTTP request a web page sent to a debug relay's port) must end
/// the session instead of reaching the debugger, which can launch programs.
pub fn is_dap_frame(raw: &[u8]) -> bool {
    const HEADER: &[u8] = b"content-length:";
    raw.get(..HEADER.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(HEADER))
}

/// Whether `needle` occurs anywhere in `haystack`.
pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    // SIMD substring search: this runs on every message in both directions,
    // including high-volume `didChange` notifications.
    !needle.is_empty() && memchr::memmem::find(haystack, needle).is_some()
}

pub fn parse_lsp_content(raw: &[u8]) -> Option<serde_json::Value> {
    serde_json::from_slice(lsp_body(raw)?).ok()
}

/// Cheap check for the presence of an `"id"` key in the JSON body of a raw LSP
/// message. Used to skip full JSON parsing for notifications, which carry no
/// `id` and therefore cannot be responses or completion results.
pub fn raw_has_id(raw: &[u8]) -> bool {
    lsp_body(raw).is_some_and(|body| contains_subslice(body, b"\"id\":"))
}

pub fn encode_lsp(value: &impl Serialize) -> String {
    let json = serde_json::to_string(value).unwrap();
    format!("{CONTENT_LENGTH}: {}\r\n\r\n{json}", json.len())
}

/// Encode `value` as an LSP message and write it to a shared writer (e.g. a
/// server's stdin). Returns whether it was written and flushed.
pub fn send_lsp<W: Write + ?Sized>(writer: &Mutex<W>, value: &impl Serialize) -> bool {
    let encoded = encode_lsp(value);
    let mut writer = writer.lock().unwrap();
    writer.write_all(encoded.as_bytes()).is_ok() && writer.flush().is_ok()
}

/// Ask the server behind `writer` to cancel request `id` (best effort).
pub fn send_cancel<W: Write + ?Sized>(writer: &Mutex<W>, id: &serde_json::Value) {
    send_lsp(
        writer,
        &serde_json::json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::frame;

    #[test]
    fn reads_a_framed_message() {
        let body = r#"{"jsonrpc":"2.0","id":1}"#;
        let mut reader = LspReader::new(std::io::Cursor::new(frame(body)));
        let msg = reader.read_message().unwrap().expect("a message");
        assert_eq!(lsp_body(&msg), Some(body.as_bytes()));
        assert!(reader.read_message().unwrap().is_none()); // EOF
    }

    #[test]
    fn oversized_and_cut_off_frames_are_errors_without_allocating() {
        use std::io::ErrorKind;

        for length in [MAX_BODY_BYTES + 1, usize::MAX] {
            let header = format!("Content-Length: {length}\r\n\r\n");
            let mut reader = LspReader::new(std::io::Cursor::new(header.into_bytes()));
            assert_eq!(
                reader.read_message().unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }

        let endless_header = vec![b'x'; 2 * MAX_HEADER_BYTES];
        let mut reader = LspReader::new(std::io::Cursor::new(endless_header));
        assert_eq!(
            reader.read_message().unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        let cut_off = format!("Content-Length: {MAX_BODY_BYTES}\r\n\r\n{{}}");
        let mut reader = LspReader::new(std::io::Cursor::new(cut_off.into_bytes()));
        assert_eq!(
            reader.read_message().unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn http_requests_are_not_dap_frames() {
        assert!(is_dap_frame(b"Content-Length: 2\r\n\r\n{}"));
        assert!(is_dap_frame(b"content-length:2\r\n\r\n{}"));
        assert!(!is_dap_frame(
            b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}"
        ));
        assert!(!is_dap_frame(b""));
    }

    #[test]
    fn parses_content_length_case_insensitively() {
        assert_eq!(parse_content_length(b"Content-Length: 42\r\n\r\n"), 42);
        assert_eq!(parse_content_length(b"content-length: 7\r\n\r\n"), 7);
        // Missing / malformed header -> 0.
        assert_eq!(parse_content_length(b"X-Other: 1\r\n\r\n"), 0);
    }

    #[test]
    fn lsp_body_requires_framing() {
        assert_eq!(lsp_body(b"no separator here"), None);
        assert_eq!(lsp_body(b"H: 1\r\n\r\nbody"), Some(&b"body"[..]));
    }

    #[test]
    fn contains_subslice_basics() {
        assert!(contains_subslice(b"hello world", b"o w"));
        assert!(!contains_subslice(b"abc", b"abcd")); // needle longer than haystack
        assert!(!contains_subslice(b"abc", b"")); // empty needle
    }

    #[test]
    fn raw_has_id_detects_id_field() {
        assert!(raw_has_id(&frame(r#"{"id":1}"#)));
        assert!(!raw_has_id(&frame(r#"{"method":"x"}"#)));
    }
}
