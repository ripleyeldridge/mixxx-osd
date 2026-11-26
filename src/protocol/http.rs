use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub(crate) const MAX_HEADERS: usize = 16 * 1024;

#[derive(Debug)]
pub(crate) struct Request {
    pub method: String,
    pub target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Read without consuming stream bytes coalesced with the header in TCP.
pub(crate) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete request",
            ));
        }
        let take = available
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(available.len(), |pos| pos + 1);
        if line.len() + take > limit {
            return Err(invalid("request line or headers too large"));
        }
        let complete = available[take - 1] == b'\n';
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if complete {
            if !line.ends_with(b"\r\n") {
                return Err(invalid("expected CRLF"));
            }
            line.truncate(line.len() - 2);
            return Ok(line);
        }
    }
}

pub(crate) async fn read_request<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Request> {
    let first = read_line(reader, MAX_HEADERS).await?;
    let mut used = first.len() + 2;
    let first = std::str::from_utf8(&first).map_err(|_| invalid("invalid request line"))?;
    let parts: Vec<_> = first.split(' ').collect();
    if parts.len() != 3
        || !matches!(parts[0], "GET" | "PUT" | "SOURCE")
        || !matches!(parts[2], "HTTP/1.0" | "HTTP/1.1" | "ICE/1.0")
        || !parts[1].starts_with('/')
        || !parts[1].is_ascii()
        || parts[1].bytes().any(|b| b.is_ascii_control())
    {
        return Err(invalid("unsupported request line"));
    }
    let mut request = Request {
        method: parts[0].into(),
        target: parts[1].into(),
        headers: Vec::new(),
    };
    loop {
        let line = read_line(reader, MAX_HEADERS.saturating_sub(used)).await?;
        used += line.len() + 2;
        if used > MAX_HEADERS {
            return Err(invalid("headers too large"));
        }
        if line.is_empty() {
            return Ok(request);
        }
        if request.headers.len() >= 64 {
            return Err(invalid("too many headers"));
        }
        let line = std::str::from_utf8(&line).map_err(|_| invalid("invalid header"))?;
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid header"))?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return Err(invalid("invalid header"));
        }
        let name = name.to_ascii_lowercase();
        if request.headers.iter().any(|(key, _)| key == &name) {
            return Err(invalid("duplicate header"));
        }
        request.headers.push((name, value.trim().into()));
    }
}
