//! Reverse proxy to an HTTP upstream: `upstream = "127.0.0.1:8000"` on a `[[site]]` (or
//! `[server]`).
//!
//! Made for applications that are their own HTTP server — Laravel Rust first among them
//! — so that Askr can stand in front of one the way it stands in front of PHP: TLS,
//! HTTP/2 and 3, static files from the docroot, compression, redirects and rate limits on
//! the Askr side, and everything else forwarded.
//!
//! What it does that a bare `proxy_pass` does not:
//!
//! - **Keep-alive to the upstream.** One pooled HTTP/1.1 client per worker process.
//!   (nginx speaks HTTP/1.0 to an upstream unless told otherwise, and opens a connection
//!   per request.)
//! - **Forwarding headers the application can trust.** `Host` is passed through as the
//!   client sent it, and `X-Forwarded-For`/`-Proto`/`-Host` are *set*, not appended to:
//!   whatever a client claimed is dropped unless the peer is one of our own
//!   `trusted_proxies`. So the application can trust Askr's address alone and still get
//!   the real client, and even `trust_proxies(["*"])` is safe behind Askr.
//! - **No gap during an upstream restart.** A connection the upstream refuses carried
//!   nothing, so it is retried — on the next target, then with backoff — for up to
//!   `upstream_retry` seconds, for every method. An application that stops accepting on
//!   SIGTERM and is restarted by its supervisor is then a pause, not a burst of 502s.
//!   A request body up to 64 KiB is read in full first so that it can be sent again;
//!   a larger one streams once a connection is open, never held in memory whole.
//! - **Streaming responses stream.** Server-sent events and other bodies without a known
//!   length are passed through frame by frame, never buffered, never compressed.
//! - **Compression** of a response of known length that the application did not
//!   compress itself: a small one in one piece, a larger one as it streams, so neither
//!   its first byte nor the worker's other connections wait for all of it.

use std::error::Error as StdError;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

use super::{full, peer_is_trusted, text, Cidr, ResBody};

type HttpClient = Client<HttpConnector, Full<Bytes>>;

/// Response bodies up to this size are compressed in one piece, which takes a
/// millisecond or two; larger ones as they stream, a slice at a time. Not lower: an
/// encoder that streams holds its state (1.5 MB for brotli) until the body is done,
/// where one that compresses whole holds it for the millisecond that takes.
const COMPRESS_WHOLE: u64 = 256 * 1024;

/// The longest pause between two rounds of retries while the upstream refuses.
const BACKOFF_MAX: Duration = Duration::from_millis(500);

/// Defaults for `upstream_timeout` and `upstream_retry`.
pub mod defaults {
    /// Seconds to wait for an upstream's response headers.
    pub const TIMEOUT: u64 = 60;
    /// Seconds to keep retrying an upstream that refuses connections.
    pub const RETRY: u64 = 10;
}

/// Hop-by-hop headers (RFC 9110 §7.6.1): they describe one connection, not the
/// message, and are never forwarded. `Proxy-Connection` is the obsolete spelling some
/// clients still send.
const HOP_BY_HOP: [HeaderName; 8] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

/// Forwarding headers. Each is either rebuilt by Askr or dropped, never passed on as
/// the client wrote it: an application that trusts Askr's address would believe them.
const FORWARDING: [HeaderName; 6] = [
    HeaderName::from_static("forwarded"),
    HeaderName::from_static("x-forwarded-for"),
    HeaderName::from_static("x-forwarded-host"),
    HeaderName::from_static("x-forwarded-port"),
    HeaderName::from_static("x-forwarded-prefix"),
    HeaderName::from_static("x-forwarded-proto"),
];

/// One `upstream`: where to send what the docroot doesn't hold.
pub struct Upstream {
    /// `host:port` authorities, tried in turn. Empty for an application Askr runs.
    targets: Vec<String>,
    /// An application Askr runs itself (`[site.app]`): its name and its slot in the
    /// shared port table, read per request so a deploy's swap reaches every worker.
    managed: Option<(String, usize)>,
    /// Round-robin cursor over `targets`.
    next: AtomicUsize,
    /// Seconds to wait for response headers before answering 504.
    timeout: Duration,
    /// How long to keep retrying while every target refuses the connection.
    retry: Duration,
    /// Built on first use, in the process that serves: a worker forked from the master
    /// starts with an empty pool, never one holding the master's sockets.
    client: OnceLock<HttpClient>,
    /// The pool for requests that can't be sent twice, which keeps an idle connection
    /// for only [`POOL_IDLE_UNSAFE`].
    client_unsafe: OnceLock<HttpClient>,
}

