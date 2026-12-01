//! Sign-in lockout that holds under bursts.
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::time::{later, later_wall};

/// Storage for lockout counters, shared by every request (and, for a database or Redis
/// store, by every server).
///
/// [`SlotStore::incr_below`] must be atomic: read, compare and increment in one step
/// (`INCR` in a Lua script or `MULTI`, an `UPDATE ... WHERE count < limit`, a map under a
/// lock). That one property is what makes the lockout hold when twenty guesses arrive at
/// once. Methods are synchronous; a store that does network I/O should be called from
/// [`tokio::task::spawn_blocking`](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
/// or keep a local connection pool fast enough not to matter.
pub trait SlotStore: Send + Sync {
    /// If `key`'s count is below `limit`, add one, give the key a fresh `ttl`, and return
    /// the new count. Return `None`, changing nothing, when it is already at `limit` (or
    /// the store cannot take a new key).
    fn incr_below(&self, key: &str, limit: u64, ttl: Duration) -> Option<u64>;
    /// Take one back from `key`'s count (never below zero).
    fn decr(&self, key: &str);
    /// The live value of `key`.
    fn get(&self, key: &str) -> Option<u64>;
    /// Create or replace `key`.
    fn set(&self, key: &str, value: u64, ttl: Duration);
    /// Remove `key`.
    fn delete(&self, key: &str);
    /// Remove every key that starts with `prefix` (only [`Lockout::unlock`] uses it).
    fn delete_prefix(&self, prefix: &str);
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// An in-process [`SlotStore`] with bounded memory.
///
/// Live keys are never evicted to make room: an attacker who floods the store with made-up
/// account names would otherwise push out their own lock and get fresh guesses. When the
/// store is full of live keys, new counters are refused, so new sign-ins are refused too
/// (fail closed) until keys expire. Size `max_keys` for your traffic, keep the outer rate
/// limit on, and use a shared store when you run more than one server.
pub struct MemoryStore {
    max_keys: usize,
    clock: Clock,
    state: Mutex<MemState>,
}

#[derive(Default)]
struct MemState {
    map: HashMap<String, Entry>,
    expiry: BTreeSet<(Instant, u64)>,
    by_seq: HashMap<u64, String>,
    seq: u64,
}

struct Entry {
    value: u64,
    until: Instant,
    seq: u64,
}

impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryStore").field("max_keys", &self.max_keys).finish_non_exhaustive()
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        MemoryStore::new(100_000)
    }
}

impl MemoryStore {
    /// Hold up to `max_keys` live keys.
    #[must_use]
    pub fn new(max_keys: usize) -> Self {
        MemoryStore { max_keys: max_keys.max(1), clock: Arc::new(Instant::now), state: Mutex::default() }
    }

    /// Replace the clock (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl MemState {
    fn live(&self, key: &str, now: Instant) -> Option<u64> {
        self.map.get(key).filter(|e| e.until > now).map(|e| e.value)
    }

    fn remove(&mut self, key: &str) {
        if let Some(e) = self.map.remove(key) {
            self.expiry.remove(&(e.until, e.seq));
            self.by_seq.remove(&e.seq);
        }
    }

    /// Drop expired keys, oldest first; cost is the number dropped.
    fn sweep(&mut self, now: Instant) {
        while let Some(&(until, seq)) = self.expiry.first() {
            if until > now {
                break;
            }
            if let Some(key) = self.by_seq.remove(&seq) {
                self.map.remove(&key);
            }
            self.expiry.remove(&(until, seq));
        }
    }

    /// Write `key`; false when it is new and the store is full of live keys.
    fn put(&mut self, key: &str, value: u64, until: Instant, max: usize, now: Instant) -> bool {
        if !self.map.contains_key(key) {
            self.sweep(now);
            if self.map.len() >= max {
                return false;
            }
        }
        self.remove(key);
        self.seq += 1;
        let seq = self.seq;
        self.expiry.insert((until, seq));
        self.by_seq.insert(seq, key.to_owned());
        self.map.insert(key.to_owned(), Entry { value, until, seq });
        true
    }
}

impl SlotStore for MemoryStore {
    fn incr_below(&self, key: &str, limit: u64, ttl: Duration) -> Option<u64> {
        let now = (self.clock)();
        let mut s = self.lock();
        let count = s.live(key, now).unwrap_or(0);
        if count >= limit {
            return None;
        }
        s.put(key, count + 1, later(now, ttl), self.max_keys, now).then_some(count + 1)
    }

    fn decr(&self, key: &str) {
        let now = (self.clock)();
        let mut s = self.lock();
        if let Some(e) = s.map.get_mut(key).filter(|e| e.until > now) {
            e.value = e.value.saturating_sub(1);
        }
    }

    fn get(&self, key: &str) -> Option<u64> {
        let now = (self.clock)();
        self.lock().live(key, now)
    }

