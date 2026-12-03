# tower-phalanx

Secure-by-default for axum and tower. One layer gives you strict headers, CSRF
protection, a CSP nonce on every page and sign-in required everywhere. A few small
tools cover the sign-in and upload handlers: a lockout that holds under bursts, a
known-password check, refusal messages that don't reveal accounts, locked-down
uploads, safe redirects and token revocation.

Every piece answers a fault that penetration tests found in a real web app used by
thousands of people.

```toml
[dependencies]
tower-phalanx = { version = "0.1", features = ["axum"] }
```

## Five-minute start

```rust
use std::net::SocketAddr;
use axum::{middleware, routing::get, Router};
use tower_phalanx::Phalanx;

let app = Router::new()
    .route("/", get(home))
    .route("/login", get(login_form).post(sign_in))
    .route("/health", get(|| async { "ok" }))
    .layer(Phalanx::app("/login").public("/health").build())
    .layer(middleware::from_fn(session)); // outermost: inserts SignedIn (below)

axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
```

`Phalanx::app("/login")` gives you the following:

- Security headers: CSP, `nosniff`, frame denial, COOP/CORP, referrer and permissions policies.
- Browser writes from other sites are refused (CSRF).
- A fresh CSP nonce on every HTML page.
- Every path needs a session, except `/login`, `/static/` and the paths you open with `.public(..)`.
  - Pages without a session are redirected to `/login?next=...`.
  - Anything else gets `401`, and `/api/` always gets JSON.
- A caller who owes a password change is held on `/password`.

Just a public website? Use `Phalanx::site().build()`.

## The one rule: your session layer goes outside

In axum, the last `.layer()` runs first. Your session middleware must run before
Phalanx, so add it after:

```text
request → your session layer → Phalanx → your routes
           inserts SignedIn     checks it
```

```rust
use axum::{extract::Request, middleware::Next, response::Response};
use tower_phalanx::SignedIn;

async fn session(mut req: Request, next: Next) -> Response {
    if let Some(user) = load_user(&req).await {
        req.extensions_mut().insert(SignedIn::new().must_change_password(user.on_default_password));
    }
    next.run(req).await
}
```

## The nonce in templates

```rust
async fn home(nonce: tower_phalanx::CspNonce) -> Html<String> {
    Html(format!(r#"<script nonce="{nonce}">start()</script>"#))
}
```

The nonce is drawn only when a page needs one. Pages that carry it get
`Cache-Control: no-store` unless you set your own caching.

## A sign-in handler

```rust
use tower_phalanx::{safe_next, ClientIp, KnownPasswords, Lockout, Refusals};

async fn sign_in(State(s): State<Arc<Auth>>, Extension(ClientIp(ip)): Extension<ClientIp>, Form(f): Form<Login>) -> Response {
    // 1. Take an attempt BEFORE checking the password; this is what holds under bursts.
    let attempt = match s.lockout.claim(&f.user, ip) {
        Ok(a) => a,
        Err(locked) => return login_page(s.refusals.locked(&locked)),
    };
    // 2. Check the password (and the known-password list) off the async executor.
    if verify(&f.user, &f.password).await {
        attempt.succeeded();
        let known = s.known.clone();
        let password = f.password.clone();
        let on_default = tokio::task::spawn_blocking(move || known.is_known(&password)).await.unwrap_or(false);
        start_session(&f.user, on_default); // SignedIn::new().must_change_password(on_default)
        return Redirect::to(&safe_next(&f.next, "app.example", true).unwrap_or_else(|| "/".into())).into_response();
    }
    attempt.failed();
    login_page(s.refusals.wrong_password(s.lockout.limits()))
}
```

- **`Lockout`** counts per (account, address), with a ceiling per account against password spraying.
  - IPv6 is counted per /64.
  - A burst of 40 simultaneous guesses gets exactly the limit (this is tested).
  - Trade-off: the account ceiling lets someone who can reach you from many addresses lock an account.
    - An address that has signed in successfully before is exempt from the ceiling.
    - `.without_account_limit()` turns the ceiling off.
  - `MemoryStore` is for one server. For several, implement `SlotStore` (one atomic increment-if-below) over Redis or your database.