impl std::fmt::Debug for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upstream")
            .field("targets", &self.targets)
            .field("managed", &self.managed)
            .field("timeout", &self.timeout)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl Upstream {
    /// Parse the configured targets. Each is `host:port`, optionally written as
    /// `http://host:port`; `https://` and paths are refused rather than ignored, because
    /// Askr would otherwise send plain HTTP somewhere the operator expected TLS, or drop
    /// a path prefix the application needs.
    /// The ports of its targets, which a worker held to `sandbox_connect` must reach.
    pub fn ports(&self) -> Vec<u16> {
        self.targets
            .iter()
            .filter_map(|t| t.rsplit_once(':')?.1.parse().ok())
            .collect()
    }

    pub fn new(targets: &[String], timeout_secs: u64, retry_secs: u64) -> Result<Self, String> {
        if targets.is_empty() {
            return Err("upstream needs at least one address".into());
        }
        let mut parsed = Vec::with_capacity(targets.len());
        for raw in targets {
            parsed.push(parse_target(raw)?);
        }
        if timeout_secs == 0 {
            return Err("upstream_timeout must be at least 1 second".into());
        }
        Ok(Upstream {
            targets: parsed,
            managed: None,
            next: AtomicUsize::new(0),
            timeout: Duration::from_secs(timeout_secs),
            retry: Duration::from_secs(retry_secs),
            client: OnceLock::new(),
            client_unsafe: OnceLock::new(),
        })
    }

    /// The application in `slot` of the shared port table, which Askr runs and moves
    /// between ports on a deploy.
    pub fn managed(
        name: &str,
        slot: usize,
        timeout_secs: u64,
        retry_secs: u64,
    ) -> Result<Self, String> {
        if timeout_secs == 0 {
            return Err("upstream_timeout must be at least 1 second".into());
        }
        Ok(Upstream {
            targets: Vec::new(),
            managed: Some((name.to_string(), slot)),
            next: AtomicUsize::new(0),
            timeout: Duration::from_secs(timeout_secs),
            retry: Duration::from_secs(retry_secs),
            client: OnceLock::new(),
            client_unsafe: OnceLock::new(),
        })
    }

    /// The upstream sent a response's head. For an application Askr runs, that is how
    /// the master tells a busy server from a hung one.
    fn answered(&self) {
        if let Some((_, slot)) = &self.managed {
            crate::managed::note_answer(*slot);
        }
    }

    /// Where requests go, for `askr why` and the startup log.
    pub fn describe(&self) -> String {
        match &self.managed {
            Some((name, slot)) => match crate::managed::port(*slot) {
                0 => format!("{name} (run by Askr; not serving right now)"),
                port => format!("{name} (run by Askr, on 127.0.0.1:{port})"),
            },
            None => self.targets.join(", "),
        }
    }

    /// The addresses to try now. A managed application has one, or none while it is
    /// starting or restarting.
    fn current(&self) -> std::borrow::Cow<'_, [String]> {
        match &self.managed {
            Some((_, slot)) => match crate::managed::port(*slot) {
                0 => std::borrow::Cow::Owned(Vec::new()),
                port => std::borrow::Cow::Owned(vec![format!("127.0.0.1:{port}")]),
            },
            None => std::borrow::Cow::Borrowed(&self.targets),
        }
    }

    /// The pool for a request: `idempotent` ones may go over any connection the pool
    /// kept, since they are sent again if it turns out to be closed. The others can't
    /// be, so they get one that has been idle no longer than an application is likely
    /// to keep it: one that closes idle connections after a few seconds (gunicorn,
    /// Node, uvicorn) could close it just as the request is written, and the request
    /// would be a 502.
    fn client(&self, idempotent: bool) -> &HttpClient {
        let (cell, idle) = if idempotent {
            (&self.client, POOL_IDLE)
        } else {
            (&self.client_unsafe, POOL_IDLE_UNSAFE)
        };
        cell.get_or_init(|| {
            let mut connector = HttpConnector::new();
            connector.set_nodelay(true);
            connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
            Client::builder(TokioExecutor::new())
                .pool_idle_timeout(idle)
                .build(connector)
        })
    }
}

fn parse_target(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.starts_with("https://") {
        return Err(format!(
            "upstream {raw:?}: https upstreams are not supported — the application should \
             listen on plain HTTP on a private address, and Askr terminates TLS"
        ));
    }
    let s = s.strip_prefix("http://").unwrap_or(s);
    let s = s.strip_suffix('/').unwrap_or(s);
    if s.contains('/') {
        return Err(format!(
            "upstream {raw:?}: give an address (host:port), not a URL with a path"
        ));
    }
    let authority: hyper::http::uri::Authority = s
        .parse()
        .map_err(|_| format!("upstream {raw:?} is not a host:port address"))?;
    if authority.port_u16().is_none() {
        return Err(format!(
            "upstream {raw:?} has no port — write it as host:port, e.g. 127.0.0.1:8000"
        ));
    }
    Ok(authority.as_str().to_string())
}

/// What the request path knows that the proxy needs.
pub(super) struct Ctx<'a> {
    pub peer: SocketAddr,
    /// The authority the client asked for (`Host`, or `:authority` over HTTP/2), with
    /// any port.
    pub authority: &'a str,
    /// Whether the client reached Askr over TLS.
    pub https: bool,
    pub trusted_proxies: &'a [Cidr],
    pub max_body_size: usize,
    pub accept_encoding: &'a str,
    /// The output guard is on: the upstream is asked for an uncompressed body.
    pub guarded: bool,
}

