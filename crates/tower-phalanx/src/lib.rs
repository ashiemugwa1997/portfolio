//! Hardening for [tower](https://docs.rs/tower) and axum web apps: one layer, plus the few
//! tools a sign-in and an upload handler need.
//!
//! ```
//! use tower_phalanx::Phalanx;
//!
//! // A public website: strict headers, CSRF protection, a CSP nonce on every page.
//! let site = Phalanx::site().build();
//!
//! // A signed-in app: all of that, and every path needs a session except the ones you open.
//! let app = Phalanx::app("/login").public("/health").build();
//! # let _ = (site, app);
//! ```
//!
//! Each piece answers a fault found by penetration tests of a real web app used by
//! thousands of people:
//!
//! | Piece | Stops |
//! |---|---|
//! | [`Phalanx`]: security headers, same-origin writes, client IP, rate limit (from [`tower_bulwark`]) | clickjacking, MIME sniffing, CSRF, floods |
//! | CSP with a fresh nonce per page, enforced or report-only | injected scripts, without breaking your own inline scripts |
//! | [`ReportCollector`] | CSP reports burying the one that matters |
//! | Sign-in required by default ([`PhalanxBuilder::require_login`]), with a report-only mode | pages and APIs nobody remembered to protect |
//! | Forced password change ([`SignedIn::must_change_password`]) | accounts left on a shared or leaked password |
//! | [`Lockout`] | password guessing, including bursts that slip past a read-then-write counter |
//! | [`KnownPasswords`], [`Refusals`] | default passwords; sign-in messages that reveal accounts |
//! | [`MediaPolicy`] | uploads fetched by guessing a URL; uploaded HTML/SVG running scripts |
//! | [`safe_next`] | open redirects after sign-in |
//! | [`scope::open`] | changing an id in the URL to read someone else's record |
//! | [`Revocations`] | signed-out tokens still working until they expire |
//!
//! **Order matters once:** your session layer goes *outside* this one and inserts
//! [`SignedIn`] for signed-in callers. Handlers read [`CspNonce`] and [`ClientIp`] from the
//! request's extensions (with the `axum` feature, as extractors).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(feature = "axum")]
pub mod axum;
mod csp;
mod gate;
pub mod lockout;
pub mod media;
pub mod passwords;
mod paths;
mod redirect;
pub mod scope;
mod time;

use std::fmt;
use std::sync::Arc;

use tower_layer::Layer;

pub use tower_bulwark;
pub use tower_bulwark::{Bulwark, BulwarkBuilder, BulwarkService, ClientIp, Rejection, RequestView, Rule, STRICT_CSP};
pub use tower_cross_origin;
#[cfg(feature = "rate-limit")]
pub use windowgate;

pub use csp::{CspMode, CspNonce, Report, ReportCollector, NONCE_CSP};
pub use gate::{GateFuture, GateService, SignedIn};
pub use lockout::{Attempt, LockScope, Locked, Lockout, MemoryStore, SlotStore};
pub use media::{clean_path, MediaAccess, MediaFile, MediaPolicy};
pub use passwords::{KnownPasswords, NoticeKind, Pbkdf2Hash, Refusals, SignInNotice};
pub use redirect::safe_next;
pub use scope::{NotFound, Revocations, Visible};

use csp::NoncePolicy;
use gate::{path_of, ChangeGate, GateConfig, LoginGate, ReportHook};
use paths::PathSet;

/// The layer: [`Bulwark`] outside, then the sign-in gate, the password-change gate and the
/// CSP nonce. Cheap to clone; start from [`Phalanx::site`], [`Phalanx::app`] or
/// [`Phalanx::builder`].
#[derive(Clone)]
pub struct Phalanx {
    bulwark: Bulwark,
    gate: Arc<GateConfig>,
}

impl fmt::Debug for Phalanx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Phalanx")
            .field("require_login", &self.gate.login.as_ref().map(|g| g.login_url.as_str()))
            .field("must_change_password", &self.gate.change.as_ref().map(|g| g.change_url.as_str()))
            .field("csp_policies", &self.gate.csp.len())
            .finish_non_exhaustive()
    }
}

