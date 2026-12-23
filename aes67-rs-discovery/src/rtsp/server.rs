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

//! Serving the descriptions of the announced sessions. A client asks for a session with `DESCRIBE` and
//! keeps the connection open; whenever the session changes, its new description is pushed with
//! `ANNOUNCE`. If the session does not exist (yet), the answer is `404 Not Found`, but the connection
//! is kept and the description is pushed once it does, as RAVENNA recommends.

use super::{Message, RtspResult, SessionPath, StartLine, parse_session_path, read_message};
use aes67_rs::receiver::config::SessionInfo;
use sdp::SessionDescription;
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    select,
    sync::{mpsc, watch},
};
use tosub::Subsystem;
use tracing::{debug, info, warn};

/// The announced sessions, by session ID.
pub type Sessions = HashMap<u64, SessionInfo>;

/// Start serving `sessions` on `port` on all interfaces. Returns the server's subsystem, which stops
/// it (`None` if `subsys` is shutting down), and the port it listens on (useful with port 0).
pub async fn start(
    subsys: &Subsystem,
    port: u16,
    sessions: watch::Receiver<Arc<Sessions>>,
) -> std::io::Result<(Option<Subsystem>, u16)> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).await?;
    let port = listener.local_addr()?.port();
    info!("RTSP server listening on port {port}.");
    let server = subsys.spawn("rtsp-server", move |s: Subsystem| async move {
        loop {
            select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let sessions = sessions.clone();
                        s.spawn(format!("rtsp-{peer}"), move |c: Subsystem| async move {
                            debug!("RTSP client {peer} connected.");
                            if let Err(e) = serve(c, stream, sessions).await {
                                debug!("RTSP connection with {peer} failed: {e}");
                            }
                            debug!("RTSP client {peer} disconnected.");
                        });
                    }
                    Err(e) => warn!("Could not accept RTSP connection: {e}"),
                },
                _ = s.shutdown_requested() => break,
            }
        }
        info!("RTSP server on port {port} stopped.");
    });
    Ok((server, port))
}

/// The session a client follows.
struct Followed {
    /// The URI it asked for, the one changes are announced for.
    uri: String,
    path: SessionPath,
    /// The ID and version of the description the client has, if any.
    sent: Option<(u64, u64)>,
}

async fn serve(
    subsys: Subsystem,
    stream: TcpStream,
    mut sessions: watch::Receiver<Arc<Sessions>>,
) -> RtspResult<()> {
    stream.set_nodelay(true).ok();
    let local = stream.local_addr()?;
    let (reader, mut writer) = stream.into_split();

    // reading is not cancel safe, so it happens in a task of its own
    let (msg_tx, mut msg_rx) = mpsc::channel(8);
    let read_task = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        loop {
            let msg = read_message(&mut reader).await;
            let end = !matches!(msg, Ok(Some(_)));
            if msg_tx.send(msg).await.is_err() || end {
                break;
            }
        }
    });

    let mut followed: Option<Followed> = None;
    let mut cseq = 0u32;
    let result = loop {
        select! {
            msg = msg_rx.recv() => {
                let message = match msg {
                    Some(Ok(Some(message))) => message,
                    Some(Err(e)) => break Err(e),
                    Some(Ok(None)) | None => break Ok(()),
                };
                let StartLine::Request { method, uri } = &message.start else {
                    // the client's answer to an ANNOUNCE
                    continue;
                };
                let current = sessions.borrow_and_update().clone();
                let (response, follow) = respond(method, uri, &message, &current, local);
                if let Some(follow) = follow {
                    followed = Some(follow);
                }
                writer.write_all(&response.to_bytes()).await?;
            }
            changed = sessions.changed() => {
                if changed.is_err() {
                    break Ok(());
                }
                let current = sessions.borrow_and_update().clone();
                let Some(followed) = &mut followed else {
                    continue;
                };
                let Some(info) = find(&current, &followed.path) else {
                    continue;
                };
                let version = (info.id.id, info.id.version);
                if followed.sent == Some(version) {
                    continue;
                }
                cseq += 1;
                let announce = Message::request("ANNOUNCE", &followed.uri, cseq)
                    .with_sdp(SessionDescription::from(info).marshal());
                writer.write_all(&announce.to_bytes()).await?;
                followed.sent = Some(version);
            }
            _ = subsys.shutdown_requested() => break Ok(()),
        }
    };
    read_task.abort();
    result
}

/// The response to a request, and the session the client follows from now on, if it asked for one.
fn respond(
    method: &str,
    uri: &str,
    request: &Message,
    sessions: &Sessions,
    local: SocketAddr,
) -> (Message, Option<Followed>) {
    let cseq = request.cseq();
    if cseq.is_none() {
        return (Message::response(400, "Bad Request", None), None);
    }
    match method.to_ascii_uppercase().as_str() {
        "OPTIONS" => (
            Message::response(200, "OK", cseq).with_header("Public", "OPTIONS, DESCRIBE"),
            None,
        ),
        "DESCRIBE" => {
            let Some(path) = parse_session_path(uri) else {
                return (Message::response(404, "Not Found", cseq), None);
            };
            // a relative URI is announced as an absolute one
            let uri = if uri.starts_with('/') {
                format!("rtsp://{local}{uri}")
            } else {
                uri.to_owned()
            };
            match find(sessions, &path) {
                Some(info) => {
                    let response = Message::response(200, "OK", cseq)
                        .with_header("Content-Base", format!("{}/", uri.trim_end_matches('/')))
                        .with_sdp(SessionDescription::from(info).marshal());
                    let sent = Some((info.id.id, info.id.version));
                    (response, Some(Followed { uri, path, sent }))
                }
                None => (
                    Message::response(404, "Not Found", cseq),
                    Some(Followed {
                        uri,
                        path,
                        sent: None,
                    }),
                ),
            }
        }
        _ => (
            Message::response(501, "Not Implemented", cseq)
                .with_header("Public", "OPTIONS, DESCRIBE"),
            None,
        ),
    }
}

