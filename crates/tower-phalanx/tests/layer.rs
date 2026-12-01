use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use http::{header, Request, Response, StatusCode};
use tower::{service_fn, Layer, ServiceExt};
use tower_phalanx::*;

async fn run(layer: &Phalanx, req: Request<String>, content_type: &'static str) -> Response<String> {
    let svc = layer.layer(service_fn(move |req: Request<String>| async move {
        let nonce = req.extensions().get::<CspNonce>().map(ToString::to_string).unwrap_or_default();
        let mut res = Response::new(format!("<script nonce=\"{nonce}\"></script>"));
        res.headers_mut().insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        Ok::<_, Infallible>(res)
    }));
    svc.oneshot(req).await.unwrap()
}

fn page(path: &str) -> Request<String> {
    Request::get(path).header(header::ACCEPT, "text/html").body(String::new()).unwrap()
}

fn signed(path: &str, who: SignedIn) -> Request<String> {
    let mut req = page(path);
    req.extensions_mut().insert(who);
    req
}

/// A clock tests can move forward.
fn test_clock() -> (Arc<Mutex<Duration>>, impl Fn() -> Instant + Send + Sync + Clone + 'static) {
    let start = Instant::now();
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let o = offset.clone();
    (offset, move || start + *o.lock().unwrap())
}

// ── Layer ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn site_sends_a_fresh_nonce_on_html_only() {
    let layer = Phalanx::site().build();
    let a = run(&layer, page("/"), "text/html; charset=utf-8").await;
    let b = run(&layer, page("/"), "text/html").await;
    let csp_a = a.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_owned();
    let csp_b = b.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_owned();
    assert!(csp_a.contains("'nonce-"));
    assert_ne!(csp_a, csp_b, "nonce must change per response");
    let nonce = a.body().split('"').nth(1).unwrap();
    assert!(csp_a.contains(&format!("'nonce-{nonce}'")), "page and header carry the same nonce");
    assert_eq!(a.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(a.headers()[header::CACHE_CONTROL], "no-store", "a nonce'd page is not cached");

    let json = run(&layer, page("/data"), "application/json").await;
    let csp = json.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(!csp.contains("nonce"), "non-HTML keeps the static strict policy");
    assert!(!json.headers().contains_key(header::CACHE_CONTROL));
}

#[tokio::test]
async fn handler_policies_and_bodiless_responses_are_left_alone() {
    let layer = Phalanx::site().build();
    let svc = layer.layer(service_fn(|req: Request<String>| async move {
        let mut res = Response::new(String::new());
        res.headers_mut().insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
        if req.uri().path() == "/own" {
            res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, "default-src 'none'".parse().unwrap());
        } else {
            *res.status_mut() = StatusCode::NOT_MODIFIED;
        }
        Ok::<_, Infallible>(res)
    }));
    let own = svc.clone().oneshot(page("/own")).await.unwrap();
    assert_eq!(own.headers()[header::CONTENT_SECURITY_POLICY], "default-src 'none'");
    let cached = svc.oneshot(page("/x")).await.unwrap();
    assert!(!cached.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("nonce"));
}

#[tokio::test]
async fn report_only_report_uri_and_enforced_together() {
    let layer = Phalanx::site()
        .csp_nonce("default-src 'none'; script-src 'nonce-{nonce}'", CspMode::ReportOnly)
        .csp_report_uri("/csp-report")
        .require_login("/login")
        .build();
    let res = run(&layer, signed("/", SignedIn::new()), "text/html").await;
    assert!(res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().ends_with("; report-uri /csp-report"));
    let ro = res.headers()[header::CONTENT_SECURITY_POLICY_REPORT_ONLY].to_str().unwrap();
    assert!(ro.starts_with("default-src 'none'") && ro.ends_with("report-uri /csp-report"));
    let post = Request::post("/csp-report").body(String::new()).unwrap();
    assert_eq!(run(&layer, post, "text/plain").await.status(), StatusCode::OK, "the report path is public");
}

