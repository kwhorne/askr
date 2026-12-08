//! Response compression (`Content-Encoding`).
//!
//! Askr served everything uncompressed — for HTML/JSON/JS/CSS that's often 5–10×
//! more bytes on the wire than needed. This compresses compressible responses in
//! the Rust hot path, negotiating `br` (preferred) or `gzip` from the client's
//! `Accept-Encoding`. Both encoders are pure Rust (no system libs), so the
//! self-contained build is unaffected.

/// A negotiated content encoding.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Encoding {
    Br,
    Gzip,
}

impl Encoding {
    pub fn header(self) -> &'static str {
        match self {
            Encoding::Br => "br",
            Encoding::Gzip => "gzip",
        }
    }
    /// A short ETag suffix so a compressed variant can't collide with the plain
    /// one in a downstream cache.
    pub fn etag_suffix(self) -> &'static str {
        match self {
            Encoding::Br => "-br",
            Encoding::Gzip => "-gz",
        }
    }
}

/// Don't bother compressing responses smaller than this.
pub const MIN_SIZE: usize = 1024;
/// Cap on-the-fly static-file compression (larger files stream uncompressed).
pub const MAX_STATIC: u64 = 4 * 1024 * 1024;

/// Pick the best supported encoding from an `Accept-Encoding` value (prefer br).
pub fn negotiate(accept_encoding: &str) -> Option<Encoding> {
    let a = accept_encoding.to_ascii_lowercase();
    // br before gzip when both are acceptable. q-values are not ranked — only
    // `q=0` is honoured, because that one is not a preference, it is a refusal:
    // `Accept-Encoding: br;q=0, gzip` asks for gzip and used to get brotli, since
    // `starts_with("br")` matches `br;q=0` just as happily as `br`.
    if accepts(&a, "br") {
        Some(Encoding::Br)
    } else if accepts(&a, "gzip") {
        Some(Encoding::Gzip)
    } else {
        None
    }
}

/// Is `name` offered by this `Accept-Encoding` and not explicitly refused?
///
/// Exact token match, not a prefix: `starts_with` also accepted `brotli`, which is
/// not an encoding anybody serves.
fn accepts(accept_encoding: &str, name: &str) -> bool {
    accept_encoding.split(',').any(|e| {
        let (token, params) = match e.split_once(';') {
            Some((t, p)) => (t.trim(), p),
            None => (e.trim(), ""),
        };
        if token != name {
            return false;
        }
        !params.split(';').any(|p| {
            p.trim()
                .strip_prefix("q=")
                .and_then(|v| v.trim().parse::<f32>().ok())
                .is_some_and(|q| q <= 0.0)
        })
    })
}

/// Is a content type worth compressing (text-ish, already-compressed formats no)?
pub fn compressible(content_type: &str) -> bool {
    let ct = content_type.split(';').next().unwrap_or("").trim();
    ct.starts_with("text/")
        || matches!(
            ct,
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/rss+xml"
                | "application/atom+xml"
                | "application/manifest+json"
                | "application/ld+json"
                | "application/wasm"
                | "image/svg+xml"
        )
}

/// Compress `body`. Returns None on encoder error (caller falls back to plain).
pub fn compress(body: &[u8], enc: Encoding) -> Option<Vec<u8>> {
    match enc {
        Encoding::Gzip => {
            use flate2::write::GzEncoder;
            use flate2::Compression;
            use std::io::Write;
            let mut e = GzEncoder::new(Vec::with_capacity(body.len() / 2), Compression::new(5));
            e.write_all(body).ok()?;
            e.finish().ok()
        }
        Encoding::Br => {
            // The writer, not `BrotliCompress`: the same bytes out, in about half the time
            // for the small bodies most responses are (measured: 4 KB of JSON, 75 → 40 µs).
            use std::io::Write;
            let out = Vec::with_capacity(body.len() / 2);
            let mut w = brotli::CompressorWriter::new(out, 4096, 5, 22);
            w.write_all(body).ok()?;
            // Ends the stream.
            Some(w.into_inner())
        }
    }
}