/// Forward one request and return the upstream's response, or the error Askr answers in
/// its place: 413 for a body over `max_body_size`, 502 when no target could be reached
/// (after retrying), 504 when one didn't answer within `upstream_timeout`.
pub(super) async fn forward<B>(req: Request<B>, up: &Upstream, ctx: &Ctx<'_>) -> Response<ResBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let (parts, body) = req.into_parts();

    if let Some(len) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > ctx.max_body_size {
            return text(
                StatusCode::PAYLOAD_TOO_LARGE,
                "askr: request body too large",
            );
        }
    }
    let headers = request_headers(&parts.headers, ctx);
    let path_and_query = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_string();
    let head_request = parts.method == Method::HEAD;

    let body = match start_body(body, &parts.headers, ctx.max_body_size).await {
        Ok(Start::Whole(bytes)) => bytes,
        Ok(Start::Large(body)) => {
            let request = Request::builder()
                .method(parts.method.clone())
                .uri(path_and_query.as_str())
                .version(Version::HTTP_11);
            return streamed(
                request,
                headers,
                body,
                up,
                ctx,
                (head_request, parts.uri.path()),
            )
            .await;
        }
        Err(()) => {
            return text(
                StatusCode::PAYLOAD_TOO_LARGE,
                "askr: request body too large",
            )
        }
    };

    let idempotent = parts.method.is_idempotent();
    let client = up.client(idempotent);
    let deadline = Instant::now() + up.retry;
    let mut backoff = Duration::from_millis(25);
    let mut refused = None;
    let mut resent = false;
    loop {
        // Read afresh on every pass: a managed application can move to another port
        // while this request waits for it.
        let targets = up.current();
        let n = targets.len();
        let first = up.next.fetch_add(1, Ordering::Relaxed);
        for i in 0..n {
            let target = &targets[(first + i) % n];
            let mut builder = Request::builder()
                .method(parts.method.clone())
                .uri(format!("http://{target}{path_and_query}"))
                .version(Version::HTTP_11);
            if let Some(h) = builder.headers_mut() {
                *h = headers.clone();
            }
            let Ok(request) = builder.body(Full::new(body.clone())) else {
                return text(StatusCode::BAD_REQUEST, "askr: request cannot be forwarded");
            };
            match tokio::time::timeout(up.timeout, client.request(request)).await {
                Ok(Ok(resp)) => {
                    up.answered();
                    return response(
                        resp,
                        head_request,
                        ctx.accept_encoding,
                        (ctx.authority, parts.uri.path()),
                    )
                    .await;
                }
                // Nothing was sent: safe to send again, whatever the method.
                Ok(Err(e)) if e.is_connect() => {
                    tracing::debug!(%target, error = %e, "upstream refused the connection");
                    refused = Some((target.clone(), e));
                }
                // A connection the pool kept, to a process that has since died: the
                // request may have been written, but a GET (or any idempotent method)
                // can be sent again — as nginx does by default. Once: a request that
                // itself kills the application must not take down the next one too.
                Ok(Err(e)) if idempotent && !resent => {
                    tracing::debug!(%target, error = %e, "upstream connection failed; sending again");
                    resent = true;
                    refused = Some((target.clone(), e));
                }
                Ok(Err(e)) => {
                    tracing::warn!(%target, error = %e, "upstream request failed");
                    note_error();
                    return text(
                        StatusCode::BAD_GATEWAY,
                        &format!("askr: upstream {target} failed: {}", error_chain(&e)),
                    );
                }
                Err(_) => {
                    tracing::warn!(%target, timeout = ?up.timeout, "upstream timed out");
                    note_error();
                    return text(
                        StatusCode::GATEWAY_TIMEOUT,
                        &format!(
                            "askr: upstream {target} did not answer within {}s",
                            up.timeout.as_secs()
                        ),
                    );
                }
            }
        }
        if Instant::now() + backoff > deadline {
            note_error();
            let Some((target, e)) = refused else {
                // Nothing to try at all: a managed application that is not serving.
                tracing::warn!(upstream = %up.describe(), retry = ?up.retry,
                    "application not serving");
                return text(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &format!("askr: {} is not serving", up.describe()),
                );
            };
            tracing::warn!(%target, error = %e, retry = ?up.retry, "upstream unreachable");
            return text(
                StatusCode::BAD_GATEWAY,
                &format!("askr: upstream {target} unreachable: {}", error_chain(&e)),
            );
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Request bodies up to this size are read whole before they are forwarded, so that a
/// request can be sent again to an application that is restarting. A larger one streams
/// to the application as it arrives: neither held in memory nor waited for.
const BUFFER_BODY: usize = 64 * 1024;

/// A request body, read far enough to know which way it goes.
enum Start<B> {
    Whole(Bytes),
    Large(Upload<B>),
}

/// Read the body whole if it is small; otherwise what has been read so far and the
/// rest, to stream. `Err` for a body over `max`.
async fn start_body<B>(mut body: B, headers: &HeaderMap, max: usize) -> Result<Start<B>, ()>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > BUFFER_BODY) {
        return Ok(Start::Large(Upload::new(Bytes::new(), body, max)));
    }
    let mut read = bytes::BytesMut::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return Err(());
        };
        if let Ok(data) = frame.into_data() {
            read.extend_from_slice(&data);
            if read.len() > max {
                return Err(());
            }
            if read.len() > BUFFER_BODY {
                return Ok(Start::Large(Upload::new(read.freeze(), body, max)));
            }
        }
    }
    Ok(Start::Whole(read.freeze()))
}

