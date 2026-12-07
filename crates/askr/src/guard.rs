//! Output guard: the application's own secrets never leave in a response.
//!
//! Every byte PHP or an upstream sends passes through Askr before it reaches the network,
//! so Askr can look for what must never be in it: the values of the application's
//! secrets (`APP_KEY`, `DB_PASSWORD`, `*_SECRET`, …), read from its environment and its
//! `.env`, and a canary — a value Askr plants in the environment that nothing has a
//! reason to print. A buffered response that contains one becomes a 500 before a byte of
//! it leaves; a streamed one is cut off at the chunk that holds it, because its status
//! and headers are already on the wire.
//!
//! What it is for: the accident — a `dd()` left in, a debug page in production, a JSON
//! endpoint that serialises `config()`, an error message that quotes a DSN. What it is
//! not: a defence against someone who already runs code in PHP. They can encode a value
//! before printing it, and nothing that matches bytes can see through that. The canary
//! is the exception worth having: a whole-environment dump carries it whatever else it
//! does, and nothing legitimate ever prints it.
//!
//! The scan is one Aho-Corasick pass over the body. Each secret is looked for as written,
//! JSON-escaped and HTML-escaped, because those are the forms an application prints it
//! in. Values shorter than [`MIN_LEN`] are not guarded: a short password also occurs in
//! ordinary text, and a guard that fails pages at random gets turned off.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use aho_corasick::{AhoCorasick, MatchKind};
use bytes::Bytes;
use hyper::body::{Body, Frame};

/// Secrets shorter than this are not guarded (see the module docs).
pub const MIN_LEN: usize = 16;

/// The canary's variable when `output_guard_canary` does not name another.
pub const DEFAULT_CANARY: &str = "ASKR_CANARY";

/// `[server] output_guard*`, as configured.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub enabled: bool,
    /// Variables to guard on top of the ones named like secrets (see [`secret_name`]).
    pub env: Vec<String>,
    /// Also look for the shapes of well-known keys (see [`PATTERNS`]).
    pub patterns: bool,
    /// The canary's variable name.
    pub canary: String,
}

/// What a response contained. Names, never values: this is logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The variable (`APP_KEY`), `canary`, or the pattern's name.
    pub what: String,
    pub canary: bool,
}

/// Is a variable with this name a secret by its name alone?
///
/// Deliberately narrow. `*_KEY`, `*_API_KEY` and `*_TOKEN` are left out because some are
/// public by design and printed on every page (Stripe's publishable `STRIPE_KEY`, a maps
/// key, `PUSHER_APP_KEY`), and a guard that 500s every page gets turned off. Those go in
/// `output_guard_env` by name.
pub fn secret_name(name: &str) -> bool {
    const PUBLIC: [&str; 6] = [
        "VITE_",
        "MIX_",
        "NEXT_PUBLIC_",
        "NUXT_PUBLIC_",
        "REACT_APP_",
        "PUBLIC_",
    ];
    if PUBLIC.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    name == "APP_KEY"
        || name == "APP_PREVIOUS_KEYS"
        // Askr's own: the workers inherit its environment.
        || name == "ASKR_ADMIN_TOKEN"
        || name.ends_with("_SECRET")
        || name.ends_with("_SECRET_KEY")
        || name.ends_with("_SECRET_ACCESS_KEY")
        || name.ends_with("_PASSWORD")
        || name.ends_with("_PRIVATE_KEY")
}

/// The values one variable holds that are worth guarding: `APP_KEY` also without its
/// `base64:` prefix, `APP_PREVIOUS_KEYS` each of its comma-separated keys.
fn values_of(name: &str, value: &str) -> Vec<String> {
    let parts: Vec<&str> = if name == "APP_PREVIOUS_KEYS" {
        value.split(',').map(str::trim).collect()
    } else {
        vec![value.trim()]
    };
    let mut out = Vec::new();
    for p in parts {
        out.push(p.to_string());
        if let Some(rest) = p.strip_prefix("base64:") {
            out.push(rest.to_string());
        }
    }
    out
}

/// The forms an application prints a value in: as is, JSON-escaped (`json_encode`
/// escapes `/`), and HTML-escaped (`htmlspecialchars`, Blade's `{{ }}`).
fn printed_forms(v: &str) -> Vec<String> {
    let json = v
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('/', "\\/");
    let html = v
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let mut out = vec![v.to_string(), json];
    for apos in ["&#039;", "&#39;", "&#x27;"] {
        out.push(html.replace('\'', apos));
    }
    out.sort();
    out.dedup();
    out
}