/// Decide whether to compress and do it. Returns `(encoding, compressed)` when
/// worthwhile — i.e. the client accepts it, the type is compressible, the body
/// is big enough, and compression actually shrank it.
pub fn maybe(
    body: &[u8],
    content_type: &str,
    accept_encoding: &str,
) -> Option<(Encoding, Vec<u8>)> {
    if body.len() < MIN_SIZE || !compressible(content_type) {
        return None;
    }
    let enc = negotiate(accept_encoding)?;
    let out = compress(body, enc)?;
    if out.len() < body.len() {
        Some((enc, out))
    } else {
        None
    }
}

/// A streaming encoder: bytes in, compressed bytes out as far as they are flushed.
enum Encoder {
    Gzip(Box<flate2::write::GzEncoder<Vec<u8>>>),
    Br(Box<brotli::CompressorWriter<Vec<u8>>>),
}

impl Encoder {
    /// About 1.5 MB for brotli, mostly its hash tables, and 0.3 MB for gzip, for as long
    /// as the body streams.
    fn new(enc: Encoding) -> Encoder {
        match enc {
            Encoding::Gzip => Encoder::Gzip(Box::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::new(5),
            ))),
            // Quality 5 and the default window, as `compress` uses.
            Encoding::Br => Encoder::Br(Box::new(brotli::CompressorWriter::new(
                Vec::new(),
                4096,
                5,
                22,
            ))),
        }
    }

    fn writer(&mut self) -> &mut dyn std::io::Write {
        match self {
            Encoder::Gzip(e) => e.as_mut(),
            Encoder::Br(e) => e.as_mut(),
        }
    }

    /// What has been produced so far.
    fn take(&mut self) -> Vec<u8> {
        match self {
            Encoder::Gzip(e) => std::mem::take(e.get_mut()),
            Encoder::Br(e) => std::mem::take(e.get_mut()),
        }
    }

    /// The rest, with the stream's end.
    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Encoder::Gzip(e) => e.finish(),
            Encoder::Br(e) => Ok(e.into_inner()),
        }
    }
}

/// The most input compressed in one poll. A large body that is already in memory is
/// compressed a slice at a time, each sent as soon as it is ready, so neither the first
/// byte nor the other connections on the thread wait for all of it.
const SLICE: usize = 64 * 1024;

/// A body compressed as it streams. What has arrived is flushed whenever the inner body
/// has nothing more for the moment, so a response written in parts still arrives in
/// parts; trailers are dropped.
pub struct CompressBody<B> {
    inner: B,
    enc: Option<Encoder>,
    /// Input taken from the inner body and not yet compressed.
    pending: bytes::Bytes,
    /// Input compressed since the last flush.
    dirty: bool,
    ended: bool,
    /// A whole slice was compressed: the rest waits its turn behind the thread's other
    /// work.
    yielding: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>>>,
}

impl<B> CompressBody<B> {
    pub fn new(inner: B, enc: Encoding) -> Self {
        CompressBody {
            inner,
            enc: Some(Encoder::new(enc)),
            pending: bytes::Bytes::new(),
            dirty: false,
            ended: false,
            yielding: None,
        }
    }
}