    fn set(&self, key: &str, value: u64, ttl: Duration) {
        let now = (self.clock)();
        self.lock().put(key, value, later(now, ttl), self.max_keys, now);
    }

    fn delete(&self, key: &str) {
        self.lock().remove(key);
    }

    fn delete_prefix(&self, prefix: &str) {
        let mut s = self.lock();
        let keys: Vec<String> = s.map.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        for k in keys {
            s.remove(&k);
        }
    }
}

/// Which limit stopped a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LockScope {
    /// Too many failures for this account from this address.
    Address,
    /// Too many failures for this account from all addresses together.
    Account,
}

/// A refused attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Locked {
    /// Which limit was reached.
    pub scope: LockScope,
    /// When the lock ends, when known.
    pub until: Option<SystemTime>,
    /// How long to wait (for `Retry-After`).
    pub retry_after: Duration,
}

impl Locked {
    /// A lock of `scope` for `retry_after` (for tests and custom stores).
    #[must_use]
    pub fn new(scope: LockScope, retry_after: Duration) -> Self {
        Locked { scope, until: None, retry_after }
    }
}

/// What [`Lockout`] reports to its hook when a limit is reached (one event per lock).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct LockEvent<'a> {
    /// The account as typed (normalised).
    pub account: &'a str,
    /// The address, for an address lock.
    pub ip: Option<IpAddr>,
    /// Which limit was reached.
    pub scope: LockScope,
    /// How many failures reached it.
    pub failures: u64,
}

type Hook = Arc<dyn Fn(&LockEvent<'_>) + Send + Sync>;

/// Limits failed sign-ins per (account, address), with a ceiling per account.
///
/// * **Keyed on the pair**, one person mistyping behind a shared gateway does not lock out
///   the office. IPv6 addresses count per /64 (one machine usually holds a whole /64), and
///   IPv4-mapped IPv6 addresses count as the IPv4 address.
/// * **A ceiling per account** (default 4× the pair limit) stops a spray from many
///   addresses getting a full set of guesses at each. **Trade-off:** anyone who can reach
///   the sign-in from enough addresses can lock an account for everyone for `lock_for`.
///   Two things soften it: an address that has signed in to the account successfully
///   before is not held by the ceiling (only by its own pair limit), and
///   [`Lockout::without_account_limit`] turns the ceiling off.
/// * **Burst-safe**: [`Lockout::claim`] takes an attempt *before* the password is checked,
///   with one atomic increment-if-below per counter. Twenty requests arriving together get
///   exactly `limit` password checks; a read-then-write counter lets them all through. A
///   correct password gives the attempts back ([`Attempt::succeeded`]).
/// * Keys hold hashes, never account names or addresses.
///
/// Pass the account's canonical identifier (after whatever folding your sign-in applies),
/// or variants of one name get separate counts.
pub struct Lockout<S = MemoryStore> {
    store: S,
    per_pair: u64,
    per_account: Option<u64>,
    lock_for: Duration,
    remember_good: Duration,
    hook: Option<Hook>,
}

impl<S> fmt::Debug for Lockout<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lockout")
            .field("per_pair", &self.per_pair)
            .field("per_account", &self.per_account)
            .field("lock_for", &self.lock_for)
            .finish_non_exhaustive()
    }
}

impl Default for Lockout<MemoryStore> {
    /// 5 failures per address, 20 per account, a 15-minute pause, in memory.
    fn default() -> Self {
        Lockout::new(MemoryStore::default(), 5, Duration::from_secs(900))
    }
}

const MAX_LOCK: Duration = Duration::from_secs(30 * 86_400);

impl<S: SlotStore> Lockout<S> {
    /// `per_pair` failures per (account, address), then a pause of `lock_for` (at most 30
    /// days); the account ceiling starts at four times `per_pair`.
    ///
    /// # Panics
    /// If `per_pair` is 0 or `lock_for` is zero.
    #[must_use]
    pub fn new(store: S, per_pair: u32, lock_for: Duration) -> Self {
        assert!(per_pair > 0, "allow at least one attempt");
        assert!(!lock_for.is_zero(), "the lock must last longer than zero");
        let per_pair = u64::from(per_pair);
        Lockout {
            store,
            per_pair,
            per_account: Some(per_pair * 4),
            lock_for: lock_for.min(MAX_LOCK),
            remember_good: Duration::from_secs(30 * 86_400),
            hook: None,
        }
    }

    /// Failures allowed for one account from all addresses together (at least the pair limit).
    #[must_use]
    pub fn account_limit(mut self, n: u32) -> Self {
        self.per_account = Some(u64::from(n).max(self.per_pair));
        self
    }

    /// No ceiling per account: only the (account, address) limit applies. Nobody can lock
    /// an account from elsewhere, but a spray from many addresses gets more guesses.
    #[must_use]
    pub fn without_account_limit(mut self) -> Self {
        self.per_account = None;
        self
    }