- **`KnownPasswords`** holds only slow PBKDF2 hashes (Django's format), never the values.
  - Build entries with `Pbkdf2Hash::new("the-old-default", 600_000).to_string()`.
- **`Refusals::wrong_password`** says the same thing for every account, existing or not.
  - `wrong_password_with_old_hint` tells someone who typed a shared default password that it's their old one.
  - That hint reveals which accounts exist to anyone who knows the default, so it's opt-in.

## Uploads

```rust
use tower_phalanx::{MediaAccess, MediaPolicy, SignedIn};

async fn media(Path(p): Path<String>, who: Option<SignedIn>, State(m): State<MediaPolicy>) -> Response {
    match m.decide(&p, who.is_some()) {
        MediaAccess::Serve(file) => file.accel_response("/protected"),
        MediaAccess::SignIn => Redirect::to("/login").into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
```

`decide` refuses the following:

- Paths that climb out with `..`
- Absolute paths
- Windows drive letters and device names
- Trailing dots and spaces
- Control characters

`accel_response` hands the file to nginx with `X-Accel-Redirect`. **nginx drops the
response's other headers when it does that**, so set `nosniff` and the no-script sandbox
for uploaded HTML/SVG in the internal location:

```nginx
map $uri $upload_csp {
    default "";
    ~*\.(html?|xht(ml?)?|shtml?|svgz?|xml|xslt?|mht(ml)?)$ "sandbox allow-same-origin allow-popups allow-popups-to-escape-sandbox; script-src 'none'; object-src 'none'";
}
location /protected/ {
    internal;
    alias /srv/uploads/;
    add_header X-Content-Type-Options nosniff always;
    add_header Content-Security-Policy $upload_csp always;
}
```

## CSP reports

```rust
use tower_phalanx::{axum::report_route, Report, ReportCollector};

let app = Router::new()
    .route("/csp-report", report_route(Arc::new(ReportCollector::default()), |r| {
        if let Report::New { body } | Report::Returned { body, .. } | Report::Unreadable { body } = r {
            tracing::warn!(csp = %body);
        }
    }))
    .layer(Phalanx::site().csp_report_uri("/csp-report").build());
```

- Each distinct violation is logged once per hour and counted after that.
- New ones are capped per window.
- Bodies are capped and escaped, so a flood of fake reports can't bury the real one or forge log lines.

## Rolling out on an existing app

- **Sign-in:** `.login_report_only(|path| tracing::info!(path, "would refuse"))` lets everything through and reports what would have been refused. Read the reports for a week, open what should be public, then remove the line.
- **CSP:** `.csp_nonce(STRICTER, CspMode::ReportOnly)` alongside your enforced policy trials a stricter one in the same way.

## More

- **`safe_next`:** refuses redirects to other hosts and schemes, `/\evil` tricks and control characters.
- **`scope::open(record, &user)`:** returns the record only if `Visible::visible_to` says so. Otherwise it returns `NotFound`, the same 404 as a missing record, so changing an id in the URL reveals nothing.
- **`Revocations`:** keeps withdrawn token ids until they would have expired.
  - Memory is bounded.
  - It never forgets a live revocation: when full it says so (`Full`).
- **Outer layer:** `.bulwark(|b| ...)` reaches the outer [`tower-bulwark`](https://crates.io/crates/tower-bulwark) for HSTS, a trusted proxy, extra origins, rate limits and custom rules.
- **Bad settings:** builder methods work in any order. `try_build()` reports settings that can't work, and `build()` panics on them at start-up.

## Features and MSRV

- **`rate-limit`** (default): per-address rate limiting through [`windowgate`](https://crates.io/crates/windowgate).
- **`axum`**: axum 0.8 support.
  - Extractors for `CspNonce` and `SignedIn`.
  - `ConnectInfo<SocketAddr>` is read for the client address.
  - `axum::report_route`.

The crate supports Rust 1.88 (its RustCrypto and getrandom dependencies need it). No `unsafe` code.

**Post-quantum:** nothing here uses public-key cryptography. Nonces come from the operating system's random source, and the hashes are SHA-256, HMAC and PBKDF2 at 256 bits, all of which hold up against quantum computers. Protecting the traffic itself is the TLS layer's job. Terminate TLS somewhere that offers X25519MLKEM768 (Caddy 2.10+, nginx with OpenSSL 3.5+, rustls with aws-lc-rs, Cloudflare), and HSTS (`.bulwark(|b| b.hsts(..))`) keeps browsers on it.

## Related crates

- `tower-helmet` and `axum-csp` stop at headers.
- `tower-sessions` and `axum-login` hold your session.

Phalanx sits outside them and makes "signed in" the default for every route.

License: MIT OR Apache-2.0
