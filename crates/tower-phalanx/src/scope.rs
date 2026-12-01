//! Records outside the caller's reach look like records that do not exist.
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::StatusCode;

use crate::time::later;

/// A record that knows who may see it.
pub trait Visible<U: ?Sized> {
    /// Whether `user` may open this record.
    fn visible_to(&self, user: &U) -> bool;
}

/// The answer for a record that is missing *or* not the caller's: the same `404` either
/// way, so changing an id in the address bar reveals neither the record nor its existence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotFound;

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not found")
    }
}

impl std::error::Error for NotFound {}

impl From<NotFound> for StatusCode {
    fn from(_: NotFound) -> Self {
        StatusCode::NOT_FOUND
    }
}

/// Hand over `record` only if `user` may see it.
///
/// # Errors
/// [`NotFound`] when there is no record or it is not visible to `user`.
pub fn open<T: Visible<U>, U: ?Sized>(record: Option<T>, user: &U) -> Result<T, NotFound> {
    record.filter(|r| r.visible_to(user)).ok_or(NotFound)
}

// ── Revocation ──────────────────────────────────────────────────────────────

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The list is full: nothing was dropped to make room, so no revocation is ever lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full(());

impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("revocation list is full")
    }
}

impl std::error::Error for Full {}

/// Withdrawn tokens (by id, such as a JWT `jti`), remembered until they would have expired
/// anyway. Memory is bounded; expired entries are swept as new ones arrive. Spans longer
/// than ten years are clamped, so a token claiming to expire in 9999 cannot overflow.
///
/// Size `max` above your peak of live revoked tokens; when it is reached, [`Full`] is
/// returned rather than an older revocation being forgotten.
pub struct Revocations<K = String> {
    max: usize,
    clock: Clock,
    state: Mutex<HashMap<K, Instant>>,
}

impl<K> fmt::Debug for Revocations<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Revocations").field("max", &self.max).finish_non_exhaustive()
    }
}

impl<K: Hash + Eq> Default for Revocations<K> {
    fn default() -> Self {
        Revocations::new(100_000)
    }
}

impl<K: Hash + Eq> Revocations<K> {
    /// Remember up to `max` withdrawn tokens at once.
    #[must_use]
    pub fn new(max: usize) -> Self {
        Revocations { max: max.max(1), clock: Arc::new(Instant::now), state: Mutex::new(HashMap::new()) }
    }

    /// Replace the clock (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Withdraw `id` for `remaining` (the token's time left).
    ///
    /// # Errors
    /// [`Full`] when `max` live entries are held; refuse the sign-out loudly rather than
    /// forget an older revocation.
    pub fn revoke(&self, id: K, remaining: Duration) -> Result<(), Full> {
        let now = (self.clock)();
        let mut s = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.len() >= self.max && !s.contains_key(&id) {
            s.retain(|_, until| *until > now);
            if s.len() >= self.max {
                return Err(Full(()));
            }
        }
        let until = later(now, remaining);
        let entry = s.entry(id).or_insert(until);
        *entry = (*entry).max(until);
        Ok(())
    }

    /// Whether `id` was withdrawn and has not yet expired.
    #[must_use]
    pub fn is_revoked(&self, id: &K) -> bool {
        let now = (self.clock)();
        let s = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.get(id).is_some_and(|until| *until > now)
    }
}
