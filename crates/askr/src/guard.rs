//! Output guard: the application's own secrets never leave in a response.
//!
//! Every byte PHP or an upstream sends passes through Askr before it reaches the network,
//! so Askr can look for what must never be in it: the values of the application's
//! secrets (`APP_KEY`, `DB_PASSWORD`, `*_SECRET`, …), read from its environment and its
//! `.env`, and a canary — a value Askr plants in the environment that nothing has a
//! reason to print. A buffered response that contains one becomes a 500 before a byte of
//! it leaves; a streamed one is cut off before it, because its status and headers are
//! already on the wire — and an end of a chunk that could be the start of one waits for
//! the next chunk to show whether it is.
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
use std::sync::{Arc, OnceLock, RwLock};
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

const PUBLIC: [&str; 6] = [
    "VITE_",
    "MIX_",
    "NEXT_PUBLIC_",
    "NUXT_PUBLIC_",
    "REACT_APP_",
    "PUBLIC_",
];

/// Is a variable with this name a secret by its name alone?
///
/// Deliberately narrow. `*_KEY`, `*_API_KEY` and `*_TOKEN` are left out because some are
/// public by design and printed on every page (Stripe's publishable `STRIPE_KEY`, a maps
/// key, `PUSHER_APP_KEY`), and a guard that 500s every page gets turned off. Those go in
/// `output_guard_env` by name.
pub fn secret_name(name: &str) -> bool {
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

/// Is this a variable that holds a URL or DSN (`DATABASE_URL`, `REDIS_URL`, `MAIL_URL`,
/// `MONGODB_URI`, `SENTRY_DSN`)? Only the password in it is a secret: the rest is a host
/// name, and `APP_URL` is printed on every page.
fn url_name(name: &str) -> bool {
    !PUBLIC.iter().any(|p| name.starts_with(p))
        && (name.ends_with("_URL") || name.ends_with("_URI") || name.ends_with("_DSN"))
}

/// The password in `scheme://user:password@host/…`, if there is one. Read the way PHP's
/// `parse_url` and the URL standard read it: the host part ends at the first `/`, `?` or
/// `#`, and the last `@` in it ends the password, which may hold `@` and `:` unencoded.
fn url_password(value: &str) -> Option<&str> {
    let rest = &value[value.find("://")? + 3..];
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let userinfo = &authority[..authority.rfind('@')?];
    let (_, password) = userinfo.split_once(':')?;
    Some(password).filter(|p| !p.is_empty())
}

/// `%XX` decoded, as the driver that reads the URL sees the password; `None` when there
/// is nothing to decode or the result is not text.
fn percent_decoded(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).and_then(|c| hex(*c)),
            b.get(i + 2).and_then(|c| hex(*c)),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().filter(|d| d != v)
}