#[tokio::test]
async fn app_redirects_pages_and_refuses_api_when_signed_out() {
    let layer = Phalanx::app("/login").public("/health").build();
    let res = run(&layer, page("/reports?year=2026"), "text/html").await;
    assert_eq!(res.status(), StatusCode::FOUND);
    assert_eq!(res.headers()[header::LOCATION], "/login?next=/reports%3Fyear%3D2026");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "refusals still get the headers");

    let api = run(&layer, page("/api/items"), "application/json").await;
    assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
    let post = run(&layer, Request::post("/reports").body(String::new()).unwrap(), "text/html").await;
    assert_eq!(post.status(), StatusCode::UNAUTHORIZED);

    for open in ["/login", "/health", "/static/app.js", "/static"] {
        assert_eq!(run(&layer, page(open), "text/html").await.status(), StatusCode::OK, "{open}");
    }
    for closed in ["/staticfoo", "/static/../admin", "/static/%2e%2e/admin", "/static/..%2fadmin", "/static\\..\\admin", "/health/x"]
    {
        assert_ne!(run(&layer, page(closed), "text/html").await.status(), StatusCode::OK, "{closed}");
    }
}

#[tokio::test]
async fn a_login_url_with_a_query_does_not_loop() {
    let layer = Phalanx::builder().require_login("/login?from=gate").build();
    assert_eq!(run(&layer, page("/login"), "text/html").await.status(), StatusCode::OK);
    let res = run(&layer, page("/x"), "text/html").await;
    assert_eq!(res.headers()[header::LOCATION], "/login?from=gate&next=/x");
}

#[tokio::test]
async fn signed_in_passes_and_owed_password_change_holds() {
    let layer = Phalanx::app("/login").build();
    assert_eq!(run(&layer, signed("/reports", SignedIn::new()), "text/html").await.status(), StatusCode::OK);

    let owed = SignedIn::new().must_change_password(true);
    let res = run(&layer, signed("/reports", owed), "text/html").await;
    assert_eq!(res.status(), StatusCode::FOUND);
    assert_eq!(res.headers()[header::LOCATION], "/password");
    for allowed in ["/password", "/logout", "/logout/all", "/static/a.css"] {
        assert_eq!(run(&layer, signed(allowed, owed), "text/html").await.status(), StatusCode::OK, "{allowed}");
    }
    assert_eq!(run(&layer, signed("/logoutfoo", owed), "text/html").await.status(), StatusCode::FOUND);
    assert_eq!(run(&layer, signed("/api/x", owed), "application/json").await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn login_report_only_lets_through_and_reports() {
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    // Any order: the report-only hook before require_login.
    let layer = Phalanx::builder()
        .login_report_only(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .public("/open")
        .require_login("/login")
        .build();
    assert_eq!(run(&layer, page("/secret"), "text/html").await.status(), StatusCode::OK);
    assert_eq!(run(&layer, page("/open"), "text/html").await.status(), StatusCode::OK);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[test]
fn settings_that_cannot_work_are_reported() {
    assert_eq!(Phalanx::builder().public("/x").try_build().err(), Some(BuildError::PublicWithoutLogin));
    assert_eq!(
        Phalanx::builder().allow_during_password_change("/x").try_build().err(),
        Some(BuildError::AllowedWithoutPasswordChange)
    );
    assert!(matches!(Phalanx::builder().csp_nonce("bad\nvalue", CspMode::Enforce).try_build(), Err(BuildError::BadCsp(_))));
    let panic = std::panic::catch_unwind(|| Phalanx::builder().public("/x").build()).unwrap_err();
    assert!(panic.downcast_ref::<String>().unwrap().contains("require_login"));
}

// ── Lockout ─────────────────────────────────────────────────────────────────

const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));

fn ip(n: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
}

#[test]
fn lockout_counts_failures_and_resets_on_success() {
    let lockout = Lockout::new(MemoryStore::default(), 3, Duration::from_secs(60));
    for _ in 0..2 {
        lockout.claim("Alice", IP).unwrap().failed();
    }
    lockout.claim(" alice ", IP).unwrap().succeeded();
    for _ in 0..3 {
        drop(lockout.claim("alice", IP).unwrap());
    }
    let locked = lockout.claim("ALICE", IP).unwrap_err();
    assert_eq!(locked.scope, LockScope::Address);
    assert!(locked.until.is_some());
    assert!(locked.retry_after <= Duration::from_secs(60));
    assert!(lockout.claim("alice", ip(1)).is_ok(), "another address is not held");
    lockout.unlock("alice");
    lockout.claim("alice", IP).unwrap().succeeded();
    assert_eq!(lockout.limits(), (3, 1));
}

#[test]
fn account_ceiling_stops_a_spray_and_gives_back_unused_attempts() {
    let events = Arc::new(AtomicUsize::new(0));
    let e = events.clone();
    let lockout = Lockout::new(MemoryStore::default(), 2, Duration::from_secs(60)).account_limit(5).on_lock(move |ev| {
        if ev.scope == LockScope::Account {
            e.fetch_add(1, Ordering::SeqCst);
        }
    });
    let allowed = (0..20).filter(|&i| lockout.claim("bob", ip(i)).is_ok()).count();
    assert_eq!(allowed, 5);
    assert_eq!(events.load(Ordering::SeqCst), 1);
    assert_eq!(lockout.claim("bob", IP).unwrap_err().scope, LockScope::Account);
    lockout.unlock("bob");
    // The ceiling refused ip(9) earlier without checking a password: its pair count is untouched.
    for _ in 0..2 {
        drop(lockout.claim("bob", ip(9)).unwrap());
    }
}

#[test]
fn an_address_that_signed_in_before_is_not_held_by_the_ceiling() {
    let lockout = Lockout::new(MemoryStore::default(), 2, Duration::from_secs(60)).account_limit(4);
    lockout.claim("erin", IP).unwrap().succeeded();
    for i in 0..10 {
        let _ = lockout.claim("erin", ip(i));
    }
    assert!(lockout.claim("erin", ip(200)).is_err(), "strangers are held");
    lockout.claim("erin", IP).unwrap().succeeded();
    let open = Lockout::new(MemoryStore::default(), 1, Duration::from_secs(60)).without_account_limit();
    assert!((0..50).all(|i| open.claim("fay", ip(i)).is_ok()));
}

#[test]
fn ipv6_counts_per_64_and_mapped_ipv4_is_ipv4() {
    let lockout = Lockout::new(MemoryStore::default(), 2, Duration::from_secs(60)).without_account_limit();
    let net = |last: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, last));
    drop(lockout.claim("gus", net(1)).unwrap());
    drop(lockout.claim("gus", net(2)).unwrap());
    assert!(lockout.claim("gus", net(3)).is_err(), "the whole /64 shares one count");
    assert!(lockout.claim("gus", IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 3, 0, 0, 0, 1))).is_ok());

    drop(lockout.claim("hal", IP).unwrap());
    let IpAddr::V4(v4) = IP else { unreachable!() };
    drop(lockout.claim("hal", IpAddr::V6(v4.to_ipv6_mapped())).unwrap());
    assert!(lockout.claim("hal", IP).is_err());
}