impl Phalanx {
    /// Start from [`Bulwark`]'s safe defaults with no sign-in gate and no nonce.
    #[must_use]
    pub fn builder() -> PhalanxBuilder {
        PhalanxBuilder::default()
    }

    /// A public website: strict headers, same-origin writes, and a CSP whose nonce changes
    /// on every page. Add `.build()`, or keep configuring.
    #[must_use]
    pub fn site() -> PhalanxBuilder {
        Phalanx::builder().csp_nonce(NONCE_CSP, CspMode::Enforce)
    }

    /// A signed-in application: everything in [`Phalanx::site`]; every path needs
    /// [`SignedIn`] except `login_url` and `/static/`; `/api/` answers in JSON; a caller
    /// owing a password change is held on `/password` (with `/static/` and `/logout` still
    /// reachable).
    #[must_use]
    pub fn app(login_url: &str) -> PhalanxBuilder {
        Phalanx::site()
            .require_login(login_url)
            .public_prefix("/static/")
            .api_prefix("/api/")
            .must_change_password("/password")
            .allow_during_password_change("/static/")
            .allow_during_password_change("/logout")
    }
}

impl Default for Phalanx {
    fn default() -> Self {
        Phalanx::builder().build()
    }
}

impl<S> Layer<S> for Phalanx {
    type Service = BulwarkService<GateService<S>>;

    fn layer(&self, inner: S) -> Self::Service {
        self.bulwark.layer(GateService::new(inner, self.gate.clone()))
    }
}

/// Bulwark's defaults; with the `axum` feature, the client address also comes from
/// axum's `ConnectInfo<SocketAddr>`.
fn default_bulwark() -> BulwarkBuilder {
    #[cfg(feature = "axum")]
    {
        Bulwark::builder().peer(axum::peer_ip)
    }
    #[cfg(not(feature = "axum"))]
    {
        Bulwark::builder()
    }
}

/// A [`PhalanxBuilder`] setting that cannot work.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    /// `public`/`public_prefix`/`login_report_only` without `require_login`.
    PublicWithoutLogin,
    /// `allow_during_password_change` without `must_change_password`.
    AllowedWithoutPasswordChange,
    /// This CSP template cannot be sent as a header value.
    BadCsp(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::PublicWithoutLogin => {
                f.write_str("public paths or login_report_only were set, but require_login(..) was not called")
            }
            BuildError::AllowedWithoutPasswordChange => {
                f.write_str("allow_during_password_change was set, but must_change_password(..) was not called")
            }
            BuildError::BadCsp(t) => write!(f, "this CSP template is not a valid header value: {t:?}"),
        }
    }
}

impl std::error::Error for BuildError {}

/// Configures a [`Phalanx`]. Methods may be called in any order.
#[derive(Default)]
pub struct PhalanxBuilder {
    bulwark: Option<BulwarkBuilder>,
    csp: Vec<(String, CspMode)>,
    report_uri: Option<String>,
    login_url: Option<String>,
    public: PathSet,
    report_only: Option<ReportHook>,
    change_url: Option<String>,
    allowed: PathSet,
    api: PathSet,
}

impl fmt::Debug for PhalanxBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhalanxBuilder")
            .field("login_url", &self.login_url)
            .field("change_url", &self.change_url)
            .field("csp", &self.csp)
            .finish_non_exhaustive()
    }
}

impl PhalanxBuilder {
    /// Configure the outer [`Bulwark`]: HSTS, trusted proxy, extra origins, rate limit,
    /// your own rules.
    ///
    /// ```
    /// use std::time::Duration;
    /// let layer = tower_phalanx::Phalanx::site()
    ///     .bulwark(|b| b.hsts(Duration::from_secs(63_072_000)).trust_proxy(true))
    ///     .build();
    /// # let _ = layer;
    /// ```
    #[must_use]
    pub fn bulwark(mut self, f: impl FnOnce(BulwarkBuilder) -> BulwarkBuilder) -> Self {
        self.bulwark = Some(f(self.bulwark.take().unwrap_or_else(default_bulwark)));
        self
    }

    /// Send a CSP with a fresh nonce on every HTML response (`{nonce}` in `template` is
    /// replaced). Call twice to enforce one policy and trial a stricter one report-only.
    /// A policy a handler set itself is left alone.
    #[must_use]
    pub fn csp_nonce(mut self, template: &str, mode: CspMode) -> Self {
        self.csp.retain(|(_, m)| *m != mode);
        self.csp.push((template.to_owned(), mode));
        self
    }

