use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use http::{HeaderName, HeaderValue};
use sha2::{Digest, Sha256};

/// Strict policy with a per-response nonce: only your own files, and inline scripts that
/// carry the nonce, run. `{nonce}` is replaced on every response.
pub const NONCE_CSP: &str = "default-src 'self'; script-src 'self' 'nonce-{nonce}'; style-src 'self'; \
img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; \
base-uri 'none'; form-action 'self'";

const PLACEHOLDER: &str = "{nonce}";

/// The nonce for this response, in the request's extensions (and an axum extractor with the
/// `axum` feature).
///
/// Write it into every inline script: `<script nonce="{{ nonce }}">`. The random value is
/// drawn the first time it is read, by your handler or, for an HTML response, by the
/// layer; JSON, assets and redirects never pay for one.
#[derive(Clone, Default)]
pub struct CspNonce(Arc<OnceLock<Box<str>>>);

impl CspNonce {
    /// A nonce whose value is drawn on first use.
    #[must_use]
    pub fn new() -> Self {
        CspNonce::default()
    }

    /// The value to put in `nonce="..."`: 128 random bits, base64.
    ///
    /// # Panics
    /// If the operating system has no random source.
    pub fn as_str(&self) -> &str {
        self.0.get_or_init(|| {
            let mut bytes = [0u8; 16];
            getrandom::getrandom(&mut bytes).expect("the operating system's random source");
            base64::engine::general_purpose::STANDARD.encode(bytes).into_boxed_str()
        })
    }
}

impl PartialEq for CspNonce {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CspNonce {}

impl AsRef<str> for CspNonce {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<CspNonce> for String {
    fn from(n: CspNonce) -> Self {
        n.as_str().to_owned()
    }
}

impl fmt::Debug for CspNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CspNonce(..)")
    }
}

impl fmt::Display for CspNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a policy is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CspMode {
    /// `Content-Security-Policy`: the browser blocks violations.
    Enforce,
    /// `Content-Security-Policy-Report-Only`: the browser only reports them. Use it to
    /// learn what a stricter policy would break before switching it on.
    ReportOnly,
}

impl CspMode {
    fn header(self) -> HeaderName {
        match self {
            CspMode::Enforce => http::header::CONTENT_SECURITY_POLICY,
            CspMode::ReportOnly => http::header::CONTENT_SECURITY_POLICY_REPORT_ONLY,
        }
    }
}

/// A policy template with `{nonce}` placeholders, split once so each response only joins.
#[derive(Debug, Clone)]
pub(crate) struct NoncePolicy {
    parts: Vec<String>,
    mode: CspMode,
}

impl NoncePolicy {
    pub(crate) fn new(template: &str, mode: CspMode) -> Option<Self> {
        let policy = NoncePolicy { parts: template.split(PLACEHOLDER).map(str::to_owned).collect(), mode };
        policy.value("AAAAAAAAAAAAAAAAAAAAAA==").map(|_| policy)
    }

    pub(crate) fn header(&self) -> HeaderName {
        self.mode.header()
    }

    pub(crate) fn value(&self, nonce: &str) -> Option<HeaderValue> {
        let len = self.parts.iter().map(String::len).sum::<usize>() + nonce.len() * (self.parts.len() - 1);
        let mut out = Vec::with_capacity(len);
        for (i, part) in self.parts.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(nonce.as_bytes());
            }
            out.extend_from_slice(part.as_bytes());
        }
        HeaderValue::from_bytes(&out).ok()
    }
}

// ── Violation reports ───────────────────────────────────────────────────────

/// What to do with one violation report, from [`ReportCollector::ingest`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Report {
    /// First time this violation is seen in the window: log `body`.
    New {
        /// The report as received, capped, with control characters escaped (safe to log
        /// on one line).
        body: String,
    },
    /// Seen again after its window ended: log `body`, and that it happened `repeats` more
    /// times in the window before.
    Returned {
        /// The report as received, capped and escaped.
        body: String,
        /// How many repeats the previous window absorbed.
        repeats: u64,
    },
    /// Already logged in this window; counted, nothing to log.
    Repeat,
    /// More new violations this window than the cap allows: nothing to log. A flood of
    /// made-up reports ends here instead of in your log.
    Dropped,
    /// Not a CSP report anyone could group; log it once per window, it may matter.
    Unreadable {
        /// The body as received, capped and escaped.
        body: String,
    },
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Violation(String, String, String),
    Junk([u8; 16]),
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Receives CSP violation reports without letting them flood a log.
///
/// A strict policy trips on the same inline script on every page view; logged raw, the one
/// report that matters (an unknown host, a library reaching `eval`) is buried in minutes.
/// Each distinct violation (directive, blocked resource, page without its query string) is
/// logged once per window and counted after that. Unreadable bodies are grouped by their
/// opening bytes. Bodies are capped and escaped, the number of tracked violations is
/// bounded, and so is the number of new ones logged per window.
///
/// Understands both `application/csp-report` and the Reporting API's `csp-violation`.
/// Cap the request body before it gets here (8 KiB is plenty).
pub struct ReportCollector {
    window: Duration,
    max_tracked: usize,
    max_new: u32,
    max_body: usize,
    clock: Clock,
    state: Mutex<State>,
}