/// A well-known key shape: a literal prefix, then at least `min` bytes of `class`.
struct Pattern {
    name: &'static str,
    prefix: &'static str,
    class: fn(u8) -> bool,
    min: usize,
}

fn key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn any_char(_: u8) -> bool {
    true
}

/// The shapes `output_guard_patterns` looks for. Prefixes that only a secret has: an AWS
/// access key id (`AKIA…`) is not here, because it is an identifier, not the secret, and
/// documentation prints example ones.
const PATTERNS: &[Pattern] = &[
    Pattern {
        name: "Stripe live secret key",
        prefix: "sk_live_",
        class: key_char,
        min: 24,
    },
    Pattern {
        name: "Stripe live restricted key",
        prefix: "rk_live_",
        class: key_char,
        min: 24,
    },
    Pattern {
        name: "GitHub token",
        prefix: "ghp_",
        class: key_char,
        min: 36,
    },
    Pattern {
        name: "GitHub fine-grained token",
        prefix: "github_pat_",
        class: token_char,
        min: 40,
    },
    Pattern {
        name: "Anthropic API key",
        prefix: "sk-ant-",
        class: token_char,
        min: 40,
    },
    Pattern {
        name: "OpenAI project key",
        prefix: "sk-proj-",
        class: token_char,
        min: 40,
    },
    Pattern {
        name: "private key",
        prefix: "-----BEGIN PRIVATE KEY-----",
        class: any_char,
        min: 0,
    },
    Pattern {
        name: "private key",
        prefix: "-----BEGIN RSA PRIVATE KEY-----",
        class: any_char,
        min: 0,
    },
    Pattern {
        name: "private key",
        prefix: "-----BEGIN EC PRIVATE KEY-----",
        class: any_char,
        min: 0,
    },
    Pattern {
        name: "private key",
        prefix: "-----BEGIN OPENSSH PRIVATE KEY-----",
        class: any_char,
        min: 0,
    },
    Pattern {
        name: "private key",
        prefix: "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        class: any_char,
        min: 0,
    },
];

/// The longest tail a pattern needs after its prefix, for the stream's carry.
const PATTERN_TAIL: usize = 40;

enum Label {
    Secret(String),
    Canary,
    Pattern(&'static Pattern),
}

/// What the guard looks for, compiled.
pub struct Guard {
    ac: AhoCorasick,
    labels: Vec<Label>,
    /// Bytes a stream must carry over from one chunk to the next so that a match split
    /// between them is still found.
    carry: usize,
    /// Variables guarded, for the status document.
    pub secrets: usize,
}

/// A match is decided, or needs bytes the haystack does not have yet.
enum Verdict {
    Hit,
    No,
    Incomplete,
}

impl Guard {
    /// Compile `secrets` (name, value) and the canary's value. `None` when there is
    /// nothing to look for.
    pub fn new(secrets: &[(String, String)], canary: Option<&str>, patterns: bool) -> Option<Self> {
        let mut needles: Vec<String> = Vec::new();
        let mut labels = Vec::new();
        let mut names: Vec<&str> = Vec::new();
        for (name, value) in secrets {
            for v in values_of(name, value) {
                if v.len() < MIN_LEN {
                    continue;
                }
                for form in printed_forms(&v) {
                    needles.push(form);
                    labels.push(Label::Secret(name.clone()));
                }
                if !names.contains(&name.as_str()) {
                    names.push(name);
                }
            }
        }
        if let Some(c) = canary.filter(|c| c.len() >= MIN_LEN) {
            for form in printed_forms(c) {
                needles.push(form);
                labels.push(Label::Canary);
            }
        }
        if patterns {
            for p in PATTERNS {
                needles.push(p.prefix.to_string());
                labels.push(Label::Pattern(p));
            }
        }
        if needles.is_empty() {
            return None;
        }
        let longest = needles.iter().map(String::len).max().unwrap_or(0);
        let ac = AhoCorasick::builder()
            .match_kind(MatchKind::Standard)
            .build(&needles)
            .ok()?;
        Some(Guard {
            ac,
            labels,
            carry: longest + PATTERN_TAIL,
            secrets: names.len(),
        })
    }

    /// The first thing in `hay` that must not leave. A pattern whose tail runs past the
    /// end of `hay` does not count: in a whole body it was not a key.
    pub fn scan(&self, hay: &[u8]) -> Option<Hit> {
        self.scan_inner(hay).0
    }

