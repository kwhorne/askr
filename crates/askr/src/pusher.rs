//! Pusher-compatible WebSocket endpoint + HTTP trigger — a drop-in Reverb for
//! the common case (public and authenticated channels), so Laravel Echo and
//! Livewire's streaming talk to Askr with no frontend config change.
//!
//! Two endpoints (both fed by the shared broadcast ring, so a publish from any
//! worker/sidecar reaches every subscriber in every process):
//!
//!   WS   /app/{key}                 client connections (subscribe / events)
//!   POST /apps/{app_id}/events       the Pusher HTTP API Laravel's broadcaster
//!                                    calls server-side to trigger events
//!
//! Scope: public channels work fully. `private-`/`presence-` subscriptions must carry
//! the HMAC signature Laravel's `/broadcasting/auth` produces whenever a secret is
//! configured (`[pusher] secret` or a `[[pusher.app]]`); without one they are accepted,
//! for development. Presence channels list their members and announce who joins and
//! leaves, across every worker (see `presence.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use bytes::Bytes;
use fastwebsockets::upgrade::UpgradeFut;
use fastwebsockets::{FragmentCollector, Frame, OpCode, Payload};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

type HmacSha256 = Hmac<Sha256>;

/// One Pusher application: `[[pusher.app]]`. Clients find it by `key` (the WebSocket
/// path `/app/{key}`), servers by `id` (the trigger path `/apps/{id}/events`), and both
/// prove themselves with `secret`. Each app has its own channels: an event published to
/// `orders` in one never reaches a subscriber of `orders` in another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PusherApp {
    pub id: String,
    pub key: String,
    pub secret: String,
}

/// The app a WebSocket path names, when apps are configured.
pub fn app_by_key<'a>(apps: &'a [PusherApp], path: &str) -> Option<&'a PusherApp> {
    let key = path.strip_prefix("/app/")?.split(['/', '?']).next()?;
    apps.iter().find(|a| a.key == key)
}

/// The app a trigger path (`/apps/{id}/events`) names, when apps are configured.
pub fn app_by_id<'a>(apps: &'a [PusherApp], path: &str) -> Option<&'a PusherApp> {
    let id = path.strip_prefix("/apps/")?.strip_suffix("/events")?;
    apps.iter().find(|a| a.id == id)
}

/// The key under which a trigger marks what it published to the broadcast ring, so the
/// ring's other readers can tell a Pusher event from an `askr_broadcast()` one.
const ORIGIN: &str = "_askr_pusher";

/// Constant-time equality for two byte strings.
///
/// A signature compared with `==` (or `eq_ignore_ascii_case`) returns at the first
/// differing byte, and how long that takes tells a patient caller how many leading
/// bytes they got right. Both signature checks in this file go through here.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Pusher subscription signature: `HMAC-SHA256(secret, string_to_sign)`, hex.
/// For private channels the string is `socket_id:channel`; presence channels
/// append `:channel_data`.
fn sign(secret: &str, string_to_sign: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(string_to_sign.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verify a `pusher:subscribe` auth token (`"{app_key}:{hex_signature}"`) for a
/// private/presence channel against the shared app secret.
fn verify_subscription(
    secret: &str,
    socket_id: &str,
    channel: &str,
    channel_data: Option<&str>,
    provided_auth: &str,
) -> bool {
    let sts = match channel_data {
        Some(cd) => format!("{socket_id}:{channel}:{cd}"),
        None => format!("{socket_id}:{channel}"),
    };
    let expected = sign(secret, &sts);
    // The token is "app_key:signature"; compare the signature half.
    let provided = provided_auth.rsplit(':').next().unwrap_or("");
    ct_eq(
        provided.to_ascii_lowercase().as_bytes(),
        expected.as_bytes(),
    )
}

/// Why a `POST /apps/{id}/events` trigger was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum TriggerRejected {
    /// One of the required `auth_*` / `body_md5` parameters is missing.
    MissingAuth,
    /// `body_md5` does not match the body that arrived.
    BodyMismatch,
    /// `auth_timestamp` is more than [`TRIGGER_MAX_SKEW_SECS`] from now.
    StaleTimestamp,
    /// The HMAC does not verify against the configured secret.
    BadSignature,
    /// `auth_key` is not the key of the app the path names.
    WrongKey,
}

impl std::fmt::Display for TriggerRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TriggerRejected::MissingAuth => {
                "missing auth_key/auth_timestamp/auth_version/body_md5/auth_signature"
            }
            TriggerRejected::BodyMismatch => "body_md5 does not match the request body",
            TriggerRejected::StaleTimestamp => "auth_timestamp is outside the allowed window",
            TriggerRejected::BadSignature => "auth_signature does not verify",
            TriggerRejected::WrongKey => "auth_key is not this app's key",
        })
    }
}

/// How far `auth_timestamp` may be from the server clock. Pusher's own limit.
pub const TRIGGER_MAX_SKEW_SECS: u64 = 600;

/// Largest WebSocket message a client may send. Pusher's protocol messages are a
/// few hundred bytes of JSON; fastwebsockets' default was 64 *MiB*, buffered per
/// connection, for anyone who opened one.
pub const MAX_CLIENT_MESSAGE_BYTES: usize = 64 * 1024;
/// Channels one connection may hold. Echo subscribes to a handful; the set was
/// unbounded, and a channel name is a `String` kept for the life of the socket.
pub const MAX_SUBSCRIPTIONS: usize = 256;
/// Pusher's own limit on a channel name.
pub const MAX_CHANNEL_NAME: usize = 164;