impl<B> hyper::body::Body for CompressBody<B>
where
    B: hyper::body::Body<Data = bytes::Bytes, Error = std::io::Error> + Unpin,
{
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>> {
        use std::task::Poll;
        let this = self.get_mut();
        let data = |v: Vec<u8>| Poll::Ready(Some(Ok(hyper::body::Frame::data(v.into()))));
        let mut fed = 0;
        loop {
            // hyper polls a body again as soon as a frame is written, within the same turn
            // of the connection's task: without this, a large body would be compressed
            // whole before anything else on the thread ran. `yield_now`, not a wake of
            // our own, which tokio would run again at once.
            if let Some(y) = this.yielding.as_mut() {
                if y.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                this.yielding = None;
                fed = 0;
            }
            let Some(enc) = this.enc.as_mut() else {
                return Poll::Ready(None);
            };
            if !this.pending.is_empty() {
                let chunk = this.pending.split_to(this.pending.len().min(SLICE - fed));
                if let Err(e) = enc.writer().write_all(&chunk) {
                    this.enc = None;
                    return Poll::Ready(Some(Err(e)));
                }
                fed += chunk.len();
                this.dirty = true;
                if fed < SLICE {
                    continue;
                }
            } else if this.ended {
                let Some(enc) = this.enc.take() else {
                    return Poll::Ready(None);
                };
                return match enc.finish() {
                    Ok(out) if out.is_empty() => Poll::Ready(None),
                    Ok(out) => data(out),
                    Err(e) => Poll::Ready(Some(Err(e))),
                };
            } else {
                match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
                    Poll::Ready(Some(Ok(frame))) => {
                        if let Ok(d) = frame.into_data() {
                            this.pending = d;
                        }
                        continue;
                    }
                    Poll::Ready(Some(Err(e))) => {
                        this.enc = None;
                        return Poll::Ready(Some(Err(e)));
                    }
                    Poll::Ready(None) => {
                        this.ended = true;
                        continue;
                    }
                    Poll::Pending if !this.dirty => return Poll::Pending,
                    Poll::Pending => {}
                }
            }
            // A slice done, or nothing more to read for now: send what is ready.
            if let Err(e) = enc.writer().flush() {
                this.enc = None;
                return Poll::Ready(Some(Err(e)));
            }
            this.dirty = false;
            if fed >= SLICE {
                this.yielding = Some(Box::pin(tokio::task::yield_now()));
            }
            let out = enc.take();
            if !out.is_empty() {
                return data(out);
            }
            // Nothing came out: on to the yield, or back to reading.
        }
    }

    fn is_end_stream(&self) -> bool {
        self.enc.is_none()
    }
}

#[cfg(test)]
mod tests {
    /// `q=0` is a refusal, not a weak preference, and `starts_with("br")` matched
    /// `br;q=0` exactly as happily as `br` — so a client asking for gzip and explicitly
    /// refusing brotli was sent brotli.
    #[test]
    fn a_q0_encoding_is_refused_not_preferred() {
        use super::{negotiate, Encoding};

        assert_eq!(negotiate("gzip, br"), Some(Encoding::Br));
        assert_eq!(negotiate("br;q=0, gzip"), Some(Encoding::Gzip));
        assert_eq!(negotiate("br;q=0.0, gzip"), Some(Encoding::Gzip));
        assert_eq!(negotiate("br;q=0, gzip;q=0"), None);
        assert_eq!(negotiate("br;q=0.1, gzip"), Some(Encoding::Br));
        // Whitespace and parameter order as they arrive from real clients.
        assert_eq!(negotiate("gzip;q=1.0, br ; q=0"), Some(Encoding::Gzip));
        // An exact token, not a prefix: "brotli" is not an encoding anyone serves.
        assert_eq!(negotiate("brotli"), None);
        assert_eq!(negotiate("identity"), None);
        assert_eq!(negotiate(""), None);
    }

    use super::*;

    #[test]
    fn negotiation_prefers_brotli_then_gzip() {
        assert_eq!(negotiate("br, gzip"), Some(Encoding::Br));
        assert_eq!(negotiate("gzip, deflate, br"), Some(Encoding::Br));
        assert_eq!(negotiate("gzip, deflate"), Some(Encoding::Gzip));
        assert_eq!(negotiate("GZIP"), Some(Encoding::Gzip), "case-insensitive");
        assert_eq!(negotiate("gzip;q=1.0"), Some(Encoding::Gzip));
    }

    #[test]
    fn no_acceptable_encoding_means_identity() {
        assert_eq!(negotiate(""), None);
        assert_eq!(negotiate("identity"), None);
        assert_eq!(negotiate("deflate"), None, "deflate alone isn't offered");
        // A client asking for something unknown gets uncompressed bytes, not a guess.
        assert_eq!(negotiate("zstd"), None);
    }