    fn scan_inner(&self, hay: &[u8]) -> (Option<Hit>, bool) {
        let mut incomplete = false;
        for m in self.ac.find_overlapping_iter(hay) {
            let label = &self.labels[m.pattern().as_usize()];
            match label {
                Label::Secret(name) => {
                    return (
                        Some(Hit {
                            what: name.clone(),
                            canary: false,
                        }),
                        false,
                    )
                }
                Label::Canary => {
                    return (
                        Some(Hit {
                            what: "canary".into(),
                            canary: true,
                        }),
                        false,
                    )
                }
                Label::Pattern(p) => match judge(p, hay, m.start(), m.end()) {
                    Verdict::Hit => {
                        return (
                            Some(Hit {
                                what: p.name.into(),
                                canary: false,
                            }),
                            false,
                        )
                    }
                    Verdict::Incomplete => incomplete = true,
                    Verdict::No => {}
                },
            }
        }
        (None, incomplete)
    }

    /// Scan a response's headers and body.
    pub fn scan_response(&self, headers: &[(String, String)], body: &[u8]) -> Option<Hit> {
        headers
            .iter()
            .find_map(|(_, v)| self.scan(v.as_bytes()))
            .or_else(|| self.scan(body))
    }

    /// Scan a response's headers, as hyper holds them.
    pub fn scan_header_map(&self, headers: &hyper::HeaderMap) -> Option<Hit> {
        headers.values().find_map(|v| self.scan(v.as_bytes()))
    }
}

/// Is the pattern match at `start..end` a key? It must not continue a word, and the
/// bytes after its prefix must be enough of the right kind.
fn judge(p: &Pattern, hay: &[u8], start: usize, end: usize) -> Verdict {
    if start > 0 && token_char(hay[start - 1]) && p.min > 0 {
        return Verdict::No;
    }
    let run = hay[end..]
        .iter()
        .take(p.min)
        .take_while(|b| (p.class)(**b))
        .count();
    if run >= p.min {
        Verdict::Hit
    } else if end + run == hay.len() {
        Verdict::Incomplete
    } else {
        Verdict::No
    }
}

/// The scan of a body that arrives in chunks: carries the end of each chunk into the
/// next, so that a value split between two is still found.
#[derive(Default)]
pub struct Stream {
    tail: Vec<u8>,
}

impl Stream {
    pub fn feed(&mut self, g: &Guard, chunk: &[u8]) -> Option<Hit> {
        let mut window = std::mem::take(&mut self.tail);
        window.extend_from_slice(chunk);
        let (hit, _) = g.scan_inner(&window);
        if hit.is_some() {
            return hit;
        }
        // Keep enough to complete anything that started near the end. A value found
        // again in the next window would already have been reported in this one.
        let keep = window.len().min(g.carry);
        window.drain(..window.len() - keep);
        self.tail = window;
        None
    }
}

// --- the worker's guard -----------------------------------------------------------------

static GUARD: OnceLock<Option<Guard>> = OnceLock::new();

/// The guard this process uses, if the output guard is on and has anything to guard.
pub fn get() -> Option<&'static Guard> {
    GUARD.get().and_then(Option::as_ref)
}

/// Build this process's guard. Each worker does it when it starts, so a deploy that
/// changes `.env` is guarded with the new values once the workers have rolled.
pub fn init(settings: &Settings, dirs: &[PathBuf]) {
    let _ = GUARD.get_or_init(|| {
        if !settings.enabled {
            return None;
        }
        let (secrets, _) = collect(settings, dirs);
        let canary = std::env::var(&settings.canary).ok();
        let g = Guard::new(&secrets, canary.as_deref(), settings.patterns);
        if let Some(m) = crate::metrics::Metrics::get() {
            m.guard_secrets.store(
                g.as_ref().map_or(0, |g| g.secrets) as u64,
                Ordering::Relaxed,
            );
        }
        g
    });
}