/// A request body on its way to the application: what was read before, then the rest as
/// it arrives, refused past `max` bytes. Says when it is all sent.
struct Upload<B> {
    first: Option<Bytes>,
    inner: B,
    sent: usize,
    max: usize,
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

/// The error an [`Upload`] ends with past `max_body_size`, told apart from a client that
/// went away.
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body too large")
    }
}

impl StdError for TooLarge {}

impl<B> Upload<B> {
    fn new(first: Bytes, inner: B, max: usize) -> Self {
        Upload {
            sent: first.len(),
            first: (!first.is_empty()).then_some(first),
            inner,
            max,
            done: None,
        }
    }
}

impl<B> hyper::body::Body for Upload<B>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    type Data = Bytes;
    type Error = Box<dyn StdError + Send + Sync>;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        use std::task::Poll;
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(hyper::body::Frame::data(first))));
        }
        match std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(d) = frame.data_ref() {
                    self.sent += d.len();
                    if self.sent > self.max {
                        return Poll::Ready(Some(Err(Box::new(TooLarge))));
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e.into()))),
            Poll::Ready(None) => {
                if let Some(done) = self.done.take() {
                    let _ = done.send(());
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Forward a request whose body streams. It can't be sent twice, so it goes only once a
/// connection is open: while the application refuses connections (a restart), Askr
/// waits and retries for `upstream_retry` as for any request, on a connection of its own
/// rather than one from the pool, which could turn out to be closed. `upstream_timeout`
/// counts from the end of the body, as it does when the body is read first.
async fn streamed<B>(
    request: hyper::http::request::Builder,
    headers: HeaderMap,
    mut body: Upload<B>,
    up: &Upstream,
    ctx: &Ctx<'_>,
    (head_request, path): (bool, &str),
) -> Response<ResBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let deadline = Instant::now() + up.retry;
    let mut backoff = Duration::from_millis(25);
    let mut refused: Option<(String, std::io::Error)> = None;
    let (target, stream) = 'connect: loop {
        let targets = up.current();
        let n = targets.len();
        let first = up.next.fetch_add(1, Ordering::Relaxed);
        for i in 0..n {
            let target = &targets[(first + i) % n];
            match tokio::time::timeout(
                CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect(target.as_str()),
            )
            .await
            {
                Ok(Ok(s)) => break 'connect (target.clone(), s),
                Ok(Err(e)) => refused = Some((target.clone(), e)),
                Err(_) => {
                    refused = Some((
                        target.clone(),
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"),
                    ))
                }
            }
        }
        if Instant::now() + backoff > deadline {
            note_error();
            return match refused {
                None => text(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &format!("askr: {} is not serving", up.describe()),
                ),
                Some((target, e)) => {
                    tracing::warn!(%target, error = %e, retry = ?up.retry, "upstream unreachable");
                    text(
                        StatusCode::BAD_GATEWAY,
                        &format!("askr: upstream {target} unreachable: {e}"),
                    )
                }
            };
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    };
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) =
        match hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await {
            Ok(c) => c,
            Err(e) => {
                note_error();
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("askr: upstream {target} failed: {}", error_chain(&e)),
                );
            }
        };
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "upstream connection for a streamed request");
        }
    });
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    body.done = Some(done_tx);
    let mut request = request;
    if let Some(h) = request.headers_mut() {
        *h = headers;
    }
    let Ok(request) = request.body(body) else {
        return text(StatusCode::BAD_REQUEST, "askr: request cannot be forwarded");
    };
    let send = sender.send_request(request);
    let timer = async {
        // A body that never ends (the client went away) fails the send first.
        let _ = done_rx.await;
        tokio::time::sleep(up.timeout).await;
    };
    tokio::select! {
        r = send => match r {
            Ok(resp) => {
                up.answered();
                response(resp, head_request, ctx.accept_encoding, (ctx.authority, path)).await
            }
            Err(e) if chain_has::<TooLarge>(&e) => text(
                StatusCode::PAYLOAD_TOO_LARGE,
                "askr: request body too large",
            ),
            Err(e) => {
                tracing::warn!(%target, error = %e, "upstream request failed");
                note_error();
                text(
                    StatusCode::BAD_GATEWAY,
                    &format!("askr: upstream {target} failed: {}", error_chain(&e)),
                )
            }
        },
        _ = timer => {
            tracing::warn!(%target, timeout = ?up.timeout, "upstream timed out");
            note_error();
            text(
                StatusCode::GATEWAY_TIMEOUT,
                &format!(
                    "askr: upstream {target} did not answer within {}s",
                    up.timeout.as_secs()
                ),
            )
        }
    }
}

