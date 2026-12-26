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
//!
//! For media players (e.g. VLC), which set up and play what they described, `SETUP` answers with the
//! stream's multicast group and port, and `PLAY`, `PAUSE` and `TEARDOWN` are acknowledged: the stream
//! is sent anyway, joining the group is up to the client. Unicast transport is not offered.

use super::{
    Message, RtspResult, SessionPath, StartLine, TRACK_PREFIX, parse_request_path, read_message,
};
use aes67_rs::receiver::config::{SessionInfo, SessionLeg};
use sdp::{SessionDescription, description::common::Attribute};
use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::SystemTime,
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

/// The methods the server supports.
const PUBLIC: &str = "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER";
/// How long an RTSP session lasts without requests, as told to clients; nothing happens when it ends.
const SESSION_TIMEOUT_SECS: u32 = 60;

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
    // the RTSP session of a client that set up a stream
    let mut rtsp_session: Option<String> = None;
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
                let (response, follow) =
                    respond(method, uri, &message, &current, local, &mut rtsp_session);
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
                let announce =
                    Message::request("ANNOUNCE", &followed.uri, cseq).with_sdp(served_sdp(info));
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
/// `rtsp_session` is the RTSP session of the connection, created by `SETUP`.
fn respond(
    method: &str,
    uri: &str,
    request: &Message,
    sessions: &Sessions,
    local: SocketAddr,
    rtsp_session: &mut Option<String>,
) -> (Message, Option<Followed>) {
    let cseq = request.cseq();
    if cseq.is_none() {
        return (Message::response(400, "Bad Request", None), None);
    }
    let method = method.to_ascii_uppercase();
    // requests in an RTSP session must name the right one
    if let Some(requested) = request.header("Session").map(session_id)
        && rtsp_session.as_deref() != Some(requested)
        && method != "SETUP"
    {
        return (Message::response(454, "Session Not Found", cseq), None);
    }
    let with_session = |response: Message, id: &str| {
        response.with_header("Session", format!("{id};timeout={SESSION_TIMEOUT_SECS}"))
    };
    match method.as_str() {
        "OPTIONS" => (
            Message::response(200, "OK", cseq).with_header("Public", PUBLIC),
            None,
        ),
        "DESCRIBE" => {
            let Some((path, None)) = parse_request_path(uri) else {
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
                        .with_sdp(served_sdp(info));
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
        "SETUP" => {
            let leg = parse_request_path(uri).and_then(|(path, track)| {
                // without a track: the first one, as for a session with a single stream
                let info = find(sessions, &path)?;
                info.legs
                    .iter()
                    .nth(track.unwrap_or(0))
                    .map(|(_, leg)| (leg.clone(), info.multicast_ttl))
            });
            let Some((leg, ttl)) = leg else {
                return (Message::response(404, "Not Found", cseq), None);
            };
            let Some(transport) = multicast_transport(&leg, ttl) else {
                return (Message::response(461, "Unsupported Transport", cseq), None);
            };
            let id = rtsp_session.get_or_insert_with(new_session_id).clone();
            let response = Message::response(200, "OK", cseq).with_header("Transport", transport);
            (with_session(response, &id), None)
        }
        "PLAY" | "PAUSE" | "TEARDOWN" | "GET_PARAMETER" | "SET_PARAMETER" => {
            let Some(id) = rtsp_session.clone() else {
                return if method == "PLAY" || method == "PAUSE" {
                    (Message::response(454, "Session Not Found", cseq), None)
                } else {
                    // e.g. a keep-alive before anything was set up
                    (Message::response(200, "OK", cseq), None)
                };
            };
            let mut response = Message::response(200, "OK", cseq);
            match method.as_str() {
                "PLAY" => response = response.with_header("Range", "npt=0.000-"),
                "TEARDOWN" => *rtsp_session = None,
                _ => {}
            }
            (with_session(response, &id), None)
        }
        _ => (
            Message::response(501, "Not Implemented", cseq).with_header("Public", PUBLIC),
            None,
        ),
    }
}

/// The session description as served: with `a=control` attributes naming its media descriptions
/// (`trackID=<index>`, in the order of the legs), so that clients can set them up one by one.
fn served_sdp(info: &SessionInfo) -> String {
    let mut sd = SessionDescription::from(info);
    sd.attributes
        .push(Attribute::new("control".to_owned(), Some("*".to_owned())));
    for (index, media) in sd.media_descriptions.iter_mut().enumerate() {
        media.attributes.push(Attribute::new(
            "control".to_owned(),
            Some(format!("{TRACK_PREFIX}{index}")),
        ));
    }
    sd.marshal()
}

/// The `Transport` of a leg sent to a multicast group with the session's TTL (RFC 2326), `None` for a
/// unicast leg.
fn multicast_transport(leg: &SessionLeg, ttl: u8) -> Option<String> {
    if !leg.destination_ip.is_multicast() {
        return None;
    }
    let rtp = leg.destination_port;
    let rtcp = leg
        .rtcp_port
        .unwrap_or_else(|| aes67_rs::rtcp::rtcp_port(rtp));
    let ttl = match leg.destination_ip {
        IpAddr::V4(_) => format!(";ttl={ttl}"),
        IpAddr::V6(_) => String::new(),
    };
    Some(format!(
        "RTP/AVP;multicast;destination={};source={};port={rtp}-{rtcp}{ttl}",
        leg.destination_ip, leg.origin_ip
    ))
}

/// The ID of a `Session` header: `<id>[;timeout=<seconds>]`.
fn session_id(header: &str) -> &str {
    header.split(';').next().unwrap_or_default().trim()
}

/// An RTSP session ID nobody can guess easily.
fn new_session_id() -> String {
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|it| it.as_nanos())
        .unwrap_or_default();
    format!("{:016X}", RandomState::new().hash_one(seed))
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
            multicast_ttl: aes67_rs::socket::DEFAULT_MULTICAST_TTL,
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

    #[test]
    fn the_transport_carries_the_ttl_of_the_session() {
        let info = session(1, 1, "a");
        let leg = &info.legs.primary;
        assert_eq!(
            multicast_transport(leg, 7).as_deref(),
            Some(
                "RTP/AVP;multicast;destination=239.69.1.1;source=192.168.1.10;port=5004-5005;ttl=7"
            )
        );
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

    /// Send `method` for `uri` with the given `Session` header, returns the status and the response.
    fn request(
        method: &str,
        uri: &str,
        session: Option<&str>,
        sessions: &Sessions,
        rtsp_session: &mut Option<String>,
    ) -> (u16, Message) {
        let mut request = Message::request(method, uri, 2);
        if let Some(session) = session {
            request = request.with_header("Session", session);
        }
        let local = SocketAddr::from(([127, 0, 0, 1], 9090));
        let (response, _) = respond(method, uri, &request, sessions, local, rtsp_session);
        assert_eq!(response.cseq(), Some("2"));
        let StartLine::Response { status, .. } = response.start else {
            panic!("not a response");
        };
        (status, response)
    }

    #[test]
    fn unsupported_methods_are_refused() {
        let sessions = Sessions::new();
        let (status, _) = request("RECORD", "rtsp://h/by-id/1", None, &sessions, &mut None);
        assert_eq!(status, 501);

        let mut request = Message::request("OPTIONS", "*", 1);
        request.headers.clear();
        let local = SocketAddr::from(([127, 0, 0, 1], 9090));
        let (response, _) = respond("OPTIONS", "*", &request, &sessions, local, &mut None);
        assert!(matches!(
            response.start,
            StartLine::Response { status: 400, .. }
        ));
    }

    #[test]
    fn each_leg_is_set_up_as_its_multicast_group() {
        let mut info = session(42, 1, "Stage left");
        info.legs.secondary = Some(SessionLeg {
            destination_ip: IpAddr::from([239, 70, 1, 1]),
            destination_port: 5006,
            origin_ip: IpAddr::from([192, 168, 2, 10]),
            refclk: RefClk::Traceable,
            rtcp_port: Some(6000),
        });
        let sessions = sessions(&[info]);
        let base = "rtsp://h:9090/by-name/Stage%20left";
        let mut rtsp_session = None;

        let (status, response) = request(
            "SETUP",
            &format!("{base}/trackID=0"),
            None,
            &sessions,
            &mut rtsp_session,
        );
        assert_eq!(status, 200);
        assert_eq!(
            response.header("Transport"),
            Some(
                "RTP/AVP;multicast;destination=239.69.1.1;source=192.168.1.10;port=5004-5005;ttl=32"
            )
        );
        let id = rtsp_session.clone().expect("session created");
        assert_eq!(
            response.header("Session"),
            Some(format!("{id};timeout=60").as_str())
        );

        // the second track joins the same RTSP session
        let (status, response) = request(
            "SETUP",
            &format!("{base}/trackID=1"),
            Some(&id),
            &sessions,
            &mut rtsp_session,
        );
        assert_eq!(status, 200);
        assert_eq!(
            response.header("Transport"),
            Some(
                "RTP/AVP;multicast;destination=239.70.1.1;source=192.168.2.10;port=5006-6000;ttl=32"
            )
        );
        assert_eq!(rtsp_session.as_deref(), Some(id.as_str()));

        let (status, response) = request("PLAY", base, Some(&id), &sessions, &mut rtsp_session);
        assert_eq!(status, 200);
        assert_eq!(response.header("Range"), Some("npt=0.000-"));
        let (status, _) = request(
            "GET_PARAMETER",
            base,
            Some(&id),
            &sessions,
            &mut rtsp_session,
        );
        assert_eq!(status, 200);
        let (status, _) = request("TEARDOWN", base, Some(&id), &sessions, &mut rtsp_session);
        assert_eq!(status, 200);
        assert!(rtsp_session.is_none());

        let (status, _) = request(
            "SETUP",
            &format!("{base}/trackID=2"),
            None,
            &sessions,
            &mut rtsp_session,
        );
        assert_eq!(status, 404);
    }

    #[test]
    fn play_needs_a_session() {
        let sessions = sessions(&[session(42, 1, "Mic")]);
        let mut rtsp_session = None;
        let (status, _) = request("PLAY", "/by-name/Mic", None, &sessions, &mut rtsp_session);
        assert_eq!(status, 454);
        request("SETUP", "/by-name/Mic", None, &sessions, &mut rtsp_session);
        let (status, _) = request(
            "PLAY",
            "/by-name/Mic",
            Some("wrong"),
            &sessions,
            &mut rtsp_session,
        );
        assert_eq!(status, 454);
    }

    #[test]
    fn unicast_streams_cannot_be_set_up() {
        let mut info = session(42, 1, "Direct");
        info.legs.primary.destination_ip = IpAddr::from([192, 168, 1, 20]);
        let (status, _) = request(
            "SETUP",
            "/by-name/Direct",
            None,
            &sessions(&[info]),
            &mut None,
        );
        assert_eq!(status, 461);
    }

    #[test]
    fn served_description_names_its_tracks() {
        let sdp = served_sdp(&session(42, 1, "Mic"));
        assert!(sdp.contains("a=control:*\r\n"), "{sdp}");
        assert!(sdp.contains("a=control:trackID=0\r\n"), "{sdp}");
    }
}