/// The values one variable holds that are worth guarding: `APP_KEY` also without its
/// `base64:` prefix, `APP_PREVIOUS_KEYS` each of its comma-separated keys, a URL's or
/// DSN's password as written and decoded — and nothing of a URL without one.
fn values_of(name: &str, value: &str) -> Vec<String> {
    if url_name(name) {
        let Some(p) = url_password(value.trim()) else {
            return Vec::new();
        };
        let mut out = vec![p.to_string()];
        out.extend(percent_decoded(p));
        return out;
    }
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
    /// The same needles in a SIMD searcher (Teddy), for where the first of them starts.
    /// A body without any of them, which is nearly every body, is passed in that one
    /// pass: 16 µs for 200 KB of JSON, against 180 for the automaton, whose own choice of
    /// prefilter, for a few needles that start with common letters, finds candidates
    /// nearly everywhere. `None` where this CPU has no Teddy.
    first: Option<aho_corasick::packed::Searcher>,
    labels: Vec<Label>,
    /// Bytes a stream must carry over from one chunk to the next so that a match split
    /// between them is still found.
    carry: usize,
    /// Every needle, sorted: what a stream's end could be the start of.
    sorted: Vec<Vec<u8>>,
    longest: usize,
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
        let first = aho_corasick::packed::Config::new()
            .match_kind(aho_corasick::packed::MatchKind::LeftmostFirst)
            .builder()
            .extend(&needles)
            .build();
        let mut sorted: Vec<Vec<u8>> = needles.into_iter().map(String::into_bytes).collect();
        sorted.sort();
        sorted.dedup();
        Some(Guard {
            ac,
            first,
            labels,
            carry: longest + PATTERN_TAIL,
            sorted,
            longest,
            secrets: names.len(),
        })
    }

    /// The first thing in `hay` that must not leave. A pattern whose tail runs past the
    /// end of `hay` does not count: in a whole body it was not a key.
    pub fn scan(&self, hay: &[u8]) -> Option<Hit> {
        self.scan_inner(hay, None).0
    }

    /// The first hit, else where the first pattern starts that needs bytes `hay` does not
    /// have yet. `before` is the byte that came just before `hay`, when a stream has
    /// dropped it: whether a pattern at the very start begins a word depends on it.
    fn scan_inner(&self, hay: &[u8], before: Option<u8>) -> (Option<Hit>, Option<usize>) {
        // No needle starts before the leftmost match, so the overlapping search, which
        // reports every match, starts there.
        let start = match &self.first {
            Some(first) => match first.find(hay) {
                Some(m) => m.start(),
                None => return (None, None),
            },
            None => 0,
        };
        let mut incomplete: Option<usize> = None;
        let from = aho_corasick::Input::new(hay).span(start..hay.len());
        for m in self.ac.find_overlapping_iter(from) {
            let label = &self.labels[m.pattern().as_usize()];
            match label {
                Label::Secret(name) => {
                    return (
                        Some(Hit {
                            what: name.clone(),
                            canary: false,
                        }),
                        None,
                    )
                }
                Label::Canary => {
                    return (
                        Some(Hit {
                            what: "canary".into(),
                            canary: true,
                        }),
                        None,
                    )
                }
                Label::Pattern(p) => match judge(p, hay, m.start(), m.end(), before) {
                    Verdict::Hit => {
                        return (
                            Some(Hit {
                                what: p.name.into(),
                                canary: false,
                            }),
                            None,
                        )
                    }
                    Verdict::Incomplete => {
                        incomplete = Some(incomplete.map_or(m.start(), |i| i.min(m.start())))
                    }
                    Verdict::No => {}
                },
            }
        }
        (None, incomplete)
    }

    /// Where the longest end of `hay` that could be the start of a needle begins
    /// (`hay.len()` when none could).
    fn open_from(&self, hay: &[u8]) -> usize {
        let from = hay.len().saturating_sub(self.longest);
        (from..hay.len())
            .find(|&s| {
                let end = &hay[s..];
                let i = self.sorted.partition_point(|n| n.as_slice() < end);
                self.sorted.get(i).is_some_and(|n| n.starts_with(end))
            })
            .unwrap_or(hay.len())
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
fn judge(p: &Pattern, hay: &[u8], start: usize, end: usize, before: Option<u8>) -> Verdict {
    let prev = if start > 0 {
        Some(hay[start - 1])
    } else {
        before
    };
    if prev.is_some_and(token_char) && p.min > 0 {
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
/// next, so that a value split between two is still found, and holds back an end that
/// could be the start of one until the next chunk shows whether it is.
#[derive(Default)]
pub struct Stream {
    /// The end of what came before, enough to complete a match that began in it.
    tail: Vec<u8>,
    /// How many bytes at the end of `tail` are not sent yet.
    held: usize,
    /// The byte before `tail`, dropped with what came before it. A key's prefix right
    /// after it is inside a word (`foo_sk_live_…`) only if that byte says so; without it,
    /// a cut that fell between `_` and `sk_live_` made an identifier look like a key.
    before: Option<u8>,
}

impl Stream {
    /// Scan the next chunk: what may be sent now (perhaps nothing), or what it held.
    pub fn feed(&mut self, g: &Guard, chunk: &Bytes) -> Result<Bytes, Hit> {
        let mut window = std::mem::take(&mut self.tail);
        let sent = window.len() - self.held;
        window.extend_from_slice(chunk);
        let (hit, incomplete) = g.scan_inner(&window, self.before);
        if let Some(hit) = hit {
            return Err(hit);
        }
        // Not sent yet: an end that could be a needle's start, and a pattern that needs
        // more bytes to be judged. Both start at or after what an earlier chunk held.
        let open = g
            .open_from(&window)
            .min(incomplete.unwrap_or(usize::MAX))
            .max(sent);
        let out = if self.held == 0 {
            chunk.slice(..open - sent)
        } else {
            Bytes::copy_from_slice(&window[sent..open])
        };
        self.held = window.len() - open;
        // Keep enough to complete anything that started near the end. A value found
        // again in the next window would already have been reported in this one.
        let keep = window.len().min(g.carry.max(self.held));
        let cut = window.len() - keep;
        if cut > 0 {
            self.before = Some(window[cut - 1]);
        }
        window.drain(..cut);
        self.tail = window;
        Ok(out)
    }

    /// The body ended: what was held is not a secret after all.
    pub fn finish(&mut self) -> Bytes {
        let rest = Bytes::copy_from_slice(&self.tail[self.tail.len() - self.held..]);
        self.held = 0;
        rest
    }

    fn holds(&self) -> bool {
        self.held > 0
    }
}

// --- the worker's guard -----------------------------------------------------------------

/// Where the values to guard come from.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    /// Application directories whose `.env` is read.
    pub dirs: Vec<PathBuf>,
    /// `env` of each `[server.app]` / `[site.app]`: Askr gives it to the application's
    /// processes, so the application can print it like any other.
    pub env: Vec<(String, String)>,
}

/// This process's guard, and the count of application swaps it was built at.
struct Current {
    guard: Option<Arc<Guard>>,
    swaps: u64,
}

static GUARD: RwLock<Current> = RwLock::new(Current {
    guard: None,
    swaps: 0,
});
static SOURCES: OnceLock<(Settings, Sources)> = OnceLock::new();

/// The guard this process uses, if the output guard is on and has anything to guard.
///
/// Rebuilt when an application Askr runs has started a new build since: it read its
/// `.env` as it started, and the workers that check its responses did not roll with it.
pub fn get() -> Option<Arc<Guard>> {
    let (settings, _) = SOURCES.get()?;
    if !settings.enabled {
        return None;
    }
    let swaps = crate::managed::swaps();
    {
        let cur = GUARD.read().unwrap_or_else(|e| e.into_inner());
        if cur.swaps == swaps {
            return cur.guard.clone();
        }
    }
    let mut cur = GUARD.write().unwrap_or_else(|e| e.into_inner());
    if cur.swaps != swaps {
        cur.guard = build();
        cur.swaps = swaps;
        tracing::debug!("output guard: rebuilt after an application started a new build");
    }
    cur.guard.clone()
}

/// Build this process's guard. Each worker does it when it starts, so a deploy that
/// changes `.env` is guarded with the new values once the workers have rolled; [`get`]
/// builds it again when an application Askr runs starts a new build without them.
pub fn init(settings: &Settings, sources: Sources) {
    if SOURCES.set((settings.clone(), sources)).is_err() || !settings.enabled {
        return;
    }
    let mut cur = GUARD.write().unwrap_or_else(|e| e.into_inner());
    cur.swaps = crate::managed::swaps();
    cur.guard = build();
}

fn build() -> Option<Arc<Guard>> {
    let (settings, sources) = SOURCES.get()?;
    let (secrets, _) = collect(settings, sources);
    let canary = std::env::var(&settings.canary).ok();
    let g = Guard::new(&secrets, canary.as_deref(), settings.patterns);
    if let Some(m) = crate::metrics::Metrics::get() {
        m.guard_secrets.store(
            g.as_ref().map_or(0, |g| g.secrets) as u64,
            Ordering::Relaxed,
        );
    }
    g.map(Arc::new)
}

/// The variables to guard and their values, and the names of the ones too short to.
///
/// Where Laravel would read them: the process environment first, then each
/// application's `.env` for what the environment does not set; and what Askr adds to
/// the environment of the applications it runs.
pub fn collect(settings: &Settings, sources: &Sources) -> (Vec<(String, String)>, Vec<String>) {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut short: Vec<String> = Vec::new();
    let mut take = |name: &str, value: &str, found: &mut Vec<(String, String)>| {
        if value.is_empty() || settings.canary == name {
            return;
        }
        if !(secret_name(name) || url_name(name) || settings.env.iter().any(|n| n == name)) {
            return;
        }
        let values = values_of(name, value);
        if values.is_empty() {
            return;
        }
        if values.iter().all(|v| v.len() < MIN_LEN) {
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
    // Each `.env` as well as the environment, even where a name is in both: an app whose
    // `.env` says otherwise prints its own value, and with several sites one environment
    // variable must not hide every site's `DB_PASSWORD` but the first.
    for d in &sources.dirs {
        let file = crate::doctor::read_env(&d.join(".env"));
        for (k, v) in &file {
            take(k, v, &mut found);
        }
    }
    for (k, v) in &sources.env {
        take(k, v, &mut found);
    }
    (found, short)
}

/// Where the values come from: the `.env` of `ASKR_APP_BASE`, of the parent of each
/// docroot and of each application Askr runs, and those applications' `env`.
pub fn sources(config: &crate::server::Config) -> Sources {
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
    let env = config
        .apps
        .iter()
        .flat_map(|a| a.env.iter().cloned())
        .collect();
    Sources { dirs, env }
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
pub fn describe(settings: &Settings, sources: &Sources) {
    if !settings.enabled {
        return;
    }
    let (found, short) = collect(settings, sources);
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
/// sending the chunk: the client sees a truncated response, not the secret, nor the
/// start of it — an end of a chunk that could begin one waits for the next chunk.
pub struct GuardBody<B> {
    inner: B,
    guard: Arc<Guard>,
    scan: Stream,
    host: String,
    path: String,
    done: bool,
    /// Trailers, sent after what was held.
    trailers: Option<Frame<Bytes>>,
    /// Says what was withheld: [`report`], unless the egress proxy says it its own way.
    report: fn(&Hit, &str, &str, bool),
}

impl<B> GuardBody<B> {
    pub fn new(inner: B, guard: Arc<Guard>, host: String, path: String) -> Self {
        GuardBody {
            inner,
            guard,
            scan: Stream::default(),
            host,
            path,
            done: false,
            trailers: None,
            report,
        }
    }

    pub fn reporting(mut self, report: fn(&Hit, &str, &str, bool)) -> Self {
        self.report = report;
        self
    }

    fn withhold(&mut self, hit: &Hit) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        self.done = true;
        (self.report)(hit, &self.host, &self.path, true);
        Poll::Ready(Some(Err(std::io::Error::other(
            "output guard withheld the rest of this response",
        ))))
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
        loop {
            if let Some(t) = this.trailers.take() {
                return Poll::Ready(Some(Ok(t)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            let frame = match std::task::ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
                Some(Ok(frame)) => frame,
                Some(Err(e)) => return Poll::Ready(Some(Err(e))),
                None => {
                    this.done = true;
                    let rest = this.scan.finish();
                    if rest.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Frame::data(rest))));
                }
            };
            match frame.into_data() {
                Ok(data) => match this.scan.feed(&this.guard, &data) {
                    Err(hit) => return this.withhold(&hit),
                    // All of it held: wait for the next chunk.
                    Ok(out) if out.is_empty() => continue,
                    Ok(out) => return Poll::Ready(Some(Ok(Frame::data(out)))),
                },
                Err(frame) => {
                    if let Some(hit) = frame
                        .trailers_ref()
                        .and_then(|t| this.guard.scan_header_map(t))
                    {
                        return this.withhold(&hit);
                    }
                    let rest = this.scan.finish();
                    if rest.is_empty() {
                        return Poll::Ready(Some(Ok(frame)));
                    }
                    this.trailers = Some(frame);
                    return Poll::Ready(Some(Ok(Frame::data(rest))));
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.trailers.is_none() && (self.done || (self.inner.is_end_stream() && !self.scan.holds()))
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

    /// The fast pass only finds where the first needle starts. Whatever starts there or
    /// after it, overlapping it or sharing its start, is still found.
    #[test]
    fn a_secret_behind_or_inside_a_harmless_match_is_found() {
        let g = guard();
        // A key's prefix too short to be a key, then the secret.
        let body = format!("sk_live_x and then {KEY}");
        assert_eq!(g.scan(body.as_bytes()).unwrap().what, "APP_KEY");
        // A canary that starts inside the first part of a secret.
        let body = format!("{}askr-canary-0123456789abcdef", &KEY[..20]);
        assert!(g.scan(body.as_bytes()).unwrap().canary);
        assert_eq!(g.scan(b"sk_live_x, ghp_y, nothing else"), None);
        // A secret that starts with a pattern's prefix, at the same place, too short for
        // the pattern: only the secret can match there.
        let token = "ghp_abcdefghijklmnop";
        let gh = Guard::new(&[("GH_TOKEN".into(), token.into())], None, true).unwrap();
        let body = format!("x{token}y");
        assert_eq!(gh.scan(body.as_bytes()).unwrap().what, "GH_TOKEN");
    }

    /// A key's prefix inside an identifier is not a key, wherever the stream's chunks
    /// happen to split it: the byte before a cut is remembered.
    #[test]
    fn an_identifier_is_not_a_key_whatever_the_chunks() {
        let g = guard();
        let body = format!(
            "{}foo_sk_live_{}{}",
            "x".repeat(200),
            "a".repeat(40),
            "y".repeat(100)
        );
        assert_eq!(g.scan(body.as_bytes()), None, "the whole body is clean");
        let b = Bytes::from(body);
        for i in 1..b.len() {
            for j in (i + 1..b.len()).step_by(3).take(80) {
                let mut s = Stream::default();
                let r = s
                    .feed(&g, &b.slice(..i))
                    .and_then(|_| s.feed(&g, &b.slice(i..j)))
                    .and_then(|_| s.feed(&g, &b.slice(j..)));
                assert!(r.is_ok(), "cut at {i} and {j}: {:?}", r.err());
            }
        }
        // A real key after a word boundary is still found across the same cuts.
        let key = format!(
            "{} sk_live_{}{}",
            "x".repeat(200),
            "a".repeat(40),
            "y".repeat(10)
        );
        let b = Bytes::from(key);
        for i in 1..b.len() {
            let mut s = Stream::default();
            let r = s
                .feed(&g, &b.slice(..i))
                .and_then(|_| s.feed(&g, &b.slice(i..)));
            assert!(r.is_err(), "the key was missed with a cut at {i}");
        }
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

    /// Feed `chunks` to a stream: what it sent, and what it found.
    fn stream(g: &Guard, chunks: &[&[u8]]) -> (Vec<u8>, Option<Hit>) {
        let mut s = Stream::default();
        let mut sent = Vec::new();
        for c in chunks {
            match s.feed(g, &Bytes::copy_from_slice(c)) {
                Ok(out) => sent.extend_from_slice(&out),
                Err(hit) => return (sent, Some(hit)),
            }
        }
        sent.extend_from_slice(&s.finish());
        (sent, None)
    }

    #[test]
    fn a_secret_split_between_chunks_is_found_and_none_of_it_sent() {
        let g = guard();
        let body = format!("{}{KEY}{}", "x".repeat(5000), "y".repeat(300));
        for cut in [1, 4999, 5000, 5001, 5003, 5007, 5020, 5040, 5100] {
            let (a, b) = body.as_bytes().split_at(cut);
            let (sent, hit) = stream(&g, &[a, b]);
            assert_eq!(
                hit.map(|h| h.what).as_deref(),
                Some("APP_KEY"),
                "cut at {cut}"
            );
            assert!(
                sent.iter().all(|&b| b == b'x'),
                "cut at {cut}: sent {:?}",
                String::from_utf8_lossy(&sent[sent.len().saturating_sub(20)..])
            );
        }
        // A pattern whose tail arrives in the next chunk: its prefix waits.
        let (sent, hit) = stream(&g, &[b"key: sk_live_a1B2a1", b"B2a1B2a1B2a1B2a1B2a1B2 end"]);
        assert!(hit.is_some());
        assert_eq!(sent, b"key: ");
    }

    #[test]
    fn a_stream_without_a_secret_is_sent_whole() {
        let g = guard();
        // Ends of chunks that could start a secret, and turn out not to.
        let body = format!(
            "{} base64:not-the-key correct-horse sk_live_short -----BEGIN PUBLIC KEY----- end",
            "x".repeat(3000)
        );
        let bytes = body.as_bytes();
        for step in [1, 2, 7, 64, 1000, bytes.len()] {
            let chunks: Vec<&[u8]> = bytes.chunks(step).collect();
            let (sent, hit) = stream(&g, &chunks);
            assert_eq!(hit, None, "step {step}");
            assert_eq!(sent, bytes, "step {step}");
        }
        // Held to the very end: sent when the body ends.
        let (sent, hit) = stream(&g, &[b"page ", b"correct-horse"]);
        assert_eq!((sent.as_slice(), hit), (&b"page correct-horse"[..], None));
    }

    /// The body ends while bytes are held: they are sent before the end, and before the
    /// trailers.
    #[tokio::test]
    async fn a_guarded_body_sends_what_it_held_before_it_ends() {
        use http_body_util::BodyExt;
        struct Frames(std::collections::VecDeque<Frame<Bytes>>);
        impl Body for Frames {
            type Data = Bytes;
            type Error = std::io::Error;
            fn poll_frame(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
                Poll::Ready(self.0.pop_front().map(Ok))
            }
            fn is_end_stream(&self) -> bool {
                self.0.is_empty()
            }
        }
        let g = Arc::new(guard());
        let mut trailers = hyper::HeaderMap::new();
        trailers.insert("x-checksum", "abc".parse().unwrap());
        for with_trailers in [false, true] {
            let mut frames: std::collections::VecDeque<_> = [
                Frame::data(Bytes::from_static(b"one ")),
                Frame::data(Bytes::from_static(b"two correct-")),
            ]
            .into();
            if with_trailers {
                frames.push_back(Frame::trailers(trailers.clone()));
            }
            let body = GuardBody::new(Frames(frames), g.clone(), "h".into(), "/".into());
            let got = body.collect().await.unwrap();
            assert_eq!(got.trailers().is_some(), with_trailers);
            assert_eq!(&got.to_bytes()[..], b"one two correct-");
        }
    }

    /// What Askr gives an application it runs (`[site.app] env`) is guarded like its
    /// `.env`, by the same names.
    #[test]
    fn an_app_env_from_the_config_is_guarded() {
        let settings = Settings {
            enabled: true,
            canary: DEFAULT_CANARY.into(),
            ..Settings::default()
        };
        let sources = Sources {
            dirs: Vec::new(),
            env: vec![
                (
                    "STRIPE_WEBHOOK_SECRET".into(),
                    "whsec_from_the_config_0123".into(),
                ),
                ("APP_NAME".into(), "a name, not a secret at all".into()),
            ],
        };
        let (found, _) = collect(&settings, &sources);
        assert!(found
            .iter()
            .any(|(n, v)| n == "STRIPE_WEBHOOK_SECRET" && v == "whsec_from_the_config_0123"));
        assert!(!found.iter().any(|(n, _)| n == "APP_NAME"));
    }

    /// The password in a URL or DSN is guarded, as written and decoded; a URL without
    /// one is no secret and no warning.
    #[test]
    fn a_url_s_password_is_guarded() {
        let pw = "s3cr3t%2Fpassw0rd-for-redis";
        let sources = Sources {
            dirs: Vec::new(),
            env: vec![
                (
                    "DATABASE_URL".into(),
                    "postgres://app:correct-horse-battery-staple@db:5432/app".into(),
                ),
                ("REDIS_URL".into(), format!("redis://:{pw}@cache:6379/0")),
                (
                    "MAIL_URL".into(),
                    "smtp://mailer:p@ss:with-odd:chars-in-it@smtp.example.com:587".into(),
                ),
                ("APP_URL".into(), "https://shop.example.com".into()),
                (
                    "SENTRY_DSN".into(),
                    "https://abc@o0.ingest.sentry.io/1".into(),
                ),
                (
                    "VITE_API_URL".into(),
                    "https://u:a-public-value-in-js@api.example.com".into(),
                ),
            ],
        };
        let (found, short) = collect(&Settings::default(), &sources);
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["DATABASE_URL", "REDIS_URL", "MAIL_URL"]);
        assert!(short.is_empty(), "{short:?}");

        let g = Guard::new(&found, None, false).unwrap();
        for body in [
            "SQLSTATE[08006] connection to db failed: password correct-horse-battery-staple"
                .to_string(),
            format!("redis said NOAUTH for {pw}"),
            "auth with s3cr3t/passw0rd-for-redis failed".to_string(),
            "login p@ss:with-odd:chars-in-it refused".to_string(),
        ] {
            assert!(g.scan(body.as_bytes()).is_some(), "{body}");
        }
        assert_eq!(
            g.scan(b"<a href=\"https://shop.example.com\">shop</a> db:5432 app"),
            None
        );
        assert_eq!(url_password("https://host:443/@user"), None);
        assert_eq!(url_password("redis://cache:6379"), None);
    }

    /// An app's `.env` is guarded even where Askr's own environment has the same name with
    /// another value: that is how a second site's `DB_PASSWORD` would go unguarded.
    #[test]
    fn a_dot_env_value_is_guarded_beside_the_environment_s() {
        let dir = std::env::temp_dir().join(format!("askr-guard-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // PATH is always in the environment; named in `output_guard_env` it is guarded.
        std::fs::write(dir.join(".env"), "PATH=the-site-s-own-value-0123456789\n").unwrap();
        let settings = Settings {
            env: vec!["PATH".into()],
            ..Settings::default()
        };
        let sources = Sources {
            dirs: vec![dir.clone()],
            env: Vec::new(),
        };
        let (found, _) = collect(&settings, &sources);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(found
            .iter()
            .any(|(n, v)| n == "PATH" && v == "the-site-s-own-value-0123456789"));
        let env = std::env::var("PATH").unwrap();
        if env.len() >= MIN_LEN {
            assert!(found.iter().any(|(n, v)| n == "PATH" && *v == env));
        }
    }

    #[test]
    fn printed_forms_cover_json_and_html() {
        let forms = printed_forms("a/b\"c'd<e");
        assert!(forms.contains(&"a\\/b\\\"c'd<e".to_string()));
        assert!(forms.contains(&"a/b&quot;c&#039;d&lt;e".to_string()));
    }
}