    /// Add `report-uri <uri>` to every nonce policy, so browsers send violations there
    /// (serve it with [`ReportCollector`], or `axum::report_route` with the `axum` feature).
    /// The report path is opened to anonymous callers.
    #[must_use]
    pub fn csp_report_uri(mut self, uri: &str) -> Self {
        self.report_uri = Some(uri.to_owned());
        self
    }

    /// Refuse callers without [`SignedIn`]: pages are redirected to `login_url?next=...`,
    /// everything else gets `401`. The login page itself is always public.
    #[must_use]
    pub fn require_login(mut self, login_url: &str) -> Self {
        self.login_url = Some(login_url.to_owned());
        self
    }

    /// Let anonymous callers reach this exact path.
    #[must_use]
    pub fn public(mut self, path: &str) -> Self {
        self.public.add_exact(path);
        self
    }

    /// Let anonymous callers reach every path under `prefix` (whole segments: `/static`
    /// opens `/static/app.js`, not `/staticfoo`).
    #[must_use]
    pub fn public_prefix(mut self, prefix: &str) -> Self {
        self.public.add_prefix(prefix);
        self
    }

    /// Do not refuse anonymous callers yet; call `hook(path)` for each request that would
    /// have been refused. Switch it on first, read what comes in, then remove it.
    #[must_use]
    pub fn login_report_only(mut self, hook: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.report_only = Some(Arc::new(hook));
        self
    }

    /// Hold callers whose [`SignedIn`] owes a password change on `change_url`.
    #[must_use]
    pub fn must_change_password(mut self, change_url: &str) -> Self {
        self.change_url = Some(change_url.to_owned());
        self
    }

    /// While a password change is owed, still allow paths under `prefix` (sign-out, assets).
    #[must_use]
    pub fn allow_during_password_change(mut self, prefix: &str) -> Self {
        self.allowed.add_prefix(prefix);
        self
    }

    /// Paths under `prefix` always get JSON refusals, never redirects.
    #[must_use]
    pub fn api_prefix(mut self, prefix: &str) -> Self {
        self.api.add_prefix(prefix);
        self
    }

    /// Finish, reporting settings that cannot work.
    ///
    /// # Errors
    /// [`BuildError`] for a public path without `require_login`, an allowed path without
    /// `must_change_password`, or a CSP template that is not a valid header value.
    pub fn try_build(self) -> Result<Phalanx, BuildError> {
        if self.login_url.is_none() && (!self.public.is_empty() || self.report_only.is_some()) {
            return Err(BuildError::PublicWithoutLogin);
        }
        if self.change_url.is_none() && !self.allowed.is_empty() {
            return Err(BuildError::AllowedWithoutPasswordChange);
        }
        let mut public = self.public;
        let csp = self
            .csp
            .iter()
            .map(|(t, m)| {
                let template = match &self.report_uri {
                    Some(uri) if !t.contains("report-uri") => format!("{}; report-uri {uri}", t.trim_end_matches([';', ' '])),
                    _ => t.clone(),
                };
                NoncePolicy::new(&template, *m).ok_or(BuildError::BadCsp(template))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(uri) = &self.report_uri {
            public.add_exact(path_of(uri));
        }
        let login = self.login_url.map(|url| LoginGate {
            login_path: path_of(&url).to_owned(),
            login_url: url,
            public,
            report_only: self.report_only,
        });
        let change = self.change_url.map(|url| ChangeGate {
            change_path: path_of(&url).to_owned(),
            change_url: url,
            allowed: self.allowed,
        });
        let gate = GateConfig { login, change, csp, api: self.api };
        Ok(Phalanx { bulwark: self.bulwark.unwrap_or_else(default_bulwark).build(), gate: Arc::new(gate) })
    }

    /// Finish.
    ///
    /// # Panics
    /// When [`PhalanxBuilder::try_build`] would return an error (a setting that cannot
    /// work is a bug, better found at start-up than in production).
    #[must_use]
    pub fn build(self) -> Phalanx {
        self.try_build().unwrap_or_else(|e| panic!("tower-phalanx: {e}"))
    }
}
