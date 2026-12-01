//! axum conveniences (feature `axum`, axum 0.8).
//!
//! * [`CspNonce`] and [`SignedIn`] are extractors (`Option<SignedIn>` too).
//! * The client address is read from axum's `ConnectInfo<SocketAddr>` as well as a plain
//!   `SocketAddr` extension, so `into_make_service_with_connect_info::<SocketAddr>()` just
//!   works for [`ClientIp`](crate::ClientIp) and the rate limit.
//! * [`report_route`] is a ready CSP report endpoint.
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, OptionalFromRequestParts};
use axum::http::request::Parts;
use axum::http::{Extensions, StatusCode};
use axum::routing::{post, MethodRouter};

use crate::{CspNonce, Report, ReportCollector, SignedIn};

/// The peer address axum's `ConnectInfo<SocketAddr>` (or a bare `SocketAddr`) carries.
#[must_use]
pub fn peer_ip(ext: &Extensions) -> Option<IpAddr> {
    ext.get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .or_else(|| ext.get::<SocketAddr>().map(SocketAddr::ip))
}

impl<S: Send + Sync> FromRequestParts<S> for CspNonce {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<CspNonce>()
            .cloned()
            .ok_or((StatusCode::INTERNAL_SERVER_ERROR, "CspNonce needs the Phalanx layer with csp_nonce(..)"))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for SignedIn {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<SignedIn>().copied().ok_or((StatusCode::UNAUTHORIZED, "Sign in first."))
    }
}

impl<S: Send + Sync> OptionalFromRequestParts<S> for SignedIn {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Option<Self>, Self::Rejection> {
        Ok(parts.extensions.get::<SignedIn>().copied())
    }
}

/// A `POST` route for CSP violation reports: bodies capped at 8 KiB, answered `204`, and
/// each report classified by `collector` and handed to `sink` (log the `New`, `Returned`
/// and `Unreadable` ones). Pair it with [`PhalanxBuilder::csp_report_uri`](crate::PhalanxBuilder::csp_report_uri).
///
/// ```
/// # use std::sync::Arc;
/// use tower_phalanx::{axum::report_route, Report, ReportCollector};
/// let reports = report_route::<()>(Arc::new(ReportCollector::default()), |r| {
///     if let Report::New { body } | Report::Returned { body, .. } = r {
///         eprintln!("csp: {body}");
///     }
/// });
/// let app: axum::Router = axum::Router::new().route("/csp-report", reports);
/// # let _ = app;
/// ```
pub fn report_route<S>(
    collector: Arc<ReportCollector>,
    sink: impl Fn(&Report) + Clone + Send + Sync + 'static,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(move |body: Bytes| async move {
        sink(&collector.ingest(&body));
        StatusCode::NO_CONTENT
    })
    .layer(DefaultBodyLimit::max(8192))
}
