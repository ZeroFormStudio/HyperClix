//! RTSP message parsing and WFD RTSP request helpers.
use crate::Result;
use anyhow::ensure;
use std::collections::BTreeMap;
use tokio::{io::AsyncWriteExt, net::TcpStream};

const MAX_RTSP_HEADER_BYTES: usize = 64 * 1024;
const MAX_RTSP_BODY_BYTES: usize = 1024 * 1024;

pub(super) struct RtspMessage {
    pub(super) start: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) body: String,
}
pub(super) fn parse_rtsp(buffer: &mut Vec<u8>) -> Result<Option<RtspMessage>> {
    let Some(head) = buffer.windows(4).position(|b| b == b"\r\n\r\n") else {
        ensure!(
            buffer.len() <= MAX_RTSP_HEADER_BYTES,
            "RTSP header exceeds 64 KiB safety limit without terminator: {} bytes",
            buffer.len()
        );
        return Ok(None);
    };
    ensure!(
        head <= MAX_RTSP_HEADER_BYTES,
        "RTSP header exceeds 64 KiB safety limit: {head} bytes"
    );
    let text = std::str::from_utf8(&buffer[..head])?;
    let mut lines = text.split("\r\n");
    let start = lines.next().unwrap_or("").to_string();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let length = headers
        .get("content-length")
        .map(|v| v.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    ensure!(
        length <= MAX_RTSP_BODY_BYTES,
        "RTSP Content-Length exceeds safety limit: {length}"
    );
    let end = head.saturating_add(4).saturating_add(length);
    if buffer.len() < end {
        return Ok(None);
    }
    let body = String::from_utf8_lossy(&buffer[head + 4..end]).into_owned();
    buffer.drain(..end);
    Ok(Some(RtspMessage {
        start,
        headers,
        body,
    }))
}
pub(super) async fn rtsp_send(
    socket: &mut TcpStream,
    start: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut message = format!("{start}\r\n");
    for (key, value) in headers {
        message.push_str(&format!("{key}: {value}\r\n"));
    }
    if !body.is_empty() {
        message.push_str("Content-Type: text/parameters\r\n");
    }
    message.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    socket.write_all(message.as_bytes()).await?;
    Ok(())
}

pub(crate) async fn rtsp_ok(
    socket: &mut TcpStream,
    cseq: String,
    extra: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut headers = Vec::with_capacity(extra.len() + 1);
    headers.push(("CSeq", cseq));
    headers.extend_from_slice(extra);
    rtsp_send(socket, "RTSP/1.0 200 OK", &headers, body).await
}
pub(super) async fn rtsp_request(
    socket: &mut TcpStream,
    sequence: &mut u32,
    sent: &mut BTreeMap<u32, String>,
    method: &str,
    url: &str,
    extra: Vec<(&str, String)>,
) -> Result<()> {
    *sequence += 1;
    sent.insert(*sequence, method.into());
    let mut headers = vec![("CSeq", sequence.to_string())];
    headers.extend(extra);
    rtsp_send(socket, &format!("{method} {url} RTSP/1.0"), &headers, "").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rtsp_handles_partial_complete_and_oversized_body() {
        let mut buf = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 5\r\n\r\nhel".to_vec();
        assert!(parse_rtsp(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"lo");
        let msg = parse_rtsp(&mut buf).unwrap().unwrap();
        assert_eq!(msg.start, "RTSP/1.0 200 OK");
        assert_eq!(msg.headers.get("cseq").map(String::as_str), Some("3"));
        assert_eq!(msg.body, "hello");
        assert!(buf.is_empty());

        let mut bad = b"RTSP/1.0 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n".to_vec();
        assert!(parse_rtsp(&mut bad).is_err());

        let mut huge_header = vec![b'A'; MAX_RTSP_HEADER_BYTES + 1];
        assert!(parse_rtsp(&mut huge_header).is_err());
    }
}
