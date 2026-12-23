/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! The part of RTSP 1.0 (RFC 2326) that RAVENNA uses to exchange session descriptions: a receiver
//! retrieves a session's SDP with `DESCRIBE`, keeps the connection open and the sender pushes changed
//! SDPs with `ANNOUNCE`. Sessions are addressed as `/by-name/<session name>` or `/by-id/<session id>`.
//! Streams are always multicast, so `SETUP`, `PLAY` and `TEARDOWN` are not supported.

pub mod client;
pub mod server;

use std::fmt;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// The RTSP port if a URL gives none.
pub const DEFAULT_PORT: u16 = 554;

/// The most bytes the start line and headers of a message may take.
const MAX_HEADER_BYTES: u64 = 8 * 1024;
/// The largest body accepted, generous for an SDP.
const MAX_BODY_BYTES: usize = 64 * 1024;

const VERSION: &str = "RTSP/1.0";
pub const SDP_MIME_TYPE: &str = "application/sdp";

#[derive(Debug, Error)]
pub enum RtspError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed RTSP message: {0}")]
    Malformed(String),
    #[error("invalid RTSP URL: {0}")]
    InvalidUrl(String),
    #[error("RTSP server answered {0} {1}")]
    Status(u16, String),
    #[error("RTSP server did not answer in time")]
    Timeout,
    #[error("RTSP server closed the connection")]
    Closed,
}

pub type RtspResult<T> = Result<T, RtspError>;

/// The first line of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartLine {
    Request { method: String, uri: String },
    Response { status: u16, reason: String },
}

/// An RTSP request or response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub start: StartLine,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Message {
    pub fn request(method: &str, uri: &str, cseq: u32) -> Self {
        Message {
            start: StartLine::Request {
                method: method.to_owned(),
                uri: uri.to_owned(),
            },
            headers: vec![("CSeq".to_owned(), cseq.to_string())],
            body: String::new(),
        }
    }

    /// A response to a request with the given `CSeq`, which it repeats.
    pub fn response(status: u16, reason: &str, cseq: Option<&str>) -> Self {
        Message {
            start: StartLine::Response {
                status,
                reason: reason.to_owned(),
            },
            headers: cseq
                .map(|it| vec![("CSeq".to_owned(), it.to_owned())])
                .unwrap_or_default(),
            body: String::new(),
        }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn with_sdp(self, sdp: String) -> Self {
        let mut it = self.with_header("Content-Type", SDP_MIME_TYPE);
        it.body = sdp;
        it
    }

    /// The value of a header, whose name is not case sensitive.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn cseq(&self) -> Option<&str> {
        self.header("CSeq")
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = match &self.start {
            StartLine::Request { method, uri } => format!("{method} {uri} {VERSION}\r\n"),
            StartLine::Response { status, reason } => format!("{VERSION} {status} {reason}\r\n"),
        };
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if !self.body.is_empty() {
            out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        out.push_str("\r\n");
        out.push_str(&self.body);
        out.into_bytes()
    }
}

/// Read the next message. `None` once the peer has closed the connection between messages.
pub async fn read_message<R: AsyncBufRead + Unpin>(reader: &mut R) -> RtspResult<Option<Message>> {
    let mut head = String::new();
    let mut start_line = None;
    let mut headers = Vec::new();
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(head.len() as u64);
        if remaining == 0 {
            return Err(RtspError::Malformed("headers too long".to_owned()));
        }
        let mut line = String::new();
        let read = (&mut *reader).take(remaining).read_line(&mut line).await?;
        if read == 0 {
            return if start_line.is_none() && headers.is_empty() {
                Ok(None)
            } else {
                Err(RtspError::Closed)
            };
        }
        head.push_str(&line);
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if start_line.is_none() {
                // empty lines between messages are allowed
                continue;
            }
            break;
        }
        match start_line {
            None => start_line = Some(parse_start_line(line)?),
            Some(_) => {
                let (name, value) = line
                    .split_once(':')
                    .ok_or_else(|| RtspError::Malformed(format!("invalid header: {line}")))?;
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
        }
    }

    let mut message = Message {
        start: start_line.expect("the loop only ends after the start line"),
        headers,
        body: String::new(),
    };
    let length = match message.header("Content-Length") {
        Some(it) => it
            .parse::<usize>()
            .map_err(|_| RtspError::Malformed(format!("invalid Content-Length: {it}")))?,
        None => 0,
    };
    if length > MAX_BODY_BYTES {
        return Err(RtspError::Malformed(format!("body too long: {length}")));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    message.body = String::from_utf8(body)
        .map_err(|_| RtspError::Malformed("body is not UTF-8".to_owned()))?;
    Ok(Some(message))
}