#[test]
fn a_burst_gets_exactly_the_limit() {
    for (per_pair, account, expect) in [(5, None, 5), (2, Some(7), 7)] {
        let mut lockout = Lockout::new(MemoryStore::default(), per_pair, Duration::from_secs(60));
        lockout = match account {
            Some(n) => lockout.account_limit(n),
            None => lockout.without_account_limit(),
        };
        let lockout = Arc::new(lockout);
        let gate = Arc::new(Barrier::new(40));
        let handles: Vec<_> = (0..40)
            .map(|i| {
                let (lockout, gate) = (lockout.clone(), gate.clone());
                let from = if account.is_some() { ip(i) } else { IP };
                std::thread::spawn(move || {
                    gate.wait();
                    lockout.claim("carol", from).is_ok()
                })
            })
            .collect();
        let allowed = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(allowed, expect);
    }
}

#[test]
fn locks_expire() {
    let (offset, clock) = test_clock();
    let lockout = Lockout::new(MemoryStore::default().clock(clock), 1, Duration::from_secs(60));
    drop(lockout.claim("dan", IP).unwrap());
    assert!(lockout.claim("dan", IP).is_err());
    *offset.lock().unwrap() = Duration::from_secs(61);
    assert!(lockout.claim("dan", IP).is_ok());
}

#[test]
fn a_flood_of_made_up_names_cannot_evict_a_live_lock() {
    let lockout = Lockout::new(MemoryStore::new(1000), 2, Duration::from_secs(60));
    drop(lockout.claim("victim", IP).unwrap());
    drop(lockout.claim("victim", IP).unwrap());
    for i in 0..5000 {
        let _ = lockout.claim(&format!("fake{i}"), IP);
    }
    assert!(lockout.claim("victim", IP).is_err(), "the lock survived the flood");
}

#[test]
fn memory_store_sweeps_expired_keys_and_survives_huge_ttls() {
    let (offset, clock) = test_clock();
    let store = MemoryStore::new(10).clock(clock);
    for i in 0..10 {
        assert_eq!(store.incr_below(&format!("k{i}"), 5, Duration::from_secs(1)), Some(1));
    }
    assert_eq!(store.incr_below("new", 5, Duration::from_secs(1)), None, "full of live keys: refused");
    *offset.lock().unwrap() = Duration::from_secs(2);
    assert_eq!(store.incr_below("new", 5, Duration::MAX), Some(1), "expired keys make room; MAX does not panic");
    store.set("x", 1, Duration::MAX);
    assert_eq!(store.get("new"), Some(1));
    let _ = Lockout::new(MemoryStore::default(), 1, Duration::MAX).claim("a", IP);
}