/// Verify the Pusher HTTP API signature on a trigger request.
///
/// This is the authentication the endpoint never had. Without it, anyone who could
/// reach the server could `POST /apps/{anything}/events` and publish into every
/// channel — `private-` and `presence-` included — and each subscribed client would
/// receive it as a legitimate server event, straight past the HMAC that
/// [`verify_subscription`] enforces on the way *in*. A read-side check with an open
/// write side is not a check.
///
/// The scheme is Pusher's (and therefore what `pusher-php-server`, which Laravel's
/// broadcaster uses, sends on every request): the query carries `auth_key`,
/// `auth_timestamp`, `auth_version`, `body_md5` and `auth_signature`; the signature
/// is `HMAC-SHA256(secret, "POST\n{path}\n{query sorted by key, minus
/// auth_signature}")`, hex. `now` is a parameter so the timestamp window is testable
/// against the published 2012 vector.
pub fn verify_trigger(
    secret: &str,
    expected_key: Option<&str>,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    now: u64,
) -> Result<(), TriggerRejected> {
    let mut params: Vec<(String, String)> = query
        .unwrap_or("")
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), v.to_string()),
            None => (kv.to_ascii_lowercase(), String::new()),
        })
        .collect();

    let take = |params: &mut Vec<(String, String)>, name: &str| -> Option<String> {
        let i = params.iter().position(|(k, _)| k == name)?;
        Some(params.remove(i).1)
    };
    let signature = take(&mut params, "auth_signature").ok_or(TriggerRejected::MissingAuth)?;
    let find = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let (Some(key), Some(ts), Some(_ver), Some(md5)) = (
        find("auth_key"),
        find("auth_timestamp"),
        find("auth_version"),
        find("body_md5"),
    ) else {
        return Err(TriggerRejected::MissingAuth);
    };
    // With apps configured, the key is part of the identity: the right signature under
    // another app's key is still another app.
    if expected_key.is_some_and(|k| !ct_eq(k.as_bytes(), key.as_bytes())) {
        return Err(TriggerRejected::WrongKey);
    }

    // The body hash is checked first and in constant time: it is the cheapest thing
    // to get wrong, and it pins the signature to *this* body rather than to any body
    // an attacker can replay a captured signature over.
    let got = {
        use md5::{Digest, Md5};
        let mut h = Md5::new();
        h.update(body);
        h.finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    if !ct_eq(md5.to_ascii_lowercase().as_bytes(), got.as_bytes()) {
        return Err(TriggerRejected::BodyMismatch);
    }

    let ts: u64 = ts.parse().map_err(|_| TriggerRejected::StaleTimestamp)?;
    if now.abs_diff(ts) > TRIGGER_MAX_SKEW_SECS {
        return Err(TriggerRejected::StaleTimestamp);
    }

    params.sort();
    let query_sorted = params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let string_to_sign = format!("POST\n{path}\n{query_sorted}");
    let expected = sign(secret, &string_to_sign);
    if !ct_eq(
        signature.to_ascii_lowercase().as_bytes(),
        expected.as_bytes(),
    ) {
        return Err(TriggerRejected::BadSignature);
    }
    Ok(())
}

static UNAUTHENTICATED_TRIGGER_WARNED: AtomicBool = AtomicBool::new(false);

/// Say, once, that triggers are being accepted with no secret to check them against.
///
/// Mirrors the subscription side, which also accepts `private-` channels when no
/// secret is configured — documented as a development mode. The write side deserves
/// the louder message, because here "development mode" means anyone can publish.
pub fn warn_unauthenticated_trigger_once() {
    if !UNAUTHENTICATED_TRIGGER_WARNED.swap(true, Ordering::SeqCst) {
        tracing::warn!(
            "pusher: accepting POST /apps/*/events with NO --pusher-secret configured — \
             anyone who can reach this server can publish into every channel, private \
             ones included. Set the secret before exposing this to a network."
        );
    }
}

/// One event to fan out to every connection, which decides for itself whether it wants it.
#[derive(Clone)]
struct Item {
    channel: String,
    /// The ready-to-send Pusher frame.
    frame: Bytes,
    /// The app it was published for (`None`: no apps configured, or `askr_broadcast()`).
    app: Option<String>,
    /// The socket that caused it, which must not get it back (`toOthers()`).
    except: Option<String>,
    /// For a member event, the presence table's version of the change it reports.
    version: Option<u64>,
    /// For a member event, the instance that announced it.
    node: Option<u64>,
    /// For a member event, the `user_id` it is about.
    user: Option<String>,
}

/// A per-worker registry of live WebSocket connections. The broadcast-ring tailer
/// hands each event only to the connections of its app that are subscribed to its
/// channel, found through an index of who is subscribed to what.
///
/// It used to hand every event to every connection, each filtering for itself. A
/// connection that fell 256 events behind was dropped — so a burst on one app's channel
/// disconnected a quiet client of another app, which had asked for none of it. And it
/// then looked at every connection for every event, under the hub's lock: 90 µs an event
/// with 10,000 connections in a worker, 570 µs with 50,000.
#[derive(Default)]
pub struct PusherHub {
    inner: Mutex<Hub>,
}

#[derive(Default)]
struct Hub {
    next: u64,
    conns: HashMap<u64, Conn>,
    /// App → channel → the connections subscribed to it.
    index: HashMap<Option<String>, HashMap<String, HashSet<u64>>>,
}

struct Conn {
    /// The only sender: removing the connection from the hub ends its task's queue.
    tx: mpsc::Sender<Item>,
    /// `[[pusher.app]]` id, or `None` with a single top-level secret.
    app: Option<String>,
    /// The channels it is in the index under.
    channels: HashSet<String>,
}

impl Hub {
    fn remove(&mut self, id: u64) {
        let Some(c) = self.conns.remove(&id) else {
            return;
        };
        if let Some(chans) = self.index.get_mut(&c.app) {
            for ch in &c.channels {
                if let Some(ids) = chans.get_mut(ch) {
                    ids.remove(&id);
                    if ids.is_empty() {
                        chans.remove(ch);
                    }
                }
            }
            if chans.is_empty() {
                self.index.remove(&c.app);
            }
        }
    }
}

type Subs = std::sync::Arc<Mutex<HashSet<String>>>;

/// Events a connection may fall behind by before it is dropped (and reconnects).
const CONN_QUEUE: usize = 256;

/// A connection's place in the hub, given up when its task ends.
struct Registered {
    hub: std::sync::Arc<PusherHub>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        if let Ok(mut h) = self.hub.inner.lock() {
            h.remove(self.id);
        }
    }
}

impl PusherHub {
    fn register(
        self: &std::sync::Arc<Self>,
        app: Option<String>,
    ) -> (Registered, mpsc::Receiver<Item>) {
        let (tx, rx) = mpsc::channel(CONN_QUEUE);
        let mut h = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        h.next += 1;
        let id = h.next;
        h.conns.insert(
            id,
            Conn {
                tx,
                app,
                channels: HashSet::new(),
            },
        );
        (
            Registered {
                hub: self.clone(),
                id,
            },
            rx,
        )
    }

    /// Bring the index in line with the channels connection `id` is now subscribed to.
    fn subscriptions(&self, id: u64, subs: &HashSet<String>) {
        let mut h = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Hub { conns, index, .. } = &mut *h;
        let Some(c) = conns.get_mut(&id) else {
            return;
        };
        if c.channels == *subs {
            return;
        }
        let chans = index.entry(c.app.clone()).or_default();
        for gone in c.channels.difference(subs) {
            if let Some(ids) = chans.get_mut(gone) {
                ids.remove(&id);
                if ids.is_empty() {
                    chans.remove(gone);
                }
            }
        }
        for new in subs.difference(&c.channels) {
            chans.entry(new.clone()).or_default().insert(id);
        }
        c.channels.clone_from(subs);
    }