/// The variables to guard and their values, and the names of the ones too short to.
///
/// Where Laravel would read them: the process environment first, then each
/// application's `.env` for what the environment does not set.
pub fn collect(settings: &Settings, dirs: &[PathBuf]) -> (Vec<(String, String)>, Vec<String>) {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut short: Vec<String> = Vec::new();
    let mut take = |name: &str, value: &str, found: &mut Vec<(String, String)>| {
        if value.is_empty() || settings.canary == name {
            return;
        }
        if !(secret_name(name) || settings.env.iter().any(|n| n == name)) {
            return;
        }
        if values_of(name, value).iter().all(|v| v.len() < MIN_LEN) {
            if !short.iter().any(|s| s == name) {
                short.push(name.to_string());
            }
            return;
        }
        if !found.iter().any(|(n, v)| n == name && v == value) {
            found.push((name.to_string(), value.to_string()));
        }
    };
    for (k, v) in std::env::vars() {
        take(&k, &v, &mut found);
    }
    for d in dirs {
        let file = crate::doctor::read_env(&d.join(".env"));
        for (k, v) in &file {
            if std::env::var_os(k).is_none() {
                take(k, v, &mut found);
            }
        }
    }
    (found, short)
}

/// The application directories whose `.env` is read: `ASKR_APP_BASE`, the parent of
/// each docroot, and each application Askr runs.
pub fn env_dirs(config: &crate::server::Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |p: &Path| {
        if !p.as_os_str().is_empty() && !dirs.iter().any(|d| d == p) {
            dirs.push(p.to_path_buf());
        }
    };
    if let Some(base) = std::env::var_os("ASKR_APP_BASE") {
        add(Path::new(&base));
    }
    if let Some(p) = config.docroot.parent() {
        add(p);
    }
    for s in &config.sites {
        if let Some(p) = s.docroot.parent() {
            add(p);
        }
    }
    for a in &config.apps {
        add(&a.dir);
    }
    dirs
}

/// Put the canary in the environment, where every worker and every application Askr
/// starts inherits it. In the master, before anything forks or starts a thread. Leaves
/// a value that is already set alone, so an operator can choose one.
pub fn plant_canary(settings: &Settings) {
    if !settings.enabled || std::env::var_os(&settings.canary).is_some() {
        return;
    }
    let mut raw = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut raw))
        .is_ok();
    if !ok {
        tracing::warn!("output guard: no randomness for a canary; running without one");
        return;
    }
    let value: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    // SAFETY (of the call's contract): the master is single-threaded here.
    std::env::set_var(&settings.canary, format!("askr-canary-{value}"));
}

/// Say at startup what is guarded — names only — and what is not.
pub fn describe(settings: &Settings, dirs: &[PathBuf]) {
    if !settings.enabled {
        return;
    }
    let (found, short) = collect(settings, dirs);
    let mut names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
    names.dedup();
    tracing::info!(
        secrets = %names.join(", "),
        canary = %settings.canary,
        patterns = settings.patterns,
        "output guard: responses that contain these are withheld"
    );
    if !short.is_empty() {
        tracing::warn!(
            variables = %short.join(", "),
            min_len = MIN_LEN,
            "output guard: these are too short to guard without failing ordinary pages"
        );
    }
    for n in &settings.env {
        if !found.iter().any(|(f, _)| f == n) && !short.contains(n) {
            tracing::warn!(variable = %n, "output guard: output_guard_env names a variable \
                that is not set");
        }
    }
}

/// Count and log a withheld response.
pub fn report(hit: &Hit, host: &str, path: &str, streamed: bool) {
    if let Some(m) = crate::metrics::Metrics::get() {
        m.guard_blocked.fetch_add(1, Ordering::Relaxed);
        if hit.canary {
            m.guard_canary.fetch_add(1, Ordering::Relaxed);
        }
    }
    if hit.canary {
        tracing::error!(
            host,
            path,
            streamed,
            "output guard: the CANARY was in a response — something printed the whole \
             environment. Withheld; find out what did"
        );
    } else {
        tracing::error!(host, path, streamed, secret = %hit.what,
            "output guard: a secret was in a response. Withheld");
    }
}

/// An upstream response the guard cannot read (its body is compressed).
pub fn note_unscanned() {
    if let Some(m) = crate::metrics::Metrics::get() {
        m.guard_unscanned.fetch_add(1, Ordering::Relaxed);
    }
}

/// A response body scanned as it streams. On a hit it fails the transfer instead of
/// sending the chunk: the client sees a truncated response, not the secret.
pub struct GuardBody<B> {
    inner: B,
    guard: &'static Guard,
    scan: Stream,
    host: String,
    path: String,
    done: bool,
}

impl<B> GuardBody<B> {
    pub fn new(inner: B, guard: &'static Guard, host: String, path: String) -> Self {
        GuardBody {
            inner,
            guard,
            scan: Stream::default(),
            host,
            path,
            done: false,
        }
    }
}