// ── Passwords and notices ───────────────────────────────────────────────────

#[test]
fn pbkdf2_matches_the_published_vectors() {
    let hex = |b: [u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(
        hex(passwords::pbkdf2_sha256(b"password", b"salt", 1)),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    assert_eq!(
        hex(passwords::pbkdf2_sha256(b"password", b"salt", 4096)),
        "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
    );
}

#[test]
fn django_hashes_are_read_as_they_are() {
    // Django 4.x make_password("hunter2", salt="AbCdEf+/=123", hasher="pbkdf2_sha256") at 1000 iterations,
    // recomputed here from the published algorithm so the format and the maths are both checked.
    let raw = passwords::pbkdf2_sha256(b"hunter2", b"AbCdEf+/=123", 1000);
    let encoded = format!("pbkdf2_sha256$1000$AbCdEf+/=123${}", base64_std(&raw));
    let parsed: Pbkdf2Hash = encoded.parse().unwrap();
    assert!(parsed.verify("hunter2"));
    assert_eq!(parsed.to_string(), encoded, "round trip");
}

fn base64_std(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(T[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn known_passwords_round_trip_and_parse_strictly() {
    let entry = Pbkdf2Hash::new("Welcome123", 1000).to_string();
    assert!(entry.starts_with("pbkdf2_sha256$1000$"));
    let known = KnownPasswords::from_hashes([entry.as_str()]).unwrap();
    assert!(known.is_known("Welcome123"));
    assert!(!known.is_known("welcome123"));
    assert!(!known.is_known(&"x".repeat(5000)), "very long passwords are not hashed");
    assert_eq!(known.len(), 1);
    for bad in ["", "md5$1$a$b", "pbkdf2_sha256$0$s$AAAA", "pbkdf2_sha256$10$s$notbase64!", "pbkdf2_sha256$10$$AAAA",
        "pbkdf2_sha256$99999999$s$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="] {
        assert!(bad.parse::<Pbkdf2Hash>().is_err(), "{bad}");
    }
}

#[test]
fn refusals_say_the_same_for_every_account_unless_the_hint_is_chosen() {
    let entry = Pbkdf2Hash::new("Welcome123", 1000).to_string();
    let known = KnownPasswords::from_hashes([entry.as_str()]).unwrap();
    let words = Refusals::default();
    let plain = words.wrong_password((5, 15));
    assert_eq!(plain.kind, NoticeKind::Error);
    assert!(plain.lines[0].contains("5 wrong tries") && plain.lines[0].contains("15 minutes"));

    assert_eq!(words.wrong_password_with_old_hint(&known, "Welcome123", || true, (5, 15)).kind, NoticeKind::Info);
    assert_eq!(words.wrong_password_with_old_hint(&known, "Welcome123", || false, (5, 15)), plain);
    let mut asked = false;
    let n = words.wrong_password_with_old_hint(&known, "guess", || {
        asked = true;
        true
    }, (5, 15));
    assert_eq!(n, plain);
    assert!(!asked, "the account is not looked up for an ordinary wrong password");

    let locked = Locked::new(LockScope::Address, Duration::from_secs(61));
    assert!(words.locked(&locked).lines[0].contains("2 minutes"));
    assert_eq!(NoticeKind::Warning.as_str(), "warning");
}

// ── Media, redirects, scope, revocation, reports ────────────────────────────

#[test]
fn media_policy() {
    let policy = MediaPolicy::new().public_folder("icons");
    assert_eq!(policy.decide("../etc/passwd", true), MediaAccess::NotFound);
    assert_eq!(policy.decide("reports/q3.pdf", false), MediaAccess::SignIn);
    assert!(matches!(policy.decide("icons/a.png", false), MediaAccess::Serve(_)));
    assert_eq!(policy.decide("icons/../reports/q3.pdf", false), MediaAccess::SignIn);
    let MediaAccess::Serve(file) = policy.decide("uploads/./x/../page #1?.html", true) else { panic!() };
    assert_eq!(file.path(), "uploads/page #1?.html");
    assert!(file.is_active());
    let res: Response<String> = file.accel_response("/protected/");
    assert_eq!(res.headers()["x-accel-redirect"], "/protected/uploads/page%20%231%3F.html");
    assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().starts_with("sandbox"));
    let MediaAccess::Serve(plain) = policy.decide("a/report.pdf", true) else { panic!() };
    assert!(!plain.is_active());
}

#[test]
fn upload_paths_a_file_system_could_misread_are_refused() {
    for bad in ["C:/windows/x", "C:x", "a/file.txt:stream", "CON", "a/nul.txt", "a/com1", "a/x.html.", "a/x.html ",
        "a/\u{1}b", "\\\\server\\share", "/etc/passwd", "", "..", "a/../.."] {
        assert_eq!(clean_path(bad), None, "{bad:?}");
    }
    assert_eq!(clean_path("a//b/./c").as_deref(), Some("a/b/c"));
    assert_eq!(clean_path("console/connect.txt").as_deref(), Some("console/connect.txt"));
}

#[test]
fn redirects() {
    let ok = |n: &str| safe_next(n, "app.example", true);
    assert_eq!(ok("/reports?x=1").as_deref(), Some("/reports?x=1"));
    assert_eq!(ok("//dashboard/").as_deref(), Some("/dashboard/"));
    assert_eq!(ok("https://app.example/a").as_deref(), Some("https://app.example/a"));
    for bad in ["https://evil.example/", "http://app.example/", "/\\evil.example", "\\\\evil", "https:/\\evil",
        "javascript:alert(1)", "https:evil", "https://app.example@evil.example/", "/a\nb", "/a\tb", ""] {
        assert_eq!(ok(bad), None, "{bad:?}");
    }
    assert_eq!(safe_next("http://app.example/", "app.example", false).as_deref(), Some("http://app.example/"));
}

struct Doc {
    owner: u32,
}

impl Visible<u32> for Doc {
    fn visible_to(&self, user: &u32) -> bool {
        self.owner == *user
    }
}

#[test]
fn not_yours_looks_like_missing() {
    assert!(scope::open(Some(Doc { owner: 1 }), &1).is_ok());
    assert_eq!(scope::open(Some(Doc { owner: 1 }), &2).err(), Some(NotFound));
    assert_eq!(scope::open(None::<Doc>, &1).err(), Some(NotFound));
    assert_eq!(StatusCode::from(NotFound), StatusCode::NOT_FOUND);
}

#[test]
fn revocations_expire_never_drop_live_entries_and_survive_huge_spans() {
    let (offset, clock) = test_clock();
    let list = Revocations::new(2).clock(clock);
    list.revoke("a", Duration::from_secs(10)).unwrap();
    list.revoke("b", Duration::MAX).unwrap();
    assert!(list.revoke("c", Duration::from_secs(10)).is_err());
    list.revoke("a", Duration::from_secs(20)).unwrap();
    assert!(list.is_revoked(&"a"));
    *offset.lock().unwrap() = Duration::from_secs(21);
    assert!(!list.is_revoked(&"a"));
    list.revoke("c", Duration::from_secs(10)).unwrap();
    assert!(list.is_revoked(&"b") && list.is_revoked(&"c"));
}

#[test]
fn reports_are_logged_once_per_window_and_floods_are_capped() {
    let (offset, clock) = test_clock();
    let reports = ReportCollector::new(Duration::from_secs(60)).max_new_per_window(3).clock(clock);
    let body = br#"{"csp-report":{"document-uri":"https://a.example/p?x=1","violated-directive":"script-src","blocked-uri":"inline"}}"#;
    let same_page = br#"{"csp-report":{"document-uri":"https://a.example/p?x=2","violated-directive":"script-src","blocked-uri":"inline"}}"#;
    assert!(matches!(reports.ingest(body), Report::New { .. }));
    assert_eq!(reports.ingest(same_page), Report::Repeat);
    assert_eq!(reports.ingest(body), Report::Repeat);
    let api = br#"[{"type":"csp-violation","body":{"note":"effectiveDirective","documentURL":"https://a.example/","effectiveDirective":"img-src","blockedURL":"https://x.example/a.png"}}]"#;
    assert!(matches!(reports.ingest(api), Report::New { .. }), "a value equal to a key name is skipped");
    let Report::Unreadable { body: junk } = reports.ingest(b"not json\nFAKE LOG LINE") else { panic!() };
    assert!(!junk.contains('\n'), "control characters are escaped");
    assert_eq!(reports.ingest(b"not json\nFAKE LOG LINE"), Report::Repeat, "junk is grouped too");
    assert_eq!(reports.ingest(br#"{"csp-report":{"violated-directive":"x","blocked-uri":"y1"}}"#), Report::Dropped);

    *offset.lock().unwrap() = Duration::from_secs(61);
    assert!(matches!(reports.ingest(body), Report::Returned { repeats: 2, .. }));
}