    /// Deliver an event to the connections that asked for it.
    pub fn deliver(&self, channel: &str, payload: &[u8]) {
        let (
            frame,
            Origin {
                app,
                except,
                version,
                node,
                user,
            },
        ) = build_event_frame(channel, payload);
        let item = Item {
            channel: channel.to_string(),
            frame,
            app,
            except,
            version,
            node,
            user,
        };
        let mut h = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ids) = h.index.get(&item.app).and_then(|c| c.get(channel)) else {
            return;
        };
        // Full: this client can't keep up with its own channels. Dropping it makes it
        // reconnect and resubscribe, rather than miss events silently.
        let dropped: Vec<u64> = ids
            .iter()
            .filter(|id| match h.conns.get(id) {
                Some(c) => c.tx.try_send(item.clone()).is_err(),
                None => true,
            })
            .copied()
            .collect();
        for id in dropped {
            h.remove(id);
        }
    }

    /// Connections whose task is still running. A draining worker waits for these too:
    /// they are spawned apart from the HTTP connections it counts, and exiting first
    /// would cut them before they had sent their close frame.
    pub fn open(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conns
            .values()
            .filter(|c| !c.tx.is_closed())
            .count()
    }

    /// Drop closed connections (called periodically). A connection leaves the hub when
    /// its task ends; this catches one whose task never got that far.
    pub fn prune(&self) {
        let mut h = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let closed: Vec<u64> = h
            .conns
            .iter()
            .filter(|(_, c)| c.tx.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in closed {
            h.remove(id);
        }
    }
}

static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

/// A new connection: as the presence table knows it, and its Pusher `socket_id`.
fn socket_id() -> (crate::presence::Sock, String) {
    let sock = crate::presence::Sock {
        pid: std::process::id() as i32,
        seq: SOCKET_SEQ.fetch_add(1, Ordering::Relaxed),
    };
    (sock, format!("{}.{}", sock.pid, sock.seq))
}

/// Tell a presence channel's other subscribers, in every worker, that a member came or
/// went: an internal event on the broadcast ring, marked with its app and the socket to
/// leave out, like a trigger's.
/// Put a member event on the ring. `false` when it could not be.
fn announce(
    app: Option<&str>,
    channel: &str,
    event: &str,
    (user, data): (&str, &str),
    except: Option<&str>,
    version: u64,
) -> bool {
    let inner = serde_json::json!({
        "event": event,
        "data": data,
        ORIGIN: {
            "app": app,
            "except": except,
            "v": version,
            "node": crate::presence::node(),
            "user": user,
        },
    })
    .to_string();
    let ok = crate::broadcast::publish(channel.as_bytes(), inner.as_bytes());
    if !ok {
        tracing::warn!(
            channel,
            event,
            "presence: could not announce on the broadcast ring"
        );
    }
    ok
}

/// `member_removed` for each user who left a channel for good.
fn announce_departed(
    (departed, version): &(Vec<crate::presence::Departed>, u64),
    app_of: impl Fn(u64) -> Option<String>,
) {
    for (tag, channel, id) in departed {
        let data = serde_json::json!({ "user_id": id }).to_string();
        let app = app_of(*tag);
        announce(
            app.as_deref(),
            channel,
            "pusher_internal:member_removed",
            (id, &data),
            None,
            *version,
        );
    }
}

/// Remove the presence entries of workers that are gone, and announce their members'
/// departure. The master calls it now and then.
pub fn sweep_presence(apps: &[PusherApp]) {
    let departed = crate::presence::sweep();
    if departed.0.is_empty() {
        return;
    }
    tracing::info!(
        members = departed.0.len(),
        "presence: removed the members of a worker that exited"
    );
    let apps: Vec<String> = apps.iter().map(|a| a.id.clone()).collect();
    // On a thread of its own: a publish can open a connection to the SQL backend, kept
    // per thread, and the master's main thread forks workers that must not inherit one.
    let announced = std::thread::Builder::new()
        .name("askr-presence".into())
        .spawn(move || {
            announce_departed(&departed, |tag| {
                apps.iter()
                    .find(|a| crate::presence::app_tag(Some(a)) == tag)
                    .cloned()
            })
        })
        .map(|t| t.join());
    if let Err(e) = announced {
        tracing::warn!(error = %e, "presence: could not announce the members that left");
    }
}

/// Ends a connection's presence: every channel it was in, announced to the rest. Runs
/// however the connection's task ends.
struct Departure {
    app: Option<String>,
    sock: crate::presence::Sock,
}

impl Drop for Departure {
    fn drop(&mut self) {
        let departed = crate::presence::leave_all(self.sock);
        let app = self.app.clone();
        announce_departed(&departed, |_| app.clone());
    }
}

/// Build the client frame for a delivered event. If the ring payload is a JSON
/// object with an `event` key (as the HTTP trigger publishes), forward it with
/// the channel injected; otherwise wrap the raw payload as a `message` event
/// (so `askr_broadcast()` also reaches Pusher clients).
///
/// Also returns what a trigger or a member event records next to the event (under
/// [`ORIGIN`]), which never reaches a client.
fn build_event_frame(channel: &str, payload: &[u8]) -> (Bytes, Origin) {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) {
        if let Some(event) = v.get("event").and_then(|e| e.as_str()) {
            let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);
            let out = serde_json::json!({"event": event, "channel": channel, "data": data});
            let origin = v.get(ORIGIN);
            let field = |name: &str| {
                origin
                    .and_then(|o| o.get(name))
                    .and_then(|x| x.as_str())
                    .map(String::from)
            };
            let number = |name: &str| origin.and_then(|o| o.get(name)).and_then(|v| v.as_u64());
            return (
                Bytes::from(out.to_string()),
                Origin {
                    app: field("app"),
                    except: field("except"),
                    version: number("v"),
                    node: number("node"),
                    user: field("user"),
                },
            );
        }
    }
    let out = serde_json::json!({
        "event": "message",
        "channel": channel,
        "data": String::from_utf8_lossy(payload),
    });
    (Bytes::from(out.to_string()), Origin::default())
}

/// The bookkeeping recorded next to an event on the ring.
#[derive(Debug, Default, PartialEq, Eq)]
struct Origin {
    /// The app it was published for (`None`: no apps configured, or `askr_broadcast()`).
    app: Option<String>,
    /// The socket that caused it, which must not get it back.
    except: Option<String>,
    /// A member event's presence-table version.
    version: Option<u64>,
    /// A member event's instance.
    node: Option<u64>,
    /// A member event's `user_id`.
    user: Option<String>,
}