fn parse_start_line(line: &str) -> RtspResult<StartLine> {
    let malformed = || RtspError::Malformed(format!("invalid start line: {line}"));
    let mut parts = line.splitn(3, ' ');
    let (first, second, third) = (
        parts.next().ok_or_else(malformed)?,
        parts.next().ok_or_else(malformed)?,
        parts.next().unwrap_or_default(),
    );
    if first.starts_with("RTSP/") {
        let status = second.parse().map_err(|_| malformed())?;
        Ok(StartLine::Response {
            status,
            reason: third.to_owned(),
        })
    } else if third.starts_with("RTSP/") {
        Ok(StartLine::Request {
            method: first.to_owned(),
            uri: second.to_owned(),
        })
    } else {
        Err(malformed())
    }
}

/// An `rtsp://<host>[:<port>][<path>]` URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RtspUrl {
    /// A host name or an IP address, IPv6 addresses without brackets.
    pub host: String,
    pub port: u16,
    /// The (percent-encoded) path, `/` if the URL has none.
    pub path: String,
}

impl RtspUrl {
    pub fn new(host: impl Into<String>, port: u16, path: impl Into<String>) -> Self {
        RtspUrl {
            host: host.into(),
            port,
            path: path.into(),
        }
    }

    pub fn parse(url: &str) -> RtspResult<Self> {
        let invalid = || RtspError::InvalidUrl(url.to_owned());
        let rest = url
            .trim()
            .strip_prefix("rtsp://")
            .or_else(|| url.trim().strip_prefix("RTSP://"))
            .ok_or_else(invalid)?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, rest) = v6.split_once(']').ok_or_else(invalid)?;
            let port = match rest.strip_prefix(':') {
                Some(port) => port.parse().map_err(|_| invalid())?,
                None if rest.is_empty() => DEFAULT_PORT,
                None => return Err(invalid()),
            };
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, port.parse().map_err(|_| invalid())?),
                None => (authority, DEFAULT_PORT),
            }
        };
        if host.is_empty() {
            return Err(invalid());
        }
        Ok(RtspUrl::new(host, port, path))
    }

    /// The URL of the session with the given name on this URL's server.
    pub fn with_session_name(&self, name: &str) -> Self {
        RtspUrl::new(self.host.clone(), self.port, by_name_path(name))
    }
}

impl fmt::Display for RtspUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "rtsp://[{}]:{}{}", self.host, self.port, self.path)
        } else {
            write!(f, "rtsp://{}:{}{}", self.host, self.port, self.path)
        }
    }
}

/// How a request names a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPath {
    ByName(String),
    ById(u64),
}

/// The session a request URI names: an absolute URL or a path, `/by-name/<name>` (percent-encoded) or
/// `/by-id/<id>`.
pub fn parse_session_path(uri: &str) -> Option<SessionPath> {
    parse_request_path(uri).map(|(path, _)| path)
}