/// Is a `T` anywhere in `e`'s chain of sources?
fn chain_has<T: StdError + 'static>(e: &(dyn StdError + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(c) = cur {
        if c.is::<T>() {
            return true;
        }
        cur = c.source();
    }
    false
}

/// How long the pool keeps an idle connection to the application.
const POOL_IDLE: Duration = Duration::from_secs(30);
/// …for a request that can't be sent twice (a `POST`): below the 2 seconds gunicorn
/// keeps one, the shortest of the common servers.
const POOL_IDLE_UNSAFE: Duration = Duration::from_millis(1500);

/// How long to wait for the application to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

fn note_error() {
    if let Some(m) = crate::metrics::Metrics::get() {
        m.note_error();
    }
}

/// `e` and its sources, joined — hyper-util's own message is only "client error
/// (Connect)", and the operator needs the "Connection refused" under it.
fn error_chain(e: &dyn StdError) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

/// The headers sent upstream: the client's, minus hop-by-hop and forwarding headers,
/// with `Host` and `X-Forwarded-*` set by Askr.
fn request_headers(incoming: &HeaderMap, ctx: &Ctx<'_>) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(incoming.len() + 4);
    let connection_listed = listed_in_connection(incoming);
    let trusted_peer = peer_is_trusted(ctx.peer.ip(), ctx.trusted_proxies);

    let mut cookies: Vec<&str> = Vec::new();
    for (name, value) in incoming {
        if HOP_BY_HOP.contains(name)
            || FORWARDING.contains(name)
            || connection_listed.iter().any(|c| c == name)
            || name == header::HOST
            // The body is already read; a 100-continue negotiation upstream would only
            // wait for a client that has long since sent it.
            || name == header::EXPECT
        {
            continue;
        }
        // HTTP/2 splits cookies across fields; an HTTP/1.1 server expects one line.
        if name == header::COOKIE {
            if let Ok(v) = value.to_str() {
                cookies.push(v);
                continue;
            }
        }
        out.append(name.clone(), value.clone());
    }
    if !cookies.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&cookies.join("; ")) {
            out.insert(header::COOKIE, v);
        }
    }
    // The output guard reads every response, and cannot read a compressed one. Askr
    // compresses for the client itself (`compress_candidate`), so nothing is lost but
    // the upstream's own work.
    if ctx.guarded {
        out.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
    }

    if let Ok(v) = HeaderValue::from_str(ctx.authority) {
        if !ctx.authority.is_empty() {
            out.insert(header::HOST, v);
        }
    }

    let peer_ip = ctx.peer.ip().to_canonical().to_string();
    let forwarded_for = if trusted_peer {
        let prior: Vec<&str> = incoming
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect();
        if prior.is_empty() {
            peer_ip
        } else {
            format!("{}, {peer_ip}", prior.join(", "))
        }
    } else {
        peer_ip
    };
    set(&mut out, "x-forwarded-for", &forwarded_for);

    let from_trusted = |name: &str| {
        trusted_peer
            .then(|| incoming.get(name).and_then(|v| v.to_str().ok()))
            .flatten()
            .filter(|v| !v.trim().is_empty())
    };
    let proto =
        from_trusted("x-forwarded-proto").unwrap_or(if ctx.https { "https" } else { "http" });
    set(&mut out, "x-forwarded-proto", proto);
    if let Some(host) =
        from_trusted("x-forwarded-host").or(Some(ctx.authority).filter(|a| !a.is_empty()))
    {
        set(&mut out, "x-forwarded-host", host);
    }
    out
}

fn set(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), v);
    }
}

/// Header names a `Connection` header declares hop-by-hop for this message.
fn listed_in_connection(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
        .collect()
}

