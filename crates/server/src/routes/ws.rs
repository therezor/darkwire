//! The socket, bound to the hub.
//!
//! There is almost nothing here, and that is the design working: [`SessionHub`]
//! is transport-agnostic — it hands back a [`HubClient`] to push inbound frames
//! into and an [`OutboundStream`] to drain — so binding it to a WebSocket is one
//! loop. Everything a client can do arrives as a frame the hub parses, and
//! everything the server says goes out through the one stream. A channel binds
//! the same pair without a socket, and gets the same queueing, the same replay
//! and the same approval gate.
//!
//! The five decisions worth stating:
//!
//!  - **A browser may only open it from the page this server served.** A
//!    WebSocket is not subject to the same-origin policy, so without this any
//!    page the operator visits could open one to a loopback install with
//!    authentication off, send a message, and approve its own tool calls. A
//!    request with no `Origin` is not a browser's and is let through. An
//!    `Origin` named in `server.allowedHosts` is also accepted, for a reverse
//!    proxy that rewrites `Host`.
//!  - **The upgrade is authenticated, by the same layer as every other route.**
//!    It is `Required` in the manifest, so the auth matrix covers it — an
//!    unauthenticated socket is an anonymous, shell-capable agent, and it would
//!    not even show up in the route table it was missing from. The connection
//!    carries the login session it was opened with, so revoking that session
//!    closes it with [`CLOSE_SIGNED_OUT`].
//!  - **A plain GET answers 426 rather than 404.** A route that existed only as
//!    an upgrade handler would be hidden from the generated document and would
//!    answer a bare 404; a client that forgot the upgrade headers then reads it
//!    as "wrong URL" and looks for a path that does not exist.
//!  - **A socket that stops reading is closed, not buffered.** The hub counts
//!    the bytes it has handed over and not yet seen drained, and emits a close
//!    once they pass [`MAX_BUFFERED_BYTES`]; without it, one tab that stopped
//!    draining grows the process by the whole of a turn's output for as long as
//!    it stays open. A write the peer has not taken within [`SEND_TIMEOUT`]
//!    drops the socket, since the close the hub queued sits behind that write.
//!  - **A socket that sends faster than the hub runs frames stops being read.**
//!    At most [`MAX_INBOUND_FRAMES`](crate::hub::MAX_INBOUND_FRAMES) wait for
//!    the hub, each at most [`MAX_FRAME_BYTES`], and past that the read waits,
//!    so TCP pushes back on the sender rather than this process holding what
//!    it sent.

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::rejection::QueryRejection;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::Response;
use darkwire_core::ErrorKind;
use darkwire_protocol::ws::{CLOSE_SIGNED_OUT, ErrorCode};
use futures::{Sink, SinkExt as _, StreamExt as _};

use crate::auth_store::AuthSession;
use crate::errors::HttpError;
use crate::hosts::{Authority, HostPolicy};
use crate::hub::{CLOSE_TRY_AGAIN_LATER, ConnectOptions, Frame, Login, Outbound};
use crate::queries::WsQuery;
use crate::routes::AppState;
use crate::schema::validated;
use darkwire_core::db::blocking;

/// The origin a browser tab's sessions are recorded under.
const WEB_CHANNEL: &str = "web";

/// What the socket answers a request that did not ask to be upgraded.
const NOT_AN_UPGRADE: &str =
    "This endpoint speaks the DarkWire WebSocket protocol. Connect with an Upgrade request.";