/// The session a request URI names and the track (media description) of it, if it names one:
/// `<session path>/trackID=<index>`, as the session's `a=control` attributes give it. A slash in a
/// session name must be percent-encoded.
pub fn parse_request_path(uri: &str) -> Option<(SessionPath, Option<usize>)> {
    let path = match RtspUrl::parse(uri) {
        Ok(url) => url.path,
        Err(_) => uri.to_owned(),
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = path.strip_suffix('/').unwrap_or(path);
    if let Some(name) = path.strip_prefix("/by-name/") {
        let (name, track) = split_track(name)?;
        let name = percent_decode(name);
        (!name.is_empty()).then_some((SessionPath::ByName(name), track))
    } else {
        let (id, track) = split_track(path.strip_prefix("/by-id/")?)?;
        Some((SessionPath::ById(id.parse().ok()?), track))
    }
}

/// Split `<session>[/trackID=<index>]`. `None` if what follows the session is not a track.
fn split_track(path: &str) -> Option<(&str, Option<usize>)> {
    match path.split_once('/') {
        None => Some((path, None)),
        Some((session, track)) => {
            let index = track.strip_prefix(TRACK_PREFIX)?.parse().ok()?;
            Some((session, Some(index)))
        }
    }
}

/// How the media descriptions of a session are named in its `a=control` attributes.
pub const TRACK_PREFIX: &str = "trackID=";

pub fn by_name_path(name: &str) -> String {
    format!("/by-name/{}", percent_encode(name))
}

pub fn by_id_path(id: u64) -> String {
    format!("/by-id/{id}")
}

/// Percent-encode everything but unreserved characters (RFC 3986).
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decode `%XX` sequences; anything that is not a valid sequence is kept as it is.
pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = value.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod test {
    use super::*;
    use tokio::io::BufReader;

    async fn parse_all(text: &str) -> Vec<Message> {
        let mut reader = BufReader::new(text.as_bytes());
        let mut messages = vec![];
        while let Some(msg) = read_message(&mut reader).await.expect("valid") {
            messages.push(msg);
        }
        messages
    }

    #[tokio::test]
    async fn messages_are_read_and_written() {
        let request = Message::request("DESCRIBE", "rtsp://host:9090/by-name/Stage%20left", 3)
            .with_header("Accept", SDP_MIME_TYPE);
        let response = Message::response(200, "OK", Some("3")).with_sdp("v=0\r\n".to_owned());
        let mut text = String::from_utf8(request.to_bytes()).expect("utf8");
        text.push_str("\r\n");
        text.push_str(&String::from_utf8(response.to_bytes()).expect("utf8"));
        let parsed = parse_all(&text).await;
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].start, request.start);
        assert_eq!(parsed[0].header("accept"), Some(SDP_MIME_TYPE));
        assert_eq!(parsed[0].cseq(), Some("3"));
        assert_eq!(parsed[1].start, response.start);
        assert_eq!(parsed[1].body, "v=0\r\n");
        assert_eq!(parsed[1].header("content-type"), Some(SDP_MIME_TYPE));
    }

    #[tokio::test]
    async fn oversized_messages_are_rejected() {
        let text = format!("OPTIONS * RTSP/1.0\r\nX: {}\r\n\r\n", "a".repeat(10_000));
        let mut reader = BufReader::new(text.as_bytes());
        assert!(read_message(&mut reader).await.is_err());

        let text = "OPTIONS * RTSP/1.0\r\nContent-Length: 1000000\r\n\r\n";
        let mut reader = BufReader::new(text.as_bytes());
        assert!(read_message(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn truncated_message_is_an_error() {
        let mut reader = BufReader::new("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n".as_bytes());
        assert!(matches!(
            read_message(&mut reader).await,
            Err(RtspError::Closed)
        ));
    }

    #[test]
    fn urls_are_parsed() {
        assert_eq!(
            RtspUrl::parse("rtsp://xyz:8080/by-name/special-session").expect("valid"),
            RtspUrl::new("xyz", 8080, "/by-name/special-session")
        );
        assert_eq!(
            RtspUrl::parse("rtsp://192.168.1.1").expect("valid"),
            RtspUrl::new("192.168.1.1", 554, "/")
        );
        assert_eq!(
            RtspUrl::parse("rtsp://[fe80::1]:9090/by-id/1").expect("valid"),
            RtspUrl::new("fe80::1", 9090, "/by-id/1")
        );
        assert_eq!(
            RtspUrl::new("fe80::1", 9090, "/by-id/1").to_string(),
            "rtsp://[fe80::1]:9090/by-id/1"
        );
        assert!(RtspUrl::parse("http://xyz/").is_err());
        assert!(RtspUrl::parse("rtsp://xyz:port/").is_err());
        assert!(RtspUrl::parse("rtsp:///by-id/1").is_err());
    }

    #[test]
    fn session_paths_are_parsed() {
        assert_eq!(
            parse_session_path("rtsp://xyz:8080/by-name/Stage%20left"),
            Some(SessionPath::ByName("Stage left".to_owned()))
        );
        assert_eq!(
            parse_session_path("/by-name/Stage left/"),
            Some(SessionPath::ByName("Stage left".to_owned()))
        );
        assert_eq!(
            parse_request_path("rtsp://xyz/by-name/Combo%20In%201%2F2/trackID=1"),
            Some((SessionPath::ByName("Combo In 1/2".to_owned()), Some(1)))
        );
        assert_eq!(
            parse_request_path("/by-id/42/trackID=0/"),
            Some((SessionPath::ById(42), Some(0)))
        );
        assert_eq!(parse_request_path("/by-name/Combo In 1/2"), None);
        assert_eq!(
            parse_session_path("rtsp://xyz/by-id/0815"),
            Some(SessionPath::ById(815))
        );
        assert_eq!(parse_session_path("rtsp://xyz/"), None);
        assert_eq!(parse_session_path("/by-name/"), None);
        assert_eq!(parse_session_path("*"), None);
    }

    #[test]
    fn names_survive_percent_encoding() {
        for name in ["Stage left", "Mic 1/2", "Größe : 100%", "plain"] {
            assert_eq!(percent_decode(&percent_encode(name)), name);
        }
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }
}