/// The client's response: the upstream's status and headers minus hop-by-hop ones, and
/// its body — compressed when that is worth it and safe, otherwise streamed as is.
async fn response(
    resp: Response<hyper::body::Incoming>,
    head_request: bool,
    accept_encoding: &str,
    (host, path): (&str, &str),
) -> Response<ResBody> {
    let (mut parts, body) = resp.into_parts();
    let guard = crate::guard::get();
    if let Some(hit) = guard
        .as_ref()
        .and_then(|g| g.scan_header_map(&parts.headers))
    {
        crate::guard::report(&hit, host, path, false);
        return super::withheld();
    }
    let connection_listed = listed_in_connection(&parts.headers);
    for name in HOP_BY_HOP.iter().chain(connection_listed.iter()) {
        parts.headers.remove(name);
    }
    parts.version = Version::HTTP_11;

    // A body the upstream compressed is bytes the guard cannot read: it is asked for
    // none (`request_headers`), and one that comes compressed anyway is counted, so the
    // status document says how much went by unread.
    let encoded = parts
        .headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"));
    let guard = match guard {
        Some(_) if encoded => {
            crate::guard::note_unscanned();
            None
        }
        g => g,
    };
    let compress = compress_candidate(&parts, head_request, accept_encoding);
    // A body of known, modest size is read whole when the guard is on, so a secret in it
    // becomes a 500 rather than a 200 cut off midway. So is a small one to compress: in
    // one piece, and sent compressed only if that made it smaller.
    let guard_len = guard.as_ref().and(guard_candidate(&parts, head_request));
    let small = compress.filter(|&(_, len)| len <= COMPRESS_WHOLE);
    if let Some(len) = guard_len.or(small.map(|(_, len)| len)) {
        let bytes = match Limited::new(body, len as usize).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => {
                note_error();
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("askr: upstream response body failed: {e}"),
                );
            }
        };
        if let Some(hit) = guard.as_ref().and_then(|g| g.scan(&bytes)) {
            crate::guard::report(&hit, host, path, false);
            return super::withheld();
        }
        let Some((enc, _)) = compress else {
            return Response::from_parts(parts, full(bytes));
        };
        if bytes.len() > COMPRESS_WHOLE as usize {
            compressed(&mut parts.headers, enc);
            let body =
                crate::compress::CompressBody::new(Full::new(bytes).map_err(|n| match n {}), enc);
            return Response::from_parts(parts, body.boxed());
        }
        if let Some(out) = crate::compress::compress(&bytes, enc).filter(|c| c.len() < bytes.len())
        {
            compressed(&mut parts.headers, enc);
            return Response::from_parts(parts, full(Bytes::from(out)));
        }
        return Response::from_parts(parts, full(bytes));
    }

    let body = body.map_err(std::io::Error::other).boxed();
    let body = match guard {
        Some(g) => {
            crate::guard::GuardBody::new(body, g, host.to_string(), path.to_string()).boxed()
        }
        None => body,
    };
    // Larger: compressed as it streams, a slice at a time.
    match compress {
        Some((enc, _)) => {
            compressed(&mut parts.headers, enc);
            Response::from_parts(parts, crate::compress::CompressBody::new(body, enc).boxed())
        }
        None => Response::from_parts(parts, body),
    }
}

/// The headers of a response Askr compresses: its length is no longer known, and its
/// validator is no longer byte-for-byte.
fn compressed(headers: &mut HeaderMap, enc: crate::compress::Encoding) {
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static(enc.header()),
    );
    headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    weaken_etag(headers);
}

/// The body length to read whole for the output guard: a known length up to
/// [`GUARD_BUFFER`], and not an event stream, which is meant to arrive as it is written.
fn guard_candidate(parts: &hyper::http::response::Parts, head_request: bool) -> Option<u64> {
    if head_request {
        return None;
    }
    let event_stream = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.trim_start().starts_with("text/event-stream"));
    if event_stream {
        return None;
    }
    let len: u64 = parts
        .headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    (len <= GUARD_BUFFER).then_some(len)
}

/// Bodies up to this size are read whole when the output guard is on.
const GUARD_BUFFER: u64 = 1 << 20;

/// The encoding and length, when this response may be compressed: a compressible type
/// the upstream left uncompressed, of a known length worth compressing, never an event
/// stream, and a client that accepts an encoding we speak. A body of unknown length is
/// left as it is: it may be a stream meant to arrive as it is written.
fn compress_candidate(
    parts: &hyper::http::response::Parts,
    head_request: bool,
    accept_encoding: &str,
) -> Option<(crate::compress::Encoding, u64)> {
    if head_request
        || parts.status == StatusCode::NO_CONTENT
        || parts.status == StatusCode::NOT_MODIFIED
        || parts.status == StatusCode::PARTIAL_CONTENT
        || parts.headers.contains_key(header::CONTENT_ENCODING)
        || parts.headers.contains_key(header::CONTENT_RANGE)
    {
        return None;
    }
    let content_type = parts.headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if content_type.trim_start().starts_with("text/event-stream")
        || !crate::compress::compressible(content_type)
    {
        return None;
    }
    // `Cache-Control: no-transform` forbids a proxy from changing the representation.
    if parts
        .headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("no-transform"))
    {
        return None;
    }
    let enc = crate::compress::negotiate(accept_encoding)?;
    let len: u64 = parts
        .headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    (len >= crate::compress::MIN_SIZE as u64).then_some((enc, len))
}

