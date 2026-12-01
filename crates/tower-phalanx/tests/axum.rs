#![cfg(feature = "axum")]
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::response::Html;
use axum::routing::get;
use axum::{Extension, Router};
use tower::ServiceExt;
use tower_phalanx::axum::report_route;
use tower_phalanx::{ClientIp, CspNonce, Phalanx, Report, ReportCollector, SignedIn};

async fn page(nonce: CspNonce, who: Option<SignedIn>, ip: Option<Extension<ClientIp>>) -> Html<String> {
    Html(format!("{nonce}|{}|{}", who.is_some(), ip.map(|Extension(ClientIp(ip))| ip.to_string()).unwrap_or_default()))
}

#[tokio::test]
async fn extractors_connect_info_and_report_route() {
    let logged = Arc::new(Mutex::new(Vec::new()));
    let sink = logged.clone();
    let app = Router::new()
        .route("/", get(page))
        .route("/csp-report", report_route(Arc::new(ReportCollector::default()), move |r| {
            if let Report::New { body } = r {
                sink.lock().unwrap().push(body.clone());
            }
        }))
        .layer(Phalanx::site().csp_report_uri("/csp-report").build());

    let mut req = Request::get("/").header(header::ACCEPT, "text/html").body(Body::empty()).unwrap();
    req.extensions_mut().insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 4], 5000))));
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let csp = res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_owned();
    let body = axum::body::to_bytes(res.into_body(), 1 << 16).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let mut parts = text.split('|');
    let nonce = parts.next().unwrap();
    assert!(csp.contains(&format!("'nonce-{nonce}'")));
    assert_eq!(parts.next(), Some("false"));
    assert_eq!(parts.next(), Some("198.51.100.4"), "ConnectInfo is read without extra setup");

    let report = r#"{"csp-report":{"violated-directive":"script-src","blocked-uri":"https://x.example/a.js","document-uri":"https://a.example/"}}"#;
    let res = app
        .clone()
        .oneshot(
            Request::post("/csp-report")
                .header(header::CONTENT_TYPE, "application/csp-report")
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(report))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(logged.lock().unwrap().len(), 1);

    let huge = Request::post("/csp-report").header("sec-fetch-site", "same-origin").body(Body::from(vec![b'a'; 20_000])).unwrap();
    assert_eq!(app.oneshot(huge).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn signed_in_extractor_refuses_without_a_session() {
    let app = Router::new().route("/me", get(|_: SignedIn| async { "ok" }));
    let res = app.clone().oneshot(Request::get("/me").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let mut req = Request::get("/me").body(Body::empty()).unwrap();
    req.extensions_mut().insert(SignedIn::new());
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
}
