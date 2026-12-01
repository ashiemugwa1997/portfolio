/// `next` if it is safe to redirect to after sign-in, else `None`.
///
/// Taking `?next=` at face value is an open redirect: a freshly signed-in user sent to
/// `https://evil.example/` trusts it. Allowed: relative paths, and absolute `http`/`https`
/// URLs for `host` (only `https` when `https` is true). Refused: other hosts, other schemes,
/// `scheme:` with no host, backslash tricks (`/\evil`) and control characters. Leading
/// repeated slashes are collapsed (`//app/` becomes `/app/`), since a protocol-relative
/// `//app/` would send the browser to a host called "app".
#[must_use]
pub fn safe_next(next: &str, host: &str, https: bool) -> Option<String> {
    let next = next.trim();
    if next.is_empty() || next.chars().any(char::is_control) {
        return None;
    }
    let candidate = if next.starts_with("//") { format!("/{}", next.trim_start_matches('/')) } else { next.to_owned() };
    // Browsers read a backslash as a slash.
    let seen = candidate.replace('\\', "/");
    if seen.starts_with("//") {
        return None;
    }
    let scheme_end = seen.find(':').filter(|&i| !seen[..i].contains(['/', '?', '#']));
    let Some(i) = scheme_end else { return Some(candidate) };
    let scheme = seen[..i].to_ascii_lowercase();
    if !(scheme == "https" || (scheme == "http" && !https)) {
        return None;
    }
    let rest = seen[i + 1..].strip_prefix("//")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') || !authority.eq_ignore_ascii_case(host) {
        return None;
    }
    Some(candidate)
}