/// A compressed body is a different representation, so a strong validator for the
/// uncompressed one no longer applies byte for byte; a weak one still does (what nginx's
/// gzip does too).
fn weaken_etag(headers: &mut HeaderMap) {
    let Some(etag) = headers.get(header::ETAG).and_then(|v| v.to_str().ok()) else {
        return;
    };
    if etag.starts_with("W/") {
        return;
    }
    if let Ok(v) = HeaderValue::from_str(&format!("W/{etag}")) {
        headers.insert(header::ETAG, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(peer: &str, trusted: &'a [Cidr], https: bool) -> Ctx<'a> {
        Ctx {
            peer: peer.parse().unwrap(),
            authority: "app.test",
            https,
            trusted_proxies: trusted,
            max_body_size: 1024,
            accept_encoding: "",
            guarded: false,
        }
    }

    /// With the output guard on, the upstream is asked for a body the guard can read;
    /// without it, the client's `Accept-Encoding` goes through.
    #[test]
    fn a_guarded_request_asks_the_upstream_for_identity() {
        let mut incoming = HeaderMap::new();
        incoming.insert(header::ACCEPT_ENCODING, "gzip, br".parse().unwrap());
        let mut c = ctx("127.0.0.1:1", &[], false);
        assert_eq!(
            request_headers(&incoming, &c)[header::ACCEPT_ENCODING],
            "gzip, br"
        );
        c.guarded = true;
        assert_eq!(
            request_headers(&incoming, &c)[header::ACCEPT_ENCODING],
            "identity"
        );
    }

    fn map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn targets_are_addresses_not_urls() {
        assert_eq!(parse_target("127.0.0.1:8000").unwrap(), "127.0.0.1:8000");
        assert_eq!(
            parse_target("http://127.0.0.1:8000/").unwrap(),
            "127.0.0.1:8000"
        );
        assert_eq!(parse_target("app:8000").unwrap(), "app:8000");
        assert_eq!(parse_target("[::1]:8000").unwrap(), "[::1]:8000");
        assert!(parse_target("https://127.0.0.1:8000").is_err());
        assert!(parse_target("127.0.0.1").is_err(), "a port is required");
        assert!(
            parse_target("http://127.0.0.1:8000/app").is_err(),
            "no paths"
        );
        assert!(Upstream::new(&[], 60, 10).is_err());
        assert!(Upstream::new(&["127.0.0.1:1".into()], 0, 10).is_err());
    }

    /// From an untrusted peer every forwarding header the client wrote is replaced: the
    /// application sees the peer as the client, and the scheme Askr itself was reached
    /// over.
    #[test]
    fn a_client_cannot_forge_its_address_or_scheme() {
        let h = request_headers(
            &map(&[
                ("x-forwarded-for", "6.6.6.6"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "evil.test"),
                ("forwarded", "for=6.6.6.6"),
                ("x-forwarded-prefix", "/admin"),
            ]),
            &ctx("203.0.113.9:5000", &[], false),
        );
        assert_eq!(h["x-forwarded-for"], "203.0.113.9");
        assert_eq!(h["x-forwarded-proto"], "http");
        assert_eq!(h["x-forwarded-host"], "app.test");
        assert_eq!(h[header::HOST], "app.test");
        assert!(h.get("forwarded").is_none());
        assert!(h.get("x-forwarded-prefix").is_none());
    }

    /// Behind a proxy we trust, its chain is kept and the peer appended — the
    /// application reads it right to left, as nginx's realip and Laravel do.
    #[test]
    fn a_trusted_proxy_chain_is_extended() {
        let trusted = [super::super::parse_cidr("10.0.0.0/8").unwrap()];
        let h = request_headers(
            &map(&[
                ("x-forwarded-for", "198.51.100.1"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "shop.test"),
            ]),
            &ctx("10.0.0.2:5000", &trusted, false),
        );
        assert_eq!(h["x-forwarded-for"], "198.51.100.1, 10.0.0.2");
        assert_eq!(h["x-forwarded-proto"], "https");
        assert_eq!(h["x-forwarded-host"], "shop.test");
    }

    #[test]
    fn tls_on_askr_is_forwarded_as_https() {
        let h = request_headers(&HeaderMap::new(), &ctx("[::ffff:192.0.2.1]:1", &[], true));
        assert_eq!(h["x-forwarded-proto"], "https");
        // An IPv4-mapped peer is written as the IPv4 address it is.
        assert_eq!(h["x-forwarded-for"], "192.0.2.1");
    }

    #[test]
    fn hop_by_hop_headers_stay_on_their_hop() {
        let h = request_headers(
            &map(&[
                ("connection", "keep-alive, x-secret-hop"),
                ("keep-alive", "timeout=5"),
                ("x-secret-hop", "1"),
                ("upgrade", "websocket"),
                ("te", "trailers"),
                ("expect", "100-continue"),
                ("accept", "text/html"),
            ]),
            &ctx("127.0.0.1:1", &[], false),
        );
        for gone in [
            "connection",
            "keep-alive",
            "x-secret-hop",
            "upgrade",
            "te",
            "expect",
        ] {
            assert!(h.get(gone).is_none(), "{gone} was forwarded");
        }
        assert_eq!(h[header::ACCEPT], "text/html");
    }

    #[test]
    fn http2_cookie_fields_become_one_line() {
        let h = request_headers(
            &map(&[("cookie", "a=1"), ("cookie", "b=2")]),
            &ctx("127.0.0.1:1", &[], false),
        );
        assert_eq!(h.get_all(header::COOKIE).iter().count(), 1);
        assert_eq!(h[header::COOKIE], "a=1; b=2");
    }

    fn parts(headers: &[(&str, &str)]) -> hyper::http::response::Parts {
        let mut b = Response::builder().status(200);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap().into_parts().0
    }

    #[test]
    fn only_known_length_uncompressed_text_is_compressed() {
        let html = [("content-type", "text/html"), ("content-length", "5000")];
        use crate::compress::Encoding;
        assert_eq!(
            compress_candidate(&parts(&html), false, "gzip"),
            Some((Encoding::Gzip, 5000))
        );
        assert_eq!(
            compress_candidate(&parts(&html), true, "gzip"),
            None,
            "HEAD"
        );
        assert_eq!(
            compress_candidate(&parts(&html), false, ""),
            None,
            "not accepted"
        );
        let sse = [
            ("content-type", "text/event-stream"),
            ("content-length", "5000"),
        ];
        assert_eq!(compress_candidate(&parts(&sse), false, "gzip"), None);
        let chunked = [("content-type", "text/html")];
        assert_eq!(compress_candidate(&parts(&chunked), false, "gzip"), None);
        let done = [
            ("content-type", "text/html"),
            ("content-length", "5000"),
            ("content-encoding", "br"),
        ];
        assert_eq!(compress_candidate(&parts(&done), false, "gzip"), None);
        let no_transform = [
            ("content-type", "text/html"),
            ("content-length", "5000"),
            ("cache-control", "public, no-transform"),
        ];
        assert_eq!(
            compress_candidate(&parts(&no_transform), false, "gzip"),
            None
        );
        // Too small to be worth it; and no size too large, since a large body is
        // compressed as it streams rather than held.
        let tiny = [("content-type", "text/html"), ("content-length", "100")];
        assert_eq!(compress_candidate(&parts(&tiny), false, "gzip"), None);
        let huge = [
            ("content-type", "text/html"),
            ("content-length", "999999999"),
        ];
        assert_eq!(
            compress_candidate(&parts(&huge), false, "br"),
            Some((Encoding::Br, 999_999_999))
        );
    }

    /// A body of unknown length, in parts.
    struct Chunks(std::collections::VecDeque<Bytes>);

    impl hyper::body::Body for Chunks {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
            std::task::Poll::Ready(self.0.pop_front().map(|b| Ok(hyper::body::Frame::data(b))))
        }
    }

    /// A small body is read whole, so it can be sent again; a large one is not read at
    /// all before it streams when its length says so, and only its start when it
    /// doesn't. Past the limit it is refused while it streams.
    #[test]
    fn a_large_request_body_streams_and_a_small_one_is_held() {
        use http_body_util::BodyExt as _;
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let body = |n: usize| Full::new(Bytes::from(vec![b'x'; n]));
        let declared = |n: usize| map(&[("content-length", &n.to_string())]);
        rt.block_on(async {
            let Ok(Start::Whole(b)) = start_body(body(1000), &declared(1000), 1 << 20).await else {
                panic!("a small body is held")
            };
            assert_eq!(b.len(), 1000);

            let Ok(Start::Large(u)) = start_body(body(200_000), &declared(200_000), 1 << 20).await
            else {
                panic!("a large declared body streams")
            };
            assert!(u.first.is_none(), "nothing was read ahead of it");
            let all = u.collect().await.unwrap().to_bytes();
            assert_eq!(all.len(), 200_000);

            // No length: read until it is clearly large, then the rest streams after
            // what was read.
            let stream = || Chunks((0..10).map(|_| Bytes::from(vec![b'y'; 20_000])).collect());
            let Ok(Start::Large(u)) = start_body(stream(), &HeaderMap::new(), 1 << 20).await else {
                panic!("a large chunked body streams")
            };
            assert!(u
                .first
                .as_ref()
                .is_some_and(|f| f.len() <= BUFFER_BODY + 20_000));
            assert_eq!(u.collect().await.unwrap().to_bytes().len(), 200_000);

            // Over the limit while it streams.
            let Ok(Start::Large(u)) = start_body(stream(), &HeaderMap::new(), 150_000).await else {
                panic!("streams until the limit")
            };
            let e = u.collect().await.unwrap_err();
            assert!(chain_has::<TooLarge>(e.as_ref()), "{e}");
            assert!(start_body(body(2000), &declared(2000), 1000).await.is_err());
        });
    }

    #[test]
    fn a_compressed_body_gets_a_weak_etag() {
        let mut h = map(&[("etag", "\"abc\"")]);
        weaken_etag(&mut h);
        assert_eq!(h[header::ETAG], "W/\"abc\"");
        weaken_etag(&mut h);
        assert_eq!(h[header::ETAG], "W/\"abc\"");
    }
}
