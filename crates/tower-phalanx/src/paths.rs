/// Request paths matched exactly or by prefix. A prefix matches whole segments only, with
/// or without its trailing slash: `/static/` and `/static` both match `/static` and
/// `/static/app.js`, never `/staticfoo`.
#[derive(Debug, Clone, Default)]
pub(crate) struct PathSet {
    exact: Vec<String>,
    prefixes: Vec<String>,
}

impl PathSet {
    pub(crate) fn add_exact(&mut self, path: &str) {
        self.exact.push(path.to_owned());
    }

    pub(crate) fn add_prefix(&mut self, prefix: &str) {
        self.prefixes.push(prefix.to_owned());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.prefixes.is_empty()
    }

    /// Whether `path` is in the set. A path that could be rewritten into another one
    /// downstream (dot segments, encoded slashes or dots, backslashes, NUL) never is.
    pub(crate) fn matches(&self, path: &str) -> bool {
        if suspicious(path) {
            return false;
        }
        self.exact.iter().any(|p| p == path)
            || self.prefixes.iter().any(|p| {
                let bare = p.strip_suffix('/').unwrap_or(p);
                path.strip_prefix(bare).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }
}

fn suspicious(path: &str) -> bool {
    if path.contains(['\\', '\0']) || path.split('/').any(|s| s == "." || s == "..") {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    ["%2e", "%2f", "%5c", "%00"].iter().any(|enc| lower.contains(enc))
}

/// Percent-encodes everything outside the URL-safe set; `/` is kept when `keep_slash`.
pub(crate) fn percent_encode(s: &str, keep_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || (keep_slash && b == b'/');
        if safe {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}