    #[test]
    fn only_text_like_types_are_compressed() {
        assert!(compressible("text/html; charset=utf-8"));
        assert!(compressible("application/json"));
        assert!(compressible("text/css"));
        assert!(compressible("application/javascript"));
        // Already-compressed payloads would only get bigger.
        assert!(!compressible("image/png"));
        assert!(!compressible("image/jpeg"));
        assert!(!compressible("video/mp4"));
        assert!(!compressible("application/zip"));
        assert!(!compressible(""));
    }

    #[test]
    fn compressing_actually_shrinks_repetitive_text() {
        let body = "hello world ".repeat(500).into_bytes();
        let out = maybe(&body, "text/html", "gzip");
        let (enc, bytes) = out.expect("a large text body should be compressed");
        assert_eq!(enc, Encoding::Gzip);
        assert!(
            bytes.len() < body.len() / 4,
            "expected real compression, got {} from {}",
            bytes.len(),
            body.len()
        );
    }

    #[test]
    fn tiny_or_binary_bodies_are_left_alone() {
        assert!(maybe(b"hi", "text/html", "gzip").is_none(), "not worth it");
        let big = vec![0u8; 40_000];
        assert!(
            maybe(&big, "image/png", "gzip").is_none(),
            "binary types are skipped"
        );
        assert!(
            maybe(&big, "text/html", "").is_none(),
            "no encoding negotiated"
        );
    }

    /// A body compressed as it streams decodes to what went in, arrives in parts when
    /// it is written in parts, and a large one in memory comes out a slice at a time.
    #[test]
    fn a_streamed_body_is_compressed_in_parts_and_decodes_whole() {
        use super::{CompressBody, Encoding};
        use http_body_util::BodyExt;
        use std::io::Read;

        let text: String = (0..40_000).map(|i| format!("row {i}, ")).collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for enc in [Encoding::Gzip, Encoding::Br] {
            // In memory, whole: several frames, one per slice.
            let body = http_body_util::Full::new(bytes::Bytes::from(text.clone()))
                .map_err(|n: std::convert::Infallible| match n {});
            let mut b = CompressBody::new(body, enc);
            let mut frames = Vec::new();
            rt.block_on(async {
                while let Some(f) = b.frame().await {
                    frames.push(f.unwrap().into_data().unwrap());
                }
            });
            assert!(frames.len() > 3, "{enc:?}: {} frames", frames.len());
            let all: Vec<u8> = frames.concat();
            assert!(all.len() < text.len() / 3, "{enc:?}: {} bytes", all.len());
            let mut out = String::new();
            match enc {
                Encoding::Gzip => {
                    flate2::read::GzDecoder::new(&all[..])
                        .read_to_string(&mut out)
                        .unwrap();
                }
                Encoding::Br => {
                    brotli::Decompressor::new(&all[..], 4096)
                        .read_to_string(&mut out)
                        .unwrap();
                }
            }
            assert_eq!(out, text, "{enc:?}");

            // Written in parts, with a pause between: the first part arrives, readable,
            // before the second exists.
            let first = "first part of the page, ".repeat(100);
            let mut b = CompressBody::new(
                Paused(vec![Some(first.clone()), None, Some("second".into())].into()),
                enc,
            );
            let part = rt.block_on(async { b.frame().await }).unwrap().unwrap();
            let part = part.into_data().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            let mut reader: Box<dyn Read> = match enc {
                Encoding::Gzip => Box::new(flate2::read::GzDecoder::new(&part[..])),
                Encoding::Br => Box::new(brotli::Decompressor::new(&part[..], 4096)),
            };
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(String::from_utf8(got).unwrap(), first, "{enc:?}");
        }
    }

    /// A body that yields its parts, and once returns `Pending` where a `None` is.
    struct Paused(std::collections::VecDeque<Option<String>>);

    impl hyper::body::Body for Paused {
        type Data = bytes::Bytes;
        type Error = std::io::Error;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>>
        {
            match self.0.pop_front() {
                Some(Some(s)) => {
                    std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(s.into()))))
                }
                Some(None) => {
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
                None => std::task::Poll::Ready(None),
            }
        }
    }
}
