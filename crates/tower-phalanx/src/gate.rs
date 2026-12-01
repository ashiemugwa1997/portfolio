use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use http::{header, HeaderValue, Method, Request, Response, StatusCode};
use pin_project_lite::pin_project;
use tower_service::Service;

use crate::csp::{CspNonce, NoncePolicy};
use crate::paths::{percent_encode, PathSet};

/// Put this in the request's extensions when the caller is signed in, from your own session
/// middleware placed **outside** [`crate::Phalanx`] (in axum, a `.layer(...)` added after it).
///
/// ```
/// use tower_phalanx::SignedIn;
/// let normal = SignedIn::new();
/// let held = SignedIn::new().must_change_password(true);
/// # let _ = (normal, held);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignedIn {
    must_change_password: bool,
}

impl SignedIn {
    /// A signed-in caller.
    #[must_use]
    pub const fn new() -> Self {
        SignedIn { must_change_password: false }
    }

    /// Hold them on the change-password page until they choose a new password (they signed
    /// in with a known, shared or expired one).
    #[must_use]
    pub const fn must_change_password(mut self, owed: bool) -> Self {
        self.must_change_password = owed;
        self
    }

    /// Whether a password change is owed.
    #[must_use]
    pub const fn owes_password_change(&self) -> bool {
        self.must_change_password
    }
}

pub(crate) type ReportHook = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) struct LoginGate {
    pub(crate) login_path: String,
    pub(crate) login_url: String,
    pub(crate) public: PathSet,
    pub(crate) report_only: Option<ReportHook>,
}

pub(crate) struct ChangeGate {
    pub(crate) change_path: String,
    pub(crate) change_url: String,
    pub(crate) allowed: PathSet,
}

#[derive(Default)]
pub(crate) struct GateConfig {
    pub(crate) login: Option<LoginGate>,
    pub(crate) change: Option<ChangeGate>,
    pub(crate) csp: Vec<NoncePolicy>,
    pub(crate) api: PathSet,
}

/// The path part of a URL (`/login?x=1` → `/login`).
pub(crate) fn path_of(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

impl GateConfig {
    /// A person in a browser gets a page or a redirect; a program gets JSON.
    fn wants_page<B>(&self, req: &Request<B>) -> bool {
        let reads = req.method() == Method::GET || req.method() == Method::HEAD;
        let html = req
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/html"));
        reads && html && !self.api.matches(req.uri().path())
    }

    fn check<B>(&self, req: &Request<B>) -> Option<Refusal> {
        let path = req.uri().path();
        let signed = req.extensions().get::<SignedIn>();
        if let Some(gate) = &self.login {
            if signed.is_none() && path != gate.login_path && !gate.public.matches(path) {
                match &gate.report_only {
                    Some(hook) => hook(path),
                    None if self.wants_page(req) => {
                        let target = req.uri().path_and_query().map_or(path, http::uri::PathAndQuery::as_str);
                        let sep = if gate.login_url.contains('?') { '&' } else { '?' };
                        return Some(Refusal::Redirect(format!("{}{sep}next={}", gate.login_url, percent_encode(target, true))));
                    }
                    None => return Some(Refusal::Json(StatusCode::UNAUTHORIZED, "Sign in first.")),
                }
            }
        }
        if let (Some(gate), Some(s)) = (&self.change, signed) {
            if s.owes_password_change() && path != gate.change_path && !gate.allowed.matches(path) {
                return Some(if self.wants_page(req) {
                    Refusal::Redirect(gate.change_url.clone())
                } else {
                    Refusal::Json(StatusCode::FORBIDDEN, "Change your password first.")
                });
            }
        }
        None
    }
}

enum Refusal {
    Redirect(String),
    Json(StatusCode, &'static str),
}

impl Refusal {
    fn into_response<B: From<String>>(self) -> Response<B> {
        let mut res = match self {
            Refusal::Redirect(to) => {
                let mut res = Response::new(B::from(String::new()));
                *res.status_mut() = StatusCode::FOUND;
                if let Ok(v) = HeaderValue::from_str(&to) {
                    res.headers_mut().insert(header::LOCATION, v);
                }
                res
            }
            Refusal::Json(status, msg) => {
                let mut res = Response::new(B::from(format!("{{\"error\":\"{msg}\"}}")));
                *res.status_mut() = status;
                res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                res
            }
        };
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        res
    }
}

/// The inner half of [`crate::Phalanx`]: sign-in gate, password-change gate, CSP nonce.
/// Use [`crate::Phalanx`]; this type is only named in its `Service` signature.
#[derive(Clone)]
pub struct GateService<S> {
    inner: S,
    cfg: Arc<GateConfig>,
}

impl<S> fmt::Debug for GateService<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GateService(..)")
    }
}

impl<S> GateService<S> {
    pub(crate) fn new(inner: S, cfg: Arc<GateConfig>) -> Self {
        GateService { inner, cfg }
    }
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for GateService<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    ResBody: From<String>,
{
    type Response = Response<ResBody>;
    type Error = S::Error;
    type Future = GateFuture<S::Future, ResBody>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<ReqBody>) -> Self::Future {
        if let Some(refusal) = self.cfg.check(&req) {
            return GateFuture { kind: Kind::Refused { res: Some(refusal.into_response()) }, nonce: None, cfg: self.cfg.clone() };
        }
        let nonce = (!self.cfg.csp.is_empty()).then(CspNonce::new);
        if let Some(n) = &nonce {
            req.extensions_mut().insert(n.clone());
        }
        GateFuture { kind: Kind::Inner { fut: self.inner.call(req) }, nonce, cfg: self.cfg.clone() }
    }
}

pin_project! {
    #[project = KindProj]
    enum Kind<F, B> {
        Inner { #[pin] fut: F },
        Refused { res: Option<Response<B>> },
    }
}

pin_project! {
    /// Future returned by [`GateService`].
    pub struct GateFuture<F, B> {
        #[pin]
        kind: Kind<F, B>,
        nonce: Option<CspNonce>,
        cfg: Arc<GateConfig>,
    }
}

impl<F, B> fmt::Debug for GateFuture<F, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GateFuture(..)")
    }
}

impl<F, B, E> Future for GateFuture<F, B>
where
    F: Future<Output = Result<Response<B>, E>>,
{
    type Output = Result<Response<B>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut res = match this.kind.project() {
            KindProj::Inner { fut } => ready!(fut.poll(cx))?,
            KindProj::Refused { res } => return Poll::Ready(Ok(res.take().expect("polled after completion"))),
        };
        if let Some(nonce) = this.nonce.as_ref() {
            apply_csp(&this.cfg.csp, nonce, &mut res);
        }
        Poll::Ready(Ok(res))
    }
}

/// The nonce policy goes on HTML documents only, never over one a handler set itself.
/// A page carrying a nonce must not be stored by a shared cache and replayed with it, so it
/// gets `Cache-Control: no-store` unless the handler chose its own caching.
fn apply_csp<B>(policies: &[NoncePolicy], nonce: &CspNonce, res: &mut Response<B>) {
    if matches!(res.status(), StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED) {
        return;
    }
    let html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.split(';').next().unwrap_or_default().trim().to_ascii_lowercase())
        .is_some_and(|ct| ct == "text/html" || ct == "application/xhtml+xml");
    if !html {
        return;
    }
    let mut applied = false;
    for policy in policies {
        if !res.headers().contains_key(policy.header()) {
            if let Some(v) = policy.value(nonce.as_str()) {
                res.headers_mut().insert(policy.header(), v);
                applied = true;
            }
        }
    }
    if applied && !res.headers().contains_key(header::CACHE_CONTROL) {
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}
