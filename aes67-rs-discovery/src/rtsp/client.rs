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

//! Retrieving session descriptions from RTSP servers.

use super::{Message, RtspError, RtspResult, RtspUrl, SDP_MIME_TYPE, StartLine, read_message};
use std::time::Duration;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};

/// How long connecting and the answer to a `DESCRIBE` may take.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const DESCRIBE_CSEQ: u32 = 1;

/// Retrieve the session description at `url` once.
pub async fn describe(url: &RtspUrl, timeout: Duration) -> RtspResult<String> {
    let mut follower = Follower::connect(url, timeout, false).await?;
    tokio::time::timeout(timeout, follower.next_sdp())
        .await
        .map_err(|_| RtspError::Timeout)??
        .ok_or(RtspError::Closed)
}

/// A connection to an RTSP server that follows a session: the first SDP is the answer to `DESCRIBE`,
/// later ones are pushed by the server with `ANNOUNCE` when the session changes.
pub struct Follower {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    /// Whether to wait for the session to be announced if the server does not know it (yet), as
    /// RAVENNA recommends servers to keep the connection open for that.
    wait_if_not_found: bool,
}

impl Follower {
    /// Connect to the server and ask for the session at `url`.
    pub async fn connect(
        url: &RtspUrl,
        timeout: Duration,
        wait_if_not_found: bool,
    ) -> RtspResult<Self> {
        let stream =
            tokio::time::timeout(timeout, TcpStream::connect((url.host.as_str(), url.port)))
                .await
                .map_err(|_| RtspError::Timeout)??;
        stream.set_nodelay(true).ok();
        let (reader, mut writer) = stream.into_split();
        let request = Message::request("DESCRIBE", &url.to_string(), DESCRIBE_CSEQ)
            .with_header("Accept", SDP_MIME_TYPE);
        writer.write_all(&request.to_bytes()).await?;
        Ok(Follower {
            reader: BufReader::new(reader),
            writer,
            wait_if_not_found,
        })
    }

    /// The next session description. `None` once the server has closed the connection.
    pub async fn next_sdp(&mut self) -> RtspResult<Option<String>> {
        loop {
            let Some(message) = read_message(&mut self.reader).await? else {
                return Ok(None);
            };
            match &message.start {
                StartLine::Response { status, reason } => {
                    if message.cseq() != Some(&DESCRIBE_CSEQ.to_string()) {
                        continue;
                    }
                    match status {
                        200 if !message.body.is_empty() => return Ok(Some(message.body)),
                        404 if self.wait_if_not_found => continue,
                        _ => return Err(RtspError::Status(*status, reason.clone())),
                    }
                }
                StartLine::Request { method, .. } => {
                    let announce = method.eq_ignore_ascii_case("ANNOUNCE");
                    let response = if announce {
                        Message::response(200, "OK", message.cseq())
                    } else {
                        Message::response(501, "Not Implemented", message.cseq())
                    };
                    self.writer.write_all(&response.to_bytes()).await?;
                    if announce && !message.body.is_empty() {
                        return Ok(Some(message.body));
                    }
                }
            }
        }
    }
}