    /// Called once when a limit is reached (alert IT, write an audit line).
    #[must_use]
    pub fn on_lock(mut self, hook: impl Fn(&LockEvent<'_>) + Send + Sync + 'static) -> Self {
        self.hook = Some(Arc::new(hook));
        self
    }

    /// `(failures allowed per address, minutes paused)`, for what a sign-in page tells people.
    #[must_use]
    pub fn limits(&self) -> (u64, u64) {
        (self.per_pair, self.lock_for.as_secs().div_ceil(60))
    }

    /// Take one attempt for `account` from `ip`, **before** checking the password.
    ///
    /// # Errors
    /// [`Locked`] when this pair or this account has no attempts left: refuse without
    /// checking the password.
    pub fn claim(&self, account: &str, ip: IpAddr) -> Result<Attempt<'_, S>, Locked> {
        let name = normalise(account);
        let keys = Keys::new(&name, ip);
        let account = match self.per_account {
            Some(limit) if self.store.get(&keys.good).is_none() => {
                match self.store.incr_below(&keys.account, limit, self.lock_for) {
                    Some(n) => Some((n, limit)),
                    None => return Err(self.locked(&keys.account, LockScope::Account)),
                }
            }
            _ => None,
        };
        let Some(n) = self.store.incr_below(&keys.pair, self.per_pair, self.lock_for) else {
            // The password is not checked, so the account gets its attempt back.
            if account.is_some() {
                self.store.decr(&keys.account);
            }
            return Err(self.locked(&keys.pair, LockScope::Address));
        };
        if n == self.per_pair {
            self.lock(&keys.pair, &name, Some(ip), LockScope::Address, n);
        }
        if let Some((n, limit)) = account {
            if n == limit {
                self.lock(&keys.account, &name, None, LockScope::Account, n);
            }
        }
        Ok(Attempt { lockout: self, keys })
    }

    /// Clear every lock on an account (the person called IT and cannot wait).
    pub fn unlock(&self, account: &str) {
        let acct = hash(&normalise(account));
        self.store.delete_prefix(&format!("{PAIR}{acct}:"));
        self.store.delete(&format!("{ACCT}{acct}"));
        self.store.delete(&format!("{ACCT}{acct}:until"));
    }

    fn lock(&self, key: &str, account: &str, ip: Option<IpAddr>, scope: LockScope, failures: u64) {
        let until = later_wall(SystemTime::now(), self.lock_for);
        let stamp = until.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.store.set(&format!("{key}:until"), stamp, self.lock_for);
        if let Some(hook) = &self.hook {
            hook(&LockEvent { account, ip, scope, failures });
        }
    }

    fn locked(&self, key: &str, scope: LockScope) -> Locked {
        let until = self.store.get(&format!("{key}:until")).map(|s| UNIX_EPOCH + Duration::from_secs(s));
        let retry_after = until
            .and_then(|u| u.duration_since(SystemTime::now()).ok())
            .unwrap_or(self.lock_for)
            .max(Duration::from_secs(1));
        Locked { scope, until, retry_after }
    }
}

struct Keys {
    pair: String,
    account: String,
    good: String,
}

impl Keys {
    fn new(name: &str, ip: IpAddr) -> Self {
        let acct = hash(name);
        let addr = hash(&network(ip));
        Keys {
            pair: format!("{PAIR}{acct}:{addr}"),
            account: format!("{ACCT}{acct}"),
            good: format!("{GOOD}{acct}:{addr}"),
        }
    }
}

/// One claimed attempt. Call [`Attempt::succeeded`] after a correct password; dropping it
/// (or [`Attempt::failed`]) leaves the attempt counted as a failure.
#[must_use = "call succeeded() after a correct password, or the attempt stays counted"]
pub struct Attempt<'a, S: SlotStore> {
    lockout: &'a Lockout<S>,
    keys: Keys,
}

impl<S: SlotStore> fmt::Debug for Attempt<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Attempt(..)")
    }
}

impl<S: SlotStore> Attempt<'_, S> {
    /// The password was right: this address and the account start again, and this address
    /// is remembered as good for the account (it is not held by the account ceiling).
    pub fn succeeded(self) {
        let store = &self.lockout.store;
        store.delete(&self.keys.pair);
        store.delete(&format!("{}:until", self.keys.pair));
        store.delete(&self.keys.account);
        store.delete(&format!("{}:until", self.keys.account));
        store.set(&self.keys.good, 1, self.lockout.remember_good);
    }

    /// The password was wrong (the same as dropping the attempt).
    pub fn failed(self) {}
}

const PAIR: &str = "phalanx:pair:";
const ACCT: &str = "phalanx:acct:";
const GOOD: &str = "phalanx:good:";

fn normalise(account: &str) -> String {
    account.trim().to_lowercase()
}

/// IPv4 as is (IPv4-mapped IPv6 unmapped); IPv6 by its /64.
fn network(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

fn hash(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}