/// What the SSE endpoint (`/askr/events`) may send for a broadcast-ring payload.
///
/// `askr_broadcast()` payloads are SSE's own and go out as they are. A Pusher trigger's
/// event that belongs to a `[[pusher.app]]` is held back: SSE has no notion of apps, so
/// it would hand one app's events to a subscriber of the same channel name in another.
/// Otherwise it goes out as it always did, `{"event", "data"}`, without the bookkeeping
/// the trigger recorded next to it. (`private-` and `presence-` channels need no check
/// here: SSE refuses to subscribe to them at all — see `sse_response`.)
pub fn for_sse(payload: &[u8]) -> Option<Vec<u8>> {
    // Cheap first: the marker is a literal key in what `trigger` wrote.
    if !payload
        .windows(ORIGIN.len())
        .any(|w| w == ORIGIN.as_bytes())
    {
        return Some(payload.to_vec());
    }
    let Ok(serde_json::Value::Object(mut v)) = serde_json::from_slice(payload) else {
        return Some(payload.to_vec());
    };
    let Some(origin) = v.remove(ORIGIN) else {
        return Some(payload.to_vec());
    };
    if origin.get("app").is_some_and(|a| !a.is_null()) {
        return None;
    }
    serde_json::to_vec(&v).ok()
}