struct State {
    seen: HashMap<Key, (Instant, u64)>,
    window_start: Option<Instant>,
    new_in_window: u32,
}

impl fmt::Debug for ReportCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReportCollector")
            .field("window", &self.window)
            .field("max_tracked", &self.max_tracked)
            .field("max_new", &self.max_new)
            .finish_non_exhaustive()
    }
}

impl Default for ReportCollector {
    /// One-hour window, 2,000 tracked, 200 new per window, 8 KiB bodies.
    fn default() -> Self {
        ReportCollector::new(Duration::from_secs(3600))
    }
}

impl ReportCollector {
    /// Each violation is logged once per `window`.
    #[must_use]
    pub fn new(window: Duration) -> Self {
        ReportCollector {
            window,
            max_tracked: 2000,
            max_new: 200,
            max_body: 8192,
            clock: Arc::new(Instant::now),
            state: Mutex::new(State { seen: HashMap::new(), window_start: None, new_in_window: 0 }),
        }
    }

    /// How many distinct violations to remember (the oldest is dropped beyond it).
    #[must_use]
    pub fn max_tracked(mut self, n: usize) -> Self {
        self.max_tracked = n.max(1);
        self
    }

    /// How many new violations to log per window, at most.
    #[must_use]
    pub fn max_new_per_window(mut self, n: u32) -> Self {
        self.max_new = n.max(1);
        self
    }

    /// Replace the clock (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Classify one report body.
    #[must_use]
    pub fn ingest(&self, body: &[u8]) -> Report {
        let capped = &body[..body.len().min(self.max_body)];
        let raw = String::from_utf8_lossy(capped);
        let key = identity(&raw).unwrap_or_else(|| {
            let digest = Sha256::digest(&capped[..capped.len().min(256)]);
            let mut k = [0u8; 16];
            k.copy_from_slice(&digest[..16]);
            Key::Junk(k)
        });
        let now = (self.clock)();
        let mut s = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.window_start.map_or(true, |w| now.saturating_duration_since(w) >= self.window) {
            s.window_start = Some(now);
            s.new_in_window = 0;
        }
        let previous = s.seen.get(&key).copied();
        if let Some((first, count)) = previous {
            if now.saturating_duration_since(first) < self.window {
                s.seen.insert(key, (first, count + 1));
                return Report::Repeat;
            }
        }
        if s.new_in_window >= self.max_new {
            return Report::Dropped;
        }
        s.new_in_window += 1;
        if previous.is_none() && s.seen.len() >= self.max_tracked {
            if let Some(oldest) = s.seen.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                s.seen.remove(&oldest);
            }
        }
        let junk = matches!(key, Key::Junk(_));
        s.seen.insert(key, (now, 0));
        drop(s);
        let body = escape(&raw);
        match previous {
            _ if junk => Report::Unreadable { body },
            Some((_, repeats)) if repeats > 0 => Report::Returned { body, repeats },
            _ => Report::New { body },
        }
    }
}

/// Control characters (newlines included) as `\u{..}`, so one report is one log line.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn identity(text: &str) -> Option<Key> {
    let directive = json_str(text, "effective-directive")
        .or_else(|| json_str(text, "violated-directive"))
        .or_else(|| json_str(text, "effectiveDirective"))?;
    let blocked = json_str(text, "blocked-uri").or_else(|| json_str(text, "blockedURL")).unwrap_or_default();
    let page = json_str(text, "document-uri").or_else(|| json_str(text, "documentURL")).unwrap_or_default();
    let page = page.split(['?', '#']).next().unwrap_or_default().to_owned();
    Some(Key::Violation(directive, blocked, page))
}

/// The string value of the first `"key": "..."` in a JSON text that is followed by a
/// colon (enough to group reports; a value that happens to equal the key is skipped).
fn json_str(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut from = 0;
    while let Some(at) = text[from..].find(&needle) {
        from += at + needle.len();
        let rest = text[from..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else { continue };
        let rest = rest.trim_start().strip_prefix('"')?;
        return read_string(rest);
    }
    None
}

fn read_string(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}
