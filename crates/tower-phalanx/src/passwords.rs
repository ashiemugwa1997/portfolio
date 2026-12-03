//! Passwords nobody may use, and sign-in refusals that do not reveal accounts.
use std::fmt;
use std::str::FromStr;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::lockout::Locked;

const ALGORITHM: &str = "pbkdf2_sha256";
/// Upper bound on iterations accepted from a hash string (about a second of CPU).
const MAX_ITERATIONS: u32 = 5_000_000;
/// Longer passwords are not hashed: nobody's default password is this long, and hashing
/// megabytes on every refusal would be a CPU lever.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// A PBKDF2-HMAC-SHA256 hash in the `pbkdf2_sha256$<iterations>$<salt>$<base64 hash>`
/// format (the one Django stores, so existing hashes can be used as they are).
#[derive(Clone)]
pub struct Pbkdf2Hash {
    iterations: u32,
    salt: String,
    hash: [u8; 32],
}

impl PartialEq for Pbkdf2Hash {
    fn eq(&self, other: &Self) -> bool {
        self.iterations == other.iterations && self.salt == other.salt && bool::from(self.hash.ct_eq(&other.hash))
    }
}

impl Eq for Pbkdf2Hash {}

impl fmt::Debug for Pbkdf2Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pbkdf2Hash").field("iterations", &self.iterations).finish_non_exhaustive()
    }
}

impl fmt::Display for Pbkdf2Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{ALGORITHM}${}${}${}", self.iterations, self.salt, STANDARD.encode(self.hash))
    }
}

/// A hash string that was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseHashError(());

impl fmt::Display for ParseHashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected {ALGORITHM}$<iterations 1..={MAX_ITERATIONS}>$<salt>$<base64 32-byte hash>")
    }
}

impl std::error::Error for ParseHashError {}

impl FromStr for Pbkdf2Hash {
    type Err = ParseHashError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || ParseHashError(());
        let mut parts = s.trim().split('$');
        let (Some(ALGORITHM), Some(iter), Some(salt), Some(b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let iterations: u32 = iter.parse().map_err(|_| bad())?;
        if iterations == 0 || iterations > MAX_ITERATIONS || salt.is_empty() {
            return Err(bad());
        }
        let hash: [u8; 32] = STANDARD.decode(b64).ok().and_then(|v| v.try_into().ok()).ok_or_else(bad)?;
        Ok(Pbkdf2Hash { iterations, salt: salt.to_owned(), hash })
    }
}

impl Pbkdf2Hash {
    /// Hash `password` with a fresh random salt, to build a [`KnownPasswords`] list offline.
    ///
    /// # Panics
    /// If `iterations` is 0 or above 5,000,000, or the operating system has no random source.
    #[must_use]
    pub fn new(password: &str, iterations: u32) -> Self {
        assert!((1..=MAX_ITERATIONS).contains(&iterations), "iterations must be 1..=5,000,000");
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).expect("the operating system's random source");
        let salt: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let hash = pbkdf2_sha256(password.as_bytes(), salt.as_bytes(), iterations);
        Pbkdf2Hash { iterations, salt, hash }
    }

    /// Whether `password` produces this hash (constant-time comparison).
    #[must_use]
    pub fn verify(&self, password: &str) -> bool {
        let candidate = pbkdf2_sha256(password.as_bytes(), self.salt.as_bytes(), self.iterations);
        candidate.ct_eq(&self.hash).into()
    }
}

/// PBKDF2-HMAC-SHA256 with a 32-byte output (RFC 8018).
#[must_use]
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let prf = Hmac::<Sha256>::new_from_slice(password).expect("HMAC takes any key length");
    let mut block = prf.clone();
    block.update(salt);
    block.update(&1u32.to_be_bytes());
    let mut u: [u8; 32] = block.finalize().into_bytes().into();
    let mut out = u;
    for _ in 1..iterations {
        let mut next = prf.clone();
        next.update(&u);
        u = next.finalize().into_bytes().into();
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

/// Passwords that must never be used: defaults handed to many accounts at once, values that
/// once sat in source code, anything known to leak. Only slow hashes are held, never the
/// values, so the list itself can live in a public repository.
///
/// Every entry is checked on every call (no early exit), so the time taken does not say
/// which entry matched, or whether one did.
///
/// **Cost.** Each check is one slow hash per entry, on purpose. Call it only after
/// [`Lockout::claim`](crate::Lockout::claim) has allowed the attempt (that bounds how often
/// anyone can make you pay it). In async code, run it off the executor:
/// `tokio::task::spawn_blocking(move || known.is_known(&password))`. Share the list with
/// an `Arc` or by cloning; it is a few dozen bytes per entry.
#[derive(Debug, Clone, Default)]
pub struct KnownPasswords {
    hashes: Vec<Pbkdf2Hash>,
}

impl KnownPasswords {
    /// Build the list from hash strings (see [`Pbkdf2Hash::new`] to make them).
    ///
    /// # Errors
    /// The first string that is not a valid hash.
    pub fn from_hashes<'a>(hashes: impl IntoIterator<Item = &'a str>) -> Result<Self, ParseHashError> {
        Ok(KnownPasswords { hashes: hashes.into_iter().map(str::parse).collect::<Result<_, _>>()? })
    }

    /// Whether `password` is on the list. Passwords over [`MAX_PASSWORD_BYTES`] are not.
    #[must_use]
    pub fn is_known(&self, password: &str) -> bool {
        if password.len() > MAX_PASSWORD_BYTES {
            return false;
        }
        self.hashes.iter().fold(false, |found, h| h.verify(password) | found)
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    /// True when the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }
}

// ── Sign-in notices ─────────────────────────────────────────────────────────

/// How a notice should look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoticeKind {
    /// Neutral help.
    Info,
    /// The attempt failed.
    Error,
    /// The sign-in is paused.
    Warning,
}