/// Upgrade to the DarkWire WebSocket protocol.
///
/// The query is read and validated *before* the upgrade is accepted, which is
/// the reason it is not left to the hub: a client that sends `?session=` would
/// otherwise get a socket that opens, mints a conversation it did not ask for,
/// and looks to the user like it lost the one they were in.
pub async fn connect(
    State(state): State<AppState>,
    session: Option<Extension<AuthSession>>,
    headers: HeaderMap,
    uri: Uri,
    query: Result<Query<WsQuery>, QueryRejection>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, HttpError> {
    if !same_origin(&headers, &uri) && !listed_origin(&headers, &state.hosts) {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            ErrorCode::Unauthorized,
            ErrorKind::PermissionDenied,
            "This socket only accepts connections from the page this server serves.",
        ));
    }

    let Query(query) = query.map_err(|rejection| {
        // The same 422 every other route answers a failed schema with, rather
        // than axum's bare 400: a client reading one envelope should not have
        // to learn a second one for this route.
        HttpError::unprocessable(rejection.body_text())
    })?;
    let query = validated("query", query)?;

    // Not an upgrade. The authentication layer and the query check have both
    // already run by the time this is reached, so what is left really is only
    // the missing header.
    let upgrade = upgrade.map_err(|_| {
        HttpError::new(
            StatusCode::UPGRADE_REQUIRED,
            ErrorCode::BadRequest,
            ErrorKind::InvalidInput,
            NOT_AN_UPGRADE,
        )
    })?;

    let login = session.map(|Extension(session)| Login {
        id: session.id,
        expires_at_ms: session.expires_at_ms,
    });
    Ok(upgrade
        .max_message_size(MAX_FRAME_BYTES)
        // Equal to the message cap: a browser sends a message as one frame.
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve(state, socket, query, login)))
}

/// Whether a request's `Origin` is one `server.allowedHosts` names.
fn listed_origin(headers: &HeaderMap, hosts: &HostPolicy) -> bool {
    let Some((scheme, authority)) = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .and_then(|origin| origin.split_once("://"))
    else {
        return false;
    };
    Authority::parse(&without_default_port(scheme, authority))
        .is_some_and(|origin| hosts.lists(&origin))
}

/// Whether a request's `Origin`, when it has one, names the host it was sent
/// to.
///
/// Scheme-less, because the listener cannot tell whether TLS was terminated in
/// front of it. `null` never matches: it is what a sandboxed or opaque page
/// sends.
fn same_origin(headers: &HeaderMap, uri: &Uri) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some((scheme, authority)) = origin
        .to_str()
        .ok()
        .and_then(|origin| origin.split_once("://"))
    else {
        return false;
    };
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| uri.authority().map(axum::http::uri::Authority::as_str));
    host.is_some_and(|host| {
        without_default_port(scheme, authority) == without_default_port(scheme, host)
    })
}

/// The authority, lowercased, with the port a browser leaves out dropped.
fn without_default_port(scheme: &str, authority: &str) -> String {
    let authority = authority.to_ascii_lowercase();
    let default = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => ":80",
        "https" | "wss" => ":443",
        _ => return authority,
    };
    match authority.strip_suffix(default) {
        Some(bare) => bare.to_owned(),
        None => authority,
    }
}