impl<B> Body for GuardBody<B>
where
    B: Body<Data = Bytes, Error = std::io::Error> + Unpin,
{
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    if let Some(hit) = this.scan.feed(this.guard, data) {
                        this.done = true;
                        report(&hit, &this.host, &this.path, true);
                        return Poll::Ready(Some(Err(std::io::Error::other(
                            "output guard withheld the rest of this response",
                        ))));
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "base64:2fl+Ktvkfl+Fuz4Qp/A75G2RTiWVA/ZoKZvp6fiiM10=";

    fn guard() -> Guard {
        Guard::new(
            &[
                ("APP_KEY".into(), KEY.into()),
                ("DB_PASSWORD".into(), "correct-horse-battery".into()),
            ],
            Some("askr-canary-0123456789abcdef"),
            true,
        )
        .unwrap()
    }

    #[test]
    fn a_secret_is_found_in_the_forms_an_application_prints_it_in() {
        let g = guard();
        for body in [
            format!("<pre>{KEY}</pre>"),
            // json_encode escapes the slashes in a base64 key.
            format!("{{\"key\":\"{}\"}}", KEY.replace('/', "\\/")),
            // Only the key material, without the prefix.
            format!("key={}", &KEY[7..]),
        ] {
            assert_eq!(g.scan(body.as_bytes()).unwrap().what, "APP_KEY", "{body}");
        }
        assert_eq!(
            g.scan(b"pw: correct-horse-battery").unwrap().what,
            "DB_PASSWORD"
        );
        let hit = g.scan(b"ASKR_CANARY=askr-canary-0123456789abcdef").unwrap();
        assert!(hit.canary);
        assert_eq!(g.scan(b"<html>an ordinary page</html>"), None);
    }

    #[test]
    fn a_short_value_is_not_guarded() {
        let g = Guard::new(&[("DB_PASSWORD".into(), "secret".into())], None, false);
        assert!(g.is_none(), "nothing long enough to guard");
    }

    #[test]
    fn names_that_are_public_by_design_are_not_secrets() {
        for n in [
            "APP_KEY",
            "ASKR_ADMIN_TOKEN",
            "DB_PASSWORD",
            "PUSHER_APP_SECRET",
            "STRIPE_SECRET",
            "AWS_SECRET_ACCESS_KEY",
            "JWT_PRIVATE_KEY",
        ] {
            assert!(secret_name(n), "{n}");
        }
        for n in [
            "STRIPE_KEY",
            "PUSHER_APP_KEY",
            "VITE_PUSHER_APP_SECRET",
            "GOOGLE_MAPS_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "APP_NAME",
        ] {
            assert!(!secret_name(n), "{n}");
        }
    }

    #[test]
    fn a_pattern_needs_its_whole_shape() {
        let g = guard();
        let live = format!("token \"sk_live_{}\"", "a1B2".repeat(7));
        assert_eq!(
            g.scan(live.as_bytes()).unwrap().what,
            "Stripe live secret key"
        );
        // Too short to be one, or part of a longer word.
        assert_eq!(g.scan(b"see sk_live_abc in the docs"), None);
        let inside = format!("xsk_live_{}", "a1B2".repeat(7));
        assert_eq!(g.scan(inside.as_bytes()), None);
        assert!(g.scan(b"-----BEGIN RSA PRIVATE KEY-----\nMIIE").is_some());
    }

    #[test]
    fn a_secret_split_between_chunks_is_still_found() {
        let g = guard();
        let body = format!("{}{KEY}{}", "x".repeat(5000), "y".repeat(300));
        for cut in [1, 4999, 5003, 5020, 5040, 5100] {
            let mut s = Stream::default();
            let (a, b) = body.as_bytes().split_at(cut);
            let hit = s.feed(&g, a).or_else(|| s.feed(&g, b));
            assert_eq!(
                hit.map(|h| h.what).as_deref(),
                Some("APP_KEY"),
                "cut at {cut}"
            );
        }
        // A pattern whose tail arrives in the next chunk.
        let mut s = Stream::default();
        assert_eq!(s.feed(&g, b"key: sk_live_a1B2a1"), None);
        assert!(s.feed(&g, b"B2a1B2a1B2a1B2a1B2a1B2 end").is_some());
    }

    #[test]
    fn printed_forms_cover_json_and_html() {
        let forms = printed_forms("a/b\"c'd<e");
        assert!(forms.contains(&"a\\/b\\\"c'd<e".to_string()));
        assert!(forms.contains(&"a/b&quot;c&#039;d&lt;e".to_string()));
    }
}