fn find<'a>(sessions: &'a Sessions, path: &SessionPath) -> Option<&'a SessionInfo> {
    match path {
        SessionPath::ById(id) => sessions.get(id),
        SessionPath::ByName(name) => sessions.values().find(|it| it.session_name() == *name),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::rtsp::{
        RtspError, RtspUrl,
        client::{DEFAULT_TIMEOUT, Follower, describe},
    };
    use aes67_rs::{
        formats::{SampleFormat, Session},
        legs::Legs,
        receiver::config::{RefClk, SessionLeg},
    };
    use std::{net::IpAddr, time::Duration};

    fn session(id: u64, version: u64, name: &str) -> SessionInfo {
        SessionInfo {
            id: Session { id, version },
            name: name.to_owned(),
            legs: Legs::single(SessionLeg {
                destination_ip: IpAddr::from([239, 69, 1, 1]),
                destination_port: 5004,
                origin_ip: IpAddr::from([192, 168, 1, 10]),
                refclk: RefClk::Traceable,
                rtcp_port: None,
            }),
            channels: 2,
            sample_format: SampleFormat::L24,
            sample_rate: 48_000,
            packet_time: "1".parse().expect("valid packet time"),
            channel_labels: vec!["L".to_owned(), "R".to_owned()],
            rtp_offset: 0,
            payload_type: 98,
            rtcp: Some(true),
        }
    }

    fn sessions(list: &[SessionInfo]) -> Arc<Sessions> {
        Arc::new(list.iter().map(|it| (it.id.id, it.clone())).collect())
    }

    /// Runs `test` against a server started with no sessions, with the sender to change them.
    async fn with_server<F, Fut>(test: F)
    where
        F: FnOnce(u16, watch::Sender<Arc<Sessions>>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let (tx, rx) = watch::channel(Arc::new(Sessions::new()));
                let (_server, port) = start(&s, 0, rx).await.expect("server started");
                tokio::time::timeout(Duration::from_secs(5), test(port, tx))
                    .await
                    .expect("test finished in time");
                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx.try_recv().expect("test body completed");
    }

    fn url(port: u16, path: &str) -> RtspUrl {
        RtspUrl::new("127.0.0.1", port, path)
    }

    #[tokio::test]
    async fn sessions_are_described_by_name_and_id() {
        with_server(|port, tx| async move {
            tx.send_replace(sessions(&[session(42, 1, "Stage left")]));
            let by_name = describe(&url(port, "/by-name/Stage%20left"), DEFAULT_TIMEOUT)
                .await
                .expect("described by name");
            assert!(by_name.contains("s=Stage left\r\n"), "{by_name}");
            let by_id = describe(&url(port, "/by-id/42"), DEFAULT_TIMEOUT)
                .await
                .expect("described by id");
            assert_eq!(by_id, by_name);
            assert!(matches!(
                describe(&url(port, "/by-name/unknown"), DEFAULT_TIMEOUT).await,
                Err(RtspError::Status(404, _))
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn changes_are_announced() {
        with_server(|port, tx| async move {
            tx.send_replace(sessions(&[session(42, 1, "Mic")]));
            let mut follower = Follower::connect(&url(port, "/by-name/Mic"), DEFAULT_TIMEOUT, true)
                .await
                .expect("connected");
            let first = follower.next_sdp().await.expect("sdp").expect("open");
            assert!(first.contains("o=- 42 1 "), "{first}");

            // another session changing is not announced
            tx.send_replace(sessions(&[session(42, 1, "Mic"), session(43, 1, "Other")]));
            tx.send_replace(sessions(&[session(42, 2, "Mic"), session(43, 1, "Other")]));
            let second = follower.next_sdp().await.expect("sdp").expect("open");
            assert!(second.contains("o=- 42 2 "), "{second}");
        })
        .await;
    }

    #[tokio::test]
    async fn unknown_session_is_announced_once_it_exists() {
        with_server(|port, tx| async move {
            let mut follower =
                Follower::connect(&url(port, "/by-name/Later"), DEFAULT_TIMEOUT, true)
                    .await
                    .expect("connected");
            let next = tokio::spawn(async move { follower.next_sdp().await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send_replace(sessions(&[session(7, 1, "Later")]));
            let sdp = next.await.expect("joined").expect("sdp").expect("open");
            assert!(sdp.contains("s=Later\r\n"), "{sdp}");
        })
        .await;
    }

    #[tokio::test]
    async fn unsupported_methods_are_refused() {
        let sessions = Sessions::new();
        let local = SocketAddr::from(([127, 0, 0, 1], 9090));
        let request = Message::request("SETUP", "rtsp://h/by-id/1", 2);
        let (response, follow) = respond("SETUP", "rtsp://h/by-id/1", &request, &sessions, local);
        assert!(follow.is_none());
        assert!(matches!(
            response.start,
            StartLine::Response { status: 501, .. }
        ));
        assert_eq!(response.cseq(), Some("2"));

        let mut request = Message::request("OPTIONS", "*", 1);
        request.headers.clear();
        let (response, _) = respond("OPTIONS", "*", &request, &sessions, local);
        assert!(matches!(
            response.start,
            StartLine::Response { status: 400, .. }
        ));
    }
}