/// Pumps one socket in both directions until either end stops.
///
/// A single loop rather than two tasks, and that is not only tidier: the hub's
/// close instruction and the client's own frames are then ordered against each
/// other by the same `select!`, so a connection told to go away cannot keep
/// feeding the hub frames on its way out.
async fn serve(state: AppState, socket: WebSocket, query: WsQuery, login: Option<Login>) {
    let view = query.view();
    let (client, mut outbound) = state.hub.connect(ConnectOptions {
        // A tab that names its session resumes it before it wants frames.
        awaits_resume: query.session.is_some(),
        session_key: query.session,
        agent_id: query.agent,
        channel: Some(WEB_CHANNEL.to_owned()),
        max_buffered_bytes: Some(MAX_BUFFERED_BYTES),
        auth_session: login.clone(),
        view,
        ..ConnectOptions::default()
    });
    let connection_id = client.id().to_owned();
    let (mut sink, mut stream) = socket.split();

    // A logout between the check at the upgrade and the attach above found no
    // connection to close. Asked after attaching, so every revocation lands on
    // one side of this or the other.
    let live = match login {
        Some(login) => {
            let auth = Arc::clone(&state.auth);
            blocking(move || auth.is_live(&login.id))
                .await
                .unwrap_or(false)
        }
        None => true,
    };
    if !live {
        send(&mut sink, close_frame(CLOSE_SIGNED_OUT)).await;
        client.close();
        return;
    }

    // A frame read and waiting for the hub to have room. While one waits the
    // socket is not read, so TCP pushes back on the peer, and writes to the
    // peer carry on: a turn still streams while its tab waits.
    let mut held: Option<Frame> = None;
    loop {
        tokio::select! {
            instruction = outbound.next() => match instruction {
                Some(Outbound::Text(text)) => {
                    if !send(&mut sink, Message::Text((&*text).into())).await {
                        break;
                    }
                }
                Some(Outbound::Close(code)) => {
                    // Best effort: a peer that has stopped reading will not get
                    // the frame either, and the outcome is the same.
                    send(&mut sink, close_frame(code)).await;
                    break;
                }
                // The hub detached this connection.
                None => break,
            },
            room = client.room(), if held.is_some() => match (room, held.take()) {
                (Some(room), Some(frame)) => client.receive_in(frame, room),
                // The hub's side of the connection has gone.
                _ => break,
            },
            frame = stream.next(), if held.is_none() => match frame {
                // Raw frames: the hub decodes bytes, parses JSON and answers a
                // bad frame with an `error` event on the socket that sent it,
                // so nothing here can fail on input a client controls.
                Some(Ok(Message::Text(text))) => held = Some(Frame::Text(text.to_string())),
                Some(Ok(Message::Binary(bytes))) => held = Some(Frame::Binary(bytes.to_vec())),
                // Ping and pong are answered by the transport itself.
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(error)) => {
                    tracing::debug!(%error, connection_id, "websocket errored");
                    break;
                }
            },
        }
    }

    // Idempotent, so the close frame above and a peer hang-up can both land
    // here without the hub seeing two departures.
    client.close();
}

/// Writes one message, giving up on a peer that has not taken it in time.
async fn send<S: Sink<Message> + Unpin>(sink: &mut S, message: Message) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, sink.send(message)).await,
        Ok(Ok(()))
    )
}

/// A close frame, with a reason a person reading a network log can follow.
fn close_frame(code: u16) -> Message {
    let reason = match code {
        CLOSE_SIGNED_OUT => "signed out",
        CLOSE_TRY_AGAIN_LATER => "client is not reading",
        _ => "",
    };
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// How long one write may wait for the peer to take it.
///
/// A peer whose receive window stays shut would otherwise hold this task, the
/// socket and every frame queued behind the write for as long as TCP allows.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest message a client may send, and the largest frame.
///
/// Files go over the upload route, so a frame only carries typed or pasted
/// text: twice a million-token paste (about 4 MB), for JSON escaping.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// How much a connection may have queued before it is dropped.
///
/// A client that stops reading is not a client to keep writing to: the frames
/// pile up in this process, and one stalled tab would otherwise be able to
/// exhaust the server's memory. Over the cap the socket closes with 1013 and
/// the connection detaches, which the client sees as a disconnect it can
/// resume from.
pub const MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;

/// Inline because `send` is private and a stalled peer cannot be staged over a
/// real socket without filling the kernel's buffers and waiting out the clock.
#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use axum::extract::ws::Message;
    use futures::sink;

    use super::send;

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_takes_a_write_is_given_up_on() {
        let mut stalled = sink::unfold((), |(), _: Message| {
            futures::future::pending::<Result<(), Infallible>>()
        });
        assert!(!send(&mut stalled, Message::Text("hello".into())).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_the_peer_takes_succeeds() {
        let mut taken = sink::drain();
        assert!(send(&mut taken, Message::Text("hello".into())).await);
    }
}
