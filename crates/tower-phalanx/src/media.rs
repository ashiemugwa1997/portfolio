//! Uploaded files served only to the people who should get them.
use http::header::{CONTENT_SECURITY_POLICY, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderMap, HeaderName, HeaderValue, Response};

use crate::paths::percent_encode;

/// Uploads a browser would run as a page on your own origin.
pub const ACTIVE_TYPES: &[&str] = &[
    ".html", ".htm", ".xhtml", ".xht", ".xhtm", ".shtml", ".shtm", ".svg", ".svgz", ".xml", ".xsl", ".xslt", ".mht",
    ".mhtml",
];

const DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2",
    "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Sent with active uploads: still displayed, but no script in them runs.
pub const SANDBOX_CSP: &str =
    "sandbox allow-same-origin allow-popups allow-popups-to-escape-sandbox; script-src 'none'; object-src 'none'";

/// The upload path relative to the media root, or `None` when it is empty, absolute, climbs
/// out with `..`, or holds anything a file system could read differently: a backslash, a
/// colon (Windows drives and streams), control characters, a segment ending in a dot or a
/// space, or a Windows device name (`CON`, `NUL`, `COM1`...). `a/./b/../c` becomes `a/c`.
///
/// Give it the path after percent-decoding (what your router hands you).
#[must_use]
pub fn clean_path(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains(['\\', ':']) || path.chars().any(char::is_control) {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s if s.ends_with(['.', ' ']) || is_device(s) => return None,
            s => out.push(s),
        }
    }
    (!out.is_empty()).then(|| out.join("/"))
}

fn is_device(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or_default().trim_end().to_ascii_lowercase();
    DEVICE_NAMES.contains(&stem.as_str())
}

/// The outcome for one upload request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MediaAccess {
    /// Bad path: answer 404.
    NotFound,
    /// Not signed in and not public: send to the sign-in page.
    SignIn,
    /// Send the file at this cleaned path.
    Serve(MediaFile),
}

/// A file the caller may have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    path: String,
}

impl MediaFile {
    /// The cleaned path relative to the media root.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether a browser would run it as a page.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let lower = self.path.to_ascii_lowercase();
        let lower = lower.trim_end_matches(['.', ' ']);
        ACTIVE_TYPES.iter().any(|ext| lower.ends_with(ext))
    }

    /// `nosniff` on every upload; the no-script sandbox on active ones.
    pub fn harden(&self, headers: &mut HeaderMap) {
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        if self.is_active() {
            headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(SANDBOX_CSP));
        }
    }

    /// An empty response that tells nginx to send the file from an `internal` location
    /// (`X-Accel-Redirect: <prefix>/<encoded path>`). The path is percent-encoded because
    /// nginx decodes it: a `?` or `#` in a name would otherwise cut it short.
    ///
    /// **nginx drops this response's other headers when it follows the redirect**, so the
    /// `nosniff` and sandbox headers must also be set in the internal location:
    ///
    /// ```nginx
    /// map $uri $upload_csp {
    ///     default "";
    ///     ~*\.(html?|xht(ml?)?|shtml?|svgz?|xml|xslt?|mht(ml)?)$ "sandbox allow-same-origin allow-popups allow-popups-to-escape-sandbox; script-src 'none'; object-src 'none'";
    /// }
    /// location /protected/ {
    ///     internal;
    ///     alias /srv/uploads/;
    ///     add_header X-Content-Type-Options nosniff always;
    ///     add_header Content-Security-Policy $upload_csp always;
    /// }
    /// ```
    ///
    /// Not behind nginx? Send the bytes yourself and call [`MediaFile::harden`] on the response.
    pub fn accel_response<B: Default>(&self, accel_prefix: &str) -> Response<B> {
        let mut res = Response::new(B::default());
        let target = format!("{}/{}", accel_prefix.trim_end_matches('/'), percent_encode(&self.path, true));
        res.headers_mut().insert(
            HeaderName::from_static("x-accel-redirect"),
            HeaderValue::from_str(&target).expect("percent-encoded"),
        );
        self.harden(res.headers_mut());
        res
    }
}

/// Who may fetch uploads: signed-in callers, plus anyone for a few public folders.
///
/// Leaving nginx to serve `/media/` straight off disk means anyone who guesses or remembers
/// a file's address gets it. Route uploads through this instead; per-record rules (who may
/// see *this* document) belong to the code that owns the record, on top.
#[derive(Debug, Clone, Default)]
pub struct MediaPolicy {
    public_folders: Vec<String>,
}

impl MediaPolicy {
    /// Everything requires sign-in.
    #[must_use]
    pub fn new() -> Self {
        MediaPolicy::default()
    }

    /// Anyone may fetch files whose first folder is `folder` (icons, logos).
    #[must_use]
    pub fn public_folder(mut self, folder: &str) -> Self {
        self.public_folders.push(folder.trim_matches('/').to_owned());
        self
    }

    /// Decide for `path` (relative to the media root).
    #[must_use]
    pub fn decide(&self, path: &str, signed_in: bool) -> MediaAccess {
        let Some(path) = clean_path(path) else { return MediaAccess::NotFound };
        let first = path.split('/').next().unwrap_or_default();
        if !signed_in && !self.public_folders.iter().any(|f| f == first) {
            return MediaAccess::SignIn;
        }
        MediaAccess::Serve(MediaFile { path })
    }
}
