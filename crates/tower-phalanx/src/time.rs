use std::time::{Duration, Instant, SystemTime};

/// Longest span added to a clock; anything longer is clamped, so a huge `Duration` (a token
/// that claims to expire in the year 9999) can never overflow and panic.
pub(crate) const MAX_SPAN: Duration = Duration::from_secs(10 * 365 * 86_400);

pub(crate) fn later(now: Instant, d: Duration) -> Instant {
    now.checked_add(d.min(MAX_SPAN)).unwrap_or(now)
}

pub(crate) fn later_wall(now: SystemTime, d: Duration) -> SystemTime {
    now.checked_add(d.min(MAX_SPAN)).unwrap_or(now)
}