impl NoticeKind {
    /// `"info"`, `"error"` or `"warning"`, for a CSS class.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            NoticeKind::Info => "info",
            NoticeKind::Error => "error",
            NoticeKind::Warning => "warning",
        }
    }
}

/// A message for the sign-in page: one title and a few short lines.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignInNotice {
    /// How it should look.
    pub kind: NoticeKind,
    /// The bold first line.
    pub title: String,
    /// What to do next.
    pub lines: Vec<String>,
}

impl fmt::Display for SignInNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.title)?;
        for line in &self.lines {
            write!(f, " {line}")?;
        }
        Ok(())
    }
}

/// Words for sign-in refusals that tell people what to do, without telling anyone whether
/// an account exists.
///
/// "Invalid username or password" for every refusal, and raw JSON for a lockout, read to
/// people as "the system is down". These say what happened and what to do next.
#[derive(Debug, Clone)]
pub struct Refusals {
    forgotten: String,
}

impl Default for Refusals {
    fn default() -> Self {
        Refusals { forgotten: "Forgotten it? Use the password reset link, or ask your administrator.".to_owned() }
    }
}

impl Refusals {
    /// Replace the "forgotten it?" line.
    #[must_use]
    pub fn forgotten(mut self, line: &str) -> Self {
        line.clone_into(&mut self.forgotten);
        self
    }

    /// The notice for a refused account name and password: the same words for every
    /// account, existing or not. `limits` is [`Lockout::limits`](crate::Lockout::limits).
    #[must_use]
    pub fn wrong_password(&self, limits: (u64, u64)) -> SignInNotice {
        let (attempts, minutes) = limits;
        SignInNotice {
            kind: NoticeKind::Error,
            title: "Account name or password not recognised.".to_owned(),
            lines: vec![
                format!("Check Caps Lock and try again. After {attempts} wrong tries the sign-in pauses for {minutes} minutes."),
                self.forgotten.clone(),
            ],
        }
    }

    /// Like [`Refusals::wrong_password`], but tells someone who typed a shared default
    /// password that it is their old one, when `account_is_active()` says so.
    ///
    /// People forced off a default password often come back and type it again, then report
    /// the system as broken; this answers them. **Trade-off:** anyone who knows the default
    /// value can learn which account names exist and have moved off it. Use it only where
    /// account names are not secret (staff numbers printed on badges, say).
    ///
    /// The known-password check runs first on every call, so the time taken does not depend
    /// on whether the account exists; `account_is_active` is only asked after it matches.
    #[must_use]
    pub fn wrong_password_with_old_hint(
        &self,
        known: &KnownPasswords,
        password: &str,
        account_is_active: impl FnOnce() -> bool,
        limits: (u64, u64),
    ) -> SignInNotice {
        if known.is_known(password) && account_is_active() {
            return SignInNotice {
                kind: NoticeKind::Info,
                title: "That is your old password.".to_owned(),
                lines: vec!["You have already changed it. Sign in with your new password.".to_owned(), self.forgotten.clone()],
            };
        }
        self.wrong_password(limits)
    }

    /// The notice for a paused sign-in.
    #[must_use]
    pub fn locked(&self, locked: &Locked) -> SignInNotice {
        let minutes = locked.retry_after.as_secs().div_ceil(60);
        SignInNotice {
            kind: NoticeKind::Warning,
            title: "Sign-in paused.".to_owned(),
            lines: vec![
                format!("Too many wrong passwords. You can try again in {minutes} minute{}.", if minutes == 1 { "" } else { "s" }),
                self.forgotten.clone(),
            ],
        }
    }
}