/// Handle one upgraded WebSocket connection: Pusher handshake + subscribe /
/// unsubscribe / ping, and fan out matching broadcast events.
///
/// `app` is the app the path's key named, or `None` when no apps are configured.
/// `unknown_key` is set instead when apps are configured and the key names none of them:
/// the client then gets Pusher's error 4001, which tells pusher-js not to reconnect.
pub async fn serve(
    fut: UpgradeFut,
    hub: std::sync::Arc<PusherHub>,
    secret: Option<String>,
    app: Option<String>,
    unknown_key: bool,
    mut drain: tokio::sync::watch::Receiver<bool>,
) {
    let Ok(mut ws) = fut.await else {
        return;
    };
    // On the socket itself: the collector wraps a socket that already knows its limit.
    ws.set_max_message_size(MAX_CLIENT_MESSAGE_BYTES);
    if unknown_key {
        let err = r#"{"event":"pusher:error","data":{"code":4001,"message":"App key not in this cluster"}}"#;
        let _ = ws
            .write_frame(Frame::text(Payload::Owned(err.as_bytes().to_vec())))
            .await;
        let _ = ws.write_frame(Frame::close(4001, b"unknown app key")).await;
        return;
    }
    let mut ws = FragmentCollector::new(ws);
    let subs: Subs = Default::default();
    let (registered, mut rx) = hub.register(app.clone());
    let (sock, sid) = socket_id();
    let seen = std::cell::RefCell::new(std::collections::HashMap::new());
    let _departure = Departure {
        app: app.clone(),
        sock,
    };

    let est = format!(
        r#"{{"event":"pusher:connection_established","data":"{{\"socket_id\":\"{sid}\",\"activity_timeout\":120}}"}}"#,
    );
    if ws
        .write_frame(Frame::text(Payload::Owned(est.into_bytes())))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            biased;
            // The worker is draining (reload, recycle, stop): say so, so pusher-js and
            // Echo reconnect at once — to a worker that is staying — instead of finding
            // the connection cut when this process exits.
            () = draining(&mut drain) => {
                let _ = ws.write_frame(Frame::close(1001, b"going away")).await;
                break;
            }
            item = rx.recv() => {
                // Checked again here: an event queued just before an unsubscribe.
                let subscribed = item.as_ref().is_some_and(|i| {
                    subs.lock().map(|s| s.contains(i.channel.as_str())).unwrap_or(false)
                });
                match item {
                    // A member event its snapshot already holds, one older than what it
                    // already told of that member, or another instance's.
                    Some(item) if stale_member_event(&item, &seen) => {}
                    Some(item)
                        if subscribed
                            && item.app == app
                            && item.except.as_deref() != Some(sid.as_str()) =>
                    {
                        if ws.write_frame(Frame::text(Payload::Owned(item.frame.to_vec()))).await.is_err() {
                            break;
                        }
                    }
                    Some(_) => {} // another channel, another app, or the sender itself
                    None => break,
                }
            }
            frame = ws.read_frame() => {
                let Ok(frame) = frame else { break };
                match frame.opcode {
                    OpCode::Close => break,
                    OpCode::Text | OpCode::Binary => {
                        let reply = {
                            let mut subs = subs.lock().unwrap_or_else(|e| e.into_inner());
                            let me = Me { sock, id: &sid, app: app.as_deref(), seen: &seen };
                            let reply = handle_client_message(&frame.payload, &mut subs, &me, secret.as_deref());
                            hub.subscriptions(registered.id, &subs);
                            reply
                        };
                        if let Some(reply) = reply {
                            if ws.write_frame(Frame::text(Payload::Owned(reply.into_bytes()))).await.is_err() {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Resolves once the worker has started draining (at once, if it already has).
async fn draining(drain: &mut tokio::sync::watch::Receiver<bool>) {
    if drain.wait_for(|d| *d).await.is_err() {
        // The sender lives as long as the worker; gone means it is exiting.
    }
}

/// The connection a client message came in on.
struct Me<'a> {
    sock: crate::presence::Sock,
    /// Its Pusher `socket_id`.
    id: &'a str,
    /// Its `[[pusher.app]]`, if apps are configured.
    app: Option<&'a str>,
    /// Per presence channel, what this connection knows of its members.
    seen: &'a Seen,
}

/// Per presence channel: the table version its snapshot was taken at, and for each
/// member the version of the last event about them that it sent.
type Seen = std::cell::RefCell<HashMap<String, (u64, HashMap<String, u64>)>>;

/// A member event this connection must not send: another instance's (its members are
/// its own), one its snapshot already holds (announcing a member listed there would say
/// they just arrived), or one older than the last it sent about the member — events
/// from two workers can reach the ring in the other order than their changes, and a
/// `member_removed` that arrives after the `member_added` that followed it would drop a
/// user who is there. Remembers the ones it lets through.
fn stale_member_event(item: &Item, seen: &Seen) -> bool {
    let Some(v) = item.version else {
        return false;
    };
    if item.node.is_some_and(|n| n != crate::presence::node()) {
        return true;
    }
    let mut seen = seen.borrow_mut();
    let Some((snapshot, users)) = seen.get_mut(&item.channel) else {
        return false;
    };
    if v <= *snapshot {
        return true;
    }
    let Some(user) = &item.user else {
        return false;
    };
    if users.get(user).is_some_and(|last| v <= *last) {
        return true;
    }
    users.insert(user.clone(), v);
    false
}

/// Parse a client message and update subscriptions. Returns an optional reply.
/// `secret` (when set) enforces auth on `private-`/`presence-` channels.
fn handle_client_message(
    payload: &[u8],
    subs: &mut HashSet<String>,
    me: &Me<'_>,
    secret: Option<&str>,
) -> Option<String> {
    let socket_id = me.id;
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    match v.get("event").and_then(|e| e.as_str())? {
        "pusher:ping" => Some(r#"{"event":"pusher:pong","data":"{}"}"#.to_string()),
        "pusher:subscribe" => {
            let data = v.get("data");
            let channel = data
                .and_then(|d| d.get("channel"))
                .and_then(|c| c.as_str())?
                .to_string();

            // Bounds first, before any work is done on the name.
            if channel.len() > MAX_CHANNEL_NAME {
                return Some(subscription_error(&channel, "channel name too long"));
            }
            if subs.len() >= MAX_SUBSCRIPTIONS && !subs.contains(&channel) {
                return Some(subscription_error(&channel, "too many subscriptions"));
            }

            // Authenticate private/presence channels against the app secret.
            let needs_auth = channel.starts_with("private-") || channel.starts_with("presence-");
            if needs_auth {
                if let Some(secret) = secret {
                    let auth = data.and_then(|d| d.get("auth")).and_then(|a| a.as_str());
                    let channel_data = data
                        .and_then(|d| d.get("channel_data"))
                        .and_then(|c| c.as_str());
                    let ok = auth.is_some_and(|a| {
                        verify_subscription(secret, socket_id, &channel, channel_data, a)
                    });
                    if !ok {
                        return Some(subscription_error(&channel, "auth signature mismatch"));
                    }
                }
                // No secret configured → accept (dev; documented).
            }

            let data = if channel.starts_with("presence-") {
                let member = data
                    .and_then(|d| d.get("channel_data"))
                    .and_then(|c| c.as_str());
                match presence_join(&channel, member, subs, me) {
                    Ok(presence) => presence,
                    Err(e) => return Some(subscription_error(&channel, &e)),
                }
            } else {
                subs.insert(channel.clone());
                "{}".to_string()
            };
            Some(
                serde_json::json!({
                    "event": "pusher_internal:subscription_succeeded",
                    "channel": channel,
                    "data": data,
                })
                .to_string(),
            )
        }
        "pusher:unsubscribe" => {
            if let Some(channel) = v
                .get("data")
                .and_then(|d| d.get("channel"))
                .and_then(|c| c.as_str())
            {
                if subs.remove(channel) && channel.starts_with("presence-") {
                    let tag = crate::presence::app_tag(me.app);
                    if let Some((id, version)) = crate::presence::leave(tag, channel, me.sock) {
                        let data = serde_json::json!({ "user_id": id }).to_string();
                        announce(
                            me.app,
                            channel,
                            "pusher_internal:member_removed",
                            (&id, &data),
                            None,
                            version,
                        );
                    }
                    me.seen.borrow_mut().remove(channel);
                }
            }
            None
        }
        _ => None,
    }
}

/// Join a presence channel as the member its `channel_data` names. Returns the
/// `subscription_succeeded` data — everyone there, this user included — and tells the
/// others when this is the user's first connection to it.
fn presence_join(
    channel: &str,
    channel_data: Option<&str>,
    subs: &mut HashSet<String>,
    me: &Me<'_>,
) -> Result<String, String> {
    let member = crate::presence::member_from(channel_data)?;
    if channel.len() > crate::broadcast::CHAN_MAX {
        return Err(format!(
            "presence channel names are limited to {} bytes",
            crate::broadcast::CHAN_MAX
        ));
    }
    // Subscribed before the snapshot: a member who joins in between is then announced
    // to this socket too, rather than missed. Announced twice at worst, which pusher-js
    // takes in its stride.
    let fresh = subs.insert(channel.to_string());
    let tag = crate::presence::app_tag(me.app);
    match crate::presence::join(tag, channel, me.sock, &member) {
        Ok(joined) => {
            // A member the others can't be told of is not one: out again, and refused.
            if joined.first
                && !announce(
                    me.app,
                    channel,
                    "pusher_internal:member_added",
                    (&member.id, &member.added_data()),
                    Some(me.id),
                    joined.version,
                )
            {
                crate::presence::leave(tag, channel, me.sock);
                if fresh {
                    subs.remove(channel);
                }
                return Err("the member could not be announced (user_info too large?)".into());
            }
            me.seen
                .borrow_mut()
                .insert(channel.to_string(), (joined.version, HashMap::new()));
            Ok(joined.presence)
        }
        Err(e) => {
            if fresh {
                subs.remove(channel);
            }
            Err(e.to_string())
        }
    }
}

/// A `pusher_internal:subscription_error` frame. The channel name is JSON-escaped:
/// it came from the client, and the old inline format string interpolated it raw.
fn subscription_error(channel: &str, error: &str) -> String {
    serde_json::json!({
        "event": "pusher_internal:subscription_error",
        "channel": channel,
        "data": {"type": "AuthError", "status": 401, "error": error},
    })
    .to_string()
}

/// Why a verified trigger could not be published.
#[derive(Debug, PartialEq, Eq)]
pub enum PublishFailed {
    /// A channel name or the event is larger than the broadcast ring holds.
    TooLarge,
    /// The ring is not there to publish into.
    Unavailable,
}

/// Handle `POST /apps/{app_id}/events` — the Pusher HTTP trigger API. Parses
/// `{name, channel|channels, data, socket_id}` and publishes into the broadcast ring,
/// which the WS tailer fans out, marked with the `app` it belongs to and the socket to
/// leave out. Returns the JSON body for the 200 response.
///
/// An event the ring cannot hold is an error, not a 200: the application then sees its
/// broadcast fail rather than believing it was delivered.
pub fn trigger(body: &[u8], app: Option<&str>) -> Result<String, PublishFailed> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Ok("{}".to_string());
    };
    let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("message");
    let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);

    let mut channels: Vec<String> = Vec::new();
    if let Some(c) = v.get("channel").and_then(|c| c.as_str()) {
        channels.push(c.to_string());
    }
    if let Some(arr) = v.get("channels").and_then(|c| c.as_array()) {
        channels.extend(arr.iter().filter_map(|c| c.as_str().map(String::from)));
    }

    let except = v.get("socket_id").and_then(|s| s.as_str());
    // Publish the inner Pusher payload; build_event_frame injects the channel.
    let inner = serde_json::json!({
        "event": name,
        "data": data,
        ORIGIN: {"app": app, "except": except},
    })
    .to_string();
    for ch in &channels {
        if !crate::broadcast::publish(ch.as_bytes(), inner.as_bytes()) {
            // The shared-memory ring refuses what doesn't fit its slots; the SQL backend
            // has no such limit, so its refusals are outages.
            #[cfg(feature = "sql-backend")]
            let ring = !crate::broadcast_sql::enabled();
            #[cfg(not(feature = "sql-backend"))]
            let ring = true;
            let too_large = ch.len() > crate::broadcast::CHAN_MAX
                || inner.len() > crate::broadcast::PAYLOAD_MAX;
            return Err(if ring && too_large {
                PublishFailed::TooLarge
            } else {
                PublishFailed::Unavailable
            });
        }
    }
    Ok("{}".to_string())
}

/// Is this a `POST /apps/{id}/events` trigger request?
pub fn is_trigger(path: &str) -> bool {
    path.starts_with("/apps/") && path.ends_with("/events")
}

/// Is this a `/app/{key}` WebSocket request?
pub fn is_ws_path(path: &str) -> bool {
    path.starts_with("/app/")
}

#[cfg(test)]
mod tests {

    #[test]
    #[ignore]
    fn bench_deliver() {
        for n in [1_000usize, 10_000, 50_000] {
            let hub = std::sync::Arc::new(PusherHub::default());
            let mut rxs = Vec::new();
            for i in 0..n {
                let (reg, rx) = hub.register(Some("app".into()));
                let subs: HashSet<String> = [format!("private-orders.{}", i % 1000)].into();
                hub.subscriptions(reg.id, &subs);
                rxs.push((reg, rx));
            }
            let payload =
                br#"{"event":"OrderShipped","data":{"id":1},"_askr_pusher":{"app":"app"}}"#;
            let t = std::time::Instant::now();
            let k = 200;
            for e in 0..k {
                hub.deliver(&format!("private-orders.{}", e % 1000), payload);
            }
            let el = t.elapsed();
            let got: usize = rxs
                .iter_mut()
                .map(|(_, r)| {
                    let mut c = 0;
                    while r.try_recv().is_ok() {
                        c += 1;
                    }
                    c
                })
                .sum();
            eprintln!(
                "{n} conns: {:.1} us per event, {got} delivered",
                el.as_secs_f64() * 1e6 / k as f64
            );
        }
    }

    use super::*;
    use std::collections::HashSet;

    fn me(id: &str) -> Me<'_> {
        Me {
            sock: crate::presence::Sock { pid: 1, seq: 1 },
            id,
            app: None,
            seen: Box::leak(Box::default()),
        }
    }

    /// A published HMAC-SHA256 vector. The round-trip test below signs and verifies
    /// with the same code, so it would still pass if a dependency bump changed what
    /// we compute — this one wouldn't. Pusher clients reject a wrong signature, and a
    /// silently different one looks like an auth bug in the app.
    #[test]
    fn hmac_sha256_matches_the_known_vector() {
        assert_eq!(
            sign("key", "The quick brown fox jumps over the lazy dog"),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn subscription_signature_roundtrip() {
        let (secret, sid, chan) = ("appsecret", "1234.5678", "private-orders");
        let good = format!("appkey:{}", sign(secret, &format!("{sid}:{chan}")));
        assert!(verify_subscription(secret, sid, chan, None, &good));
        // wrong secret / wrong socket / tampered signature all fail
        assert!(!verify_subscription("other", sid, chan, None, &good));
        assert!(!verify_subscription(secret, "9.9", chan, None, &good));
        assert!(!verify_subscription(
            secret,
            sid,
            chan,
            None,
            "appkey:deadbeef"
        ));
        // presence includes channel_data in the signed string
        let cd = r#"{"user_id":7}"#;
        let pres = format!("appkey:{}", sign(secret, &format!("{sid}:presence-x:{cd}")));
        assert!(verify_subscription(
            secret,
            sid,
            "presence-x",
            Some(cd),
            &pres
        ));
        assert!(!verify_subscription(secret, sid, "presence-x", None, &pres));
    }

    /// Pusher's worked example from the HTTP API documentation — a published vector,
    /// so this catches the string-to-sign being assembled wrong, not just our code
    /// agreeing with itself. Laravel's broadcaster produces exactly this shape.
    const V_SECRET: &str = "7ad3773142a6692b25b8";
    const V_PATH: &str = "/apps/3/events";
    const V_QUERY: &str =
        "auth_key=278d425bdf160c739803&auth_timestamp=1353088179&auth_version=1.0\
&body_md5=ec365a775a4cd0599faeb73354201b6f\
&auth_signature=da454824c97ba181a32ccc17a72625ba02771f50b50e1e7430e47a1f3f457e6c";
    const V_BODY: &[u8] =
        br#"{"name":"foo","channels":["project-3"],"data":"{\"some\":\"data\"}"}"#;
    const V_NOW: u64 = 1353088179;

    #[test]
    fn a_trigger_signed_the_way_pusher_documents_it_verifies() {
        assert_eq!(
            verify_trigger(V_SECRET, None, V_PATH, Some(V_QUERY), V_BODY, V_NOW),
            Ok(())
        );
        // Parameter order in the query must not matter: it is sorted before signing.
        let shuffled = "body_md5=ec365a775a4cd0599faeb73354201b6f&auth_version=1.0\
&auth_signature=da454824c97ba181a32ccc17a72625ba02771f50b50e1e7430e47a1f3f457e6c\
&auth_key=278d425bdf160c739803&auth_timestamp=1353088179";
        assert_eq!(
            verify_trigger(V_SECRET, None, V_PATH, Some(shuffled), V_BODY, V_NOW),
            Ok(())
        );
        // Ten minutes of skew is allowed either way.
        assert_eq!(
            verify_trigger(V_SECRET, None, V_PATH, Some(V_QUERY), V_BODY, V_NOW + 599),
            Ok(())
        );
    }

    /// Every way a forged or replayed trigger can be wrong, refused for the right
    /// reason — the reason is what an operator sees in the 401 body.
    #[test]
    fn a_forged_or_replayed_trigger_is_refused() {
        use TriggerRejected::*;
        let v = |q: Option<&str>, body: &[u8], now: u64| {
            verify_trigger(V_SECRET, None, V_PATH, q, body, now)
        };

        // The attack this closes: no auth at all.
        assert_eq!(v(None, V_BODY, V_NOW), Err(MissingAuth));
        assert_eq!(v(Some("auth_key=x"), V_BODY, V_NOW), Err(MissingAuth));

        // A captured signature replayed over a different body.
        assert_eq!(
            v(
                Some(V_QUERY),
                br#"{"name":"foo","channels":["private-admin"],"data":"x"}"#,
                V_NOW
            ),
            Err(BodyMismatch)
        );
        // …or replayed later than the window allows.
        assert_eq!(v(Some(V_QUERY), V_BODY, V_NOW + 601), Err(StaleTimestamp));
        assert_eq!(v(Some(V_QUERY), V_BODY, V_NOW - 601), Err(StaleTimestamp));

        // Wrong secret, wrong path, tampered signature.
        assert_eq!(
            verify_trigger("other-secret", None, V_PATH, Some(V_QUERY), V_BODY, V_NOW),
            Err(BadSignature)
        );
        assert_eq!(
            verify_trigger(
                V_SECRET,
                None,
                "/apps/4/events",
                Some(V_QUERY),
                V_BODY,
                V_NOW
            ),
            Err(BadSignature)
        );
        let tampered = V_QUERY.replace("da454824", "00000000");
        assert_eq!(v(Some(&tampered), V_BODY, V_NOW), Err(BadSignature));
    }

    #[test]
    fn private_channel_requires_valid_auth_when_secret_set() {
        let mut subs = HashSet::new();
        let sid = "1.1";
        let secret = Some("s3cr3t");
        // No auth token → rejected, not subscribed.
        let msg = br#"{"event":"pusher:subscribe","data":{"channel":"private-x"}}"#;
        let reply = handle_client_message(msg, &mut subs, &me(sid), secret).unwrap();
        assert!(reply.contains("subscription_error"));
        assert!(!subs.contains("private-x"));
        // Correct auth → subscribed.
        let good = format!("k:{}", sign("s3cr3t", &format!("{sid}:private-x")));
        let msg = format!(
            r#"{{"event":"pusher:subscribe","data":{{"channel":"private-x","auth":"{good}"}}}}"#
        );
        let reply = handle_client_message(msg.as_bytes(), &mut subs, &me(sid), secret).unwrap();
        assert!(reply.contains("subscription_succeeded"));
        assert!(subs.contains("private-x"));
    }

    /// One socket could hold an unbounded set of channel names, each a `String` kept
    /// until it closed. The cap is generous for Echo and fatal for a loop.
    #[test]
    fn a_connection_cannot_subscribe_without_bound() {
        let mut subs = HashSet::new();
        for i in 0..MAX_SUBSCRIPTIONS {
            let msg = format!(r#"{{"event":"pusher:subscribe","data":{{"channel":"c{i}"}}}}"#);
            let reply = handle_client_message(msg.as_bytes(), &mut subs, &me("1.1"), None).unwrap();
            assert!(reply.contains("subscription_succeeded"), "#{i}: {reply}");
        }
        assert_eq!(subs.len(), MAX_SUBSCRIPTIONS);

        let one_more = br#"{"event":"pusher:subscribe","data":{"channel":"overflow"}}"#;
        let reply = handle_client_message(one_more, &mut subs, &me("1.1"), None).unwrap();
        assert!(reply.contains("too many subscriptions"), "{reply}");
        assert!(!subs.contains("overflow"));

        // Re-subscribing to a channel already held is not a new subscription.
        let again = br#"{"event":"pusher:subscribe","data":{"channel":"c0"}}"#;
        let reply = handle_client_message(again, &mut subs, &me("1.1"), None).unwrap();
        assert!(reply.contains("subscription_succeeded"), "{reply}");

        let long = format!(
            r#"{{"event":"pusher:subscribe","data":{{"channel":"{}"}}}}"#,
            "x".repeat(MAX_CHANNEL_NAME + 1)
        );
        let mut fresh = HashSet::new();
        let reply = handle_client_message(long.as_bytes(), &mut fresh, &me("1.1"), None).unwrap();
        assert!(reply.contains("channel name too long"), "{reply}");
        assert!(fresh.is_empty());
    }

    /// The error frame used to interpolate the client's channel name into a JSON
    /// string with `format!`. A quote in the name produced a frame that was not JSON.
    #[test]
    fn a_subscription_error_is_valid_json_whatever_the_channel_is_called() {
        let frame = subscription_error(r#"evil"chan"#, "nope");
        let v: serde_json::Value = serde_json::from_str(&frame).expect("must parse");
        assert_eq!(v["channel"], r#"evil"chan"#);
        assert_eq!(v["data"]["error"], "nope");
    }

    #[test]
    fn public_channel_needs_no_auth() {
        let mut subs = HashSet::new();
        let msg = br#"{"event":"pusher:subscribe","data":{"channel":"orders"}}"#;
        let reply = handle_client_message(msg, &mut subs, &me("1.1"), Some("s")).unwrap();
        assert!(reply.contains("subscription_succeeded"));
        assert!(subs.contains("orders"));
    }

    fn apps() -> Vec<PusherApp> {
        vec![
            PusherApp {
                id: "3".into(),
                key: "278d425bdf160c739803".into(),
                secret: V_SECRET.into(),
            },
            PusherApp {
                id: "shop".into(),
                key: "shop-key".into(),
                secret: "shop-secret".into(),
            },
        ]
    }

    #[test]
    fn requests_find_their_app_by_key_and_by_id() {
        let apps = apps();
        assert_eq!(app_by_key(&apps, "/app/shop-key").unwrap().id, "shop");
        assert_eq!(
            app_by_key(&apps, "/app/shop-key?protocol=7&client=js")
                .unwrap()
                .id,
            "shop"
        );
        assert!(app_by_key(&apps, "/app/nope").is_none());
        assert_eq!(
            app_by_id(&apps, "/apps/shop/events").unwrap().key,
            "shop-key"
        );
        assert!(app_by_id(&apps, "/apps/nope/events").is_none());
        assert!(app_by_id(&apps, "/apps/shop/channels").is_none());
    }

    /// The published vector signs with key `278d425bdf160c739803`: right signature, right
    /// key. The same signature presented to an app with another key is refused.
    #[test]
    fn a_trigger_must_carry_its_own_apps_key() {
        assert_eq!(
            verify_trigger(
                V_SECRET,
                Some("278d425bdf160c739803"),
                V_PATH,
                Some(V_QUERY),
                V_BODY,
                V_NOW
            ),
            Ok(())
        );
        assert_eq!(
            verify_trigger(
                V_SECRET,
                Some("shop-key"),
                V_PATH,
                Some(V_QUERY),
                V_BODY,
                V_NOW
            ),
            Err(TriggerRejected::WrongKey)
        );
    }

    /// What a trigger records beside the event — its app, the socket to leave out — is
    /// for the fan-out to read, never for a client to see.
    #[test]
    fn a_triggers_bookkeeping_never_reaches_the_client() {
        let payload = serde_json::json!({
            "event": "ping",
            "data": "{\"n\":1}",
            ORIGIN: {"app": "shop", "except": "1.2", "v": 7},
        })
        .to_string();
        let (frame, origin) = build_event_frame("demo", payload.as_bytes());
        let frame: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(
            frame,
            serde_json::json!({"event": "ping", "channel": "demo", "data": "{\"n\":1}"})
        );
        assert_eq!(
            origin,
            Origin {
                app: Some("shop".into()),
                except: Some("1.2".into()),
                version: Some(7),
                node: None,
                user: None,
            }
        );

        // An askr_broadcast() payload belongs to no app.
        let (_, origin) = build_event_frame("demo", br#"{"event":"x","data":1}"#);
        assert_eq!(origin, Origin::default());
    }

    /// SSE knows no apps: it gets `askr_broadcast()` payloads as they are, and a
    /// trigger's event only when it belongs to no app — in the shape it always had.
    #[test]
    fn sse_gets_pusher_events_only_without_apps_and_without_bookkeeping() {
        let trig = |app: Option<&str>| {
            serde_json::json!({"event": "e", "data": "d", ORIGIN: {"app": app, "except": "1.2"}})
                .to_string()
        };
        let own = br#"{"event":"x","data":1}"#;
        assert_eq!(for_sse(own).unwrap(), own.to_vec());
        assert_eq!(for_sse(b"plain text").unwrap(), b"plain text".to_vec());

        let out = for_sse(trig(None).as_bytes()).unwrap();
        let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out, serde_json::json!({"event": "e", "data": "d"}));

        assert!(for_sse(trig(Some("shop")).as_bytes()).is_none());
    }

    /// A burst on one app's channel must not fill — and disconnect — a quiet client of
    /// another app that happens to use the same channel name.
    #[test]
    fn a_burst_in_one_app_does_not_disconnect_another_apps_client() {
        let hub = std::sync::Arc::new(PusherHub::default());
        let join = |app: &str, channel: &str| {
            let (reg, rx) = hub.register(Some(app.into()));
            hub.subscriptions(reg.id, &[channel.to_string()].into());
            (reg, rx)
        };
        let (busy_reg, mut busy) = join("a", "demo");
        let quiet = join("b", "demo");
        let unsubscribed = join("a", "other");

        let event = serde_json::json!({
            "event": "e", "data": "d", ORIGIN: {"app": "a"}
        })
        .to_string();
        for _ in 0..CONN_QUEUE * 2 {
            hub.deliver("demo", event.as_bytes());
        }

        let h = hub.inner.lock().unwrap();
        assert_eq!(
            h.conns.len(),
            2,
            "only the client that fell behind on its own channel goes"
        );
        assert!(h.conns.values().any(|c| c.app.as_deref() == Some("b")));
        assert!(
            !h.index[&Some("a".to_string())].contains_key("demo"),
            "and it leaves the index"
        );
        drop(h);
        assert!(
            busy.try_recv().is_ok(),
            "the subscribed client of app a got the events"
        );
        // Its queue ends once what was queued is read: its task stops, and the client
        // reconnects.
        while busy.try_recv().is_ok() {}
        assert!(matches!(
            busy.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        drop((busy_reg, quiet, unsubscribed));
        assert!(hub.inner.lock().unwrap().conns.is_empty());
        assert!(hub.inner.lock().unwrap().index.is_empty());
    }

    /// The index follows a connection's subscriptions: an event reaches it only while it
    /// is subscribed, and a connection that goes leaves nothing behind.
    #[test]
    fn the_index_follows_subscribe_and_unsubscribe() {
        let hub = std::sync::Arc::new(PusherHub::default());
        let (reg, mut rx) = hub.register(None);
        let event = br#"{"event":"e","data":"d"}"#;
        hub.deliver("orders", event);
        assert!(rx.try_recv().is_err(), "not subscribed yet");

        hub.subscriptions(reg.id, &["orders".to_string(), "chat".to_string()].into());
        hub.deliver("orders", event);
        hub.deliver("chat", event);
        assert_eq!(rx.try_recv().unwrap().channel, "orders");
        assert_eq!(rx.try_recv().unwrap().channel, "chat");

        hub.subscriptions(reg.id, &["chat".to_string()].into());
        hub.deliver("orders", event);
        assert!(rx.try_recv().is_err(), "unsubscribed from orders");
        assert_eq!(hub.inner.lock().unwrap().index[&None].len(), 1);

        assert_eq!(hub.open(), 1);
        drop(reg);
        assert_eq!(hub.open(), 0);
        assert!(hub.inner.lock().unwrap().index.is_empty());
    }

    fn member_item(channel: &str, version: u64, node: u64, user: &str) -> Item {
        Item {
            channel: channel.into(),
            frame: Bytes::new(),
            app: None,
            except: None,
            version: Some(version),
            node: Some(node),
            user: Some(user.into()),
        }
    }

    /// Member events of this instance are sent once each, newest last: not those the
    /// snapshot holds, not one that arrives after a newer one about the same user, and
    /// never another instance's.
    #[test]
    fn member_events_are_sent_in_their_order_and_only_this_instances() {
        crate::presence::init();
        let here = crate::presence::node();
        assert_ne!(here, 0);
        let seen: Seen = Default::default();
        seen.borrow_mut()
            .insert("presence-room".into(), (10, HashMap::new()));
        // Held by the snapshot.
        assert!(stale_member_event(
            &member_item("presence-room", 9, here, "u"),
            &seen
        ));
        // Ada leaves (11) and is back (12) from another worker, and 12 arrives first:
        // 11 is passed by, so Ada stays listed.
        assert!(!stale_member_event(
            &member_item("presence-room", 12, here, "ada"),
            &seen
        ));
        assert!(stale_member_event(
            &member_item("presence-room", 11, here, "ada"),
            &seen
        ));
        // Another user's older event is theirs to have.
        assert!(!stale_member_event(
            &member_item("presence-room", 11, here, "bo"),
            &seen
        ));
        // Another instance's: its members are its own.
        assert!(stale_member_event(
            &member_item("presence-room", 13, here ^ 1, "cy"),
            &seen
        ));
        // Not a member event at all.
        let plain = Item {
            version: None,
            node: None,
            user: None,
            ..member_item("presence-room", 0, 0, "")
        };
        assert!(!stale_member_event(&plain, &seen));
    }
}
