//! Offline tests of auth against a local OAuth-ish server: refresh, terminal errors, the loopback callback and
//! the Google credential path. No real service is contacted.

use axum::extract::State;
use axum::routing::post;
use axum::{Form, Json, Router};
use drakon_runtime::auth::{
    auth_base, check_id_token, AuthStore, Callback, NeedLogin, RefreshError, PLAN_SCOPE, TERMINAL_REFRESH_ERRORS,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Server {
    /// Bodies the token endpoint received.
    seen: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    /// The next token answers, in order, as (status, body).
    answers: Arc<Mutex<Vec<(u16, Value)>>>,
}

async fn token(
    State(server): State<Server>,
    Form(fields): Form<BTreeMap<String, String>>,
) -> (axum::http::StatusCode, Json<Value>) {
    server.seen.lock().unwrap().push(fields);
    let (status, body) = server.answers.lock().unwrap().pop().unwrap_or((
        200,
        json!({"access_token": "fresh", "refresh_token": "rotated", "expires_in": 3600}),
    ));
    (axum::http::StatusCode::from_u16(status).unwrap(), Json(body))
}

async fn start(server: Server) -> String {
    let app = Router::new()
        .route("/api/accounts/oauth/token", post(token))
        .with_state(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn store_with_account(dir: &tempfile::TempDir, expires_at: f64) -> AuthStore {
    let store = AuthStore::new(Some(dir.path().join("home")));
    let data = json!({
        "active": "u1",
        "accounts": {"u1": {
            "subject": "u1", "client_id": "issued-client", "access_token": "old", "refresh_token": "r1",
            "expires_at": expires_at, "plan_usage": true
        }}
    });
    store.save(&data).unwrap();
    store
}

/// Run *future* with `DRAKON_AUTH_BASE` set. The auth base is process-wide, so these tests serialize on one
/// environment mutation; the guard is held for the whole call on purpose (the awaits inside must not see it change).
#[allow(clippy::await_holding_lock)]
async fn with_auth_base<T>(base: String, future: impl std::future::Future<Output = T>) -> T {
    let _guard = AUTH_ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("DRAKON_AUTH_BASE", base);
    let out = future.await;
    std::env::remove_var("DRAKON_AUTH_BASE");
    out
}

/// One lock for this file's environment changes (the Google and auth-base variables are process-wide).
static AUTH_ENV: Mutex<()> = Mutex::new(());

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[tokio::test]
async fn a_valid_token_is_returned_without_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_account(&dir, now() + 3600.0);
    let server = Server::default();
    let base = start(server.clone()).await;
    with_auth_base(base, async {
        assert_eq!(store.access_token(false, Duration::from_secs(5)).await.unwrap(), "old");
        assert!(server.seen.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_nearly_expired_token_is_refreshed_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_account(&dir, now() + 10.0);
    let server = Server::default();
    let base = start(server.clone()).await;
    with_auth_base(base, async {
        assert_eq!(
            store.access_token(false, Duration::from_secs(5)).await.unwrap(),
            "fresh"
        );
        let seen = server.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["grant_type"], "refresh_token");
        assert_eq!(seen[0]["refresh_token"], "r1");
        assert_eq!(seen[0]["client_id"], "issued-client");
        assert_eq!(seen[0]["resource"], "https://api.openai.com/v1");
        // The rotated refresh token was saved for the next refresh.
        let acct = store.active().unwrap();
        assert_eq!(acct["refresh_token"], "rotated");
        assert_eq!(acct["access_token"], "fresh");
    })
    .await;
}

#[tokio::test]
async fn a_terminal_refresh_error_clears_the_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_account(&dir, now() + 10.0);
    let server = Server::default();
    server.answers.lock().unwrap().push((
        400,
        json!({"error": {"code": TERMINAL_REFRESH_ERRORS[0], "message": "expired"}}),
    ));
    let base = start(server).await;
    with_auth_base(base, async {
        match store.access_token(false, Duration::from_secs(5)).await {
            Err(RefreshError::Login(NeedLogin(message))) => {
                assert!(message.contains("no longer valid"), "{message}");
                assert!(message.contains("drakon login"), "{message}");
            }
            other => panic!("expected NeedLogin, got {other:?}"),
        }
        let acct = store.active().unwrap();
        assert!(!acct.contains_key("refresh_token"));
        assert!(!acct.contains_key("access_token"));
        // The issued client ID is kept, so a later sign-in reuses the registration.
        assert_eq!(acct["client_id"], "issued-client");
    })
    .await;
}

#[tokio::test]
async fn a_temporary_refresh_error_keeps_the_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_account(&dir, now() + 10.0);
    let server = Server::default();
    server
        .answers
        .lock()
        .unwrap()
        .push((503, json!({"error": "overloaded"})));
    let base = start(server).await;
    with_auth_base(base, async {
        match store.access_token(false, Duration::from_secs(5)).await {
            Err(RefreshError::Temporary(error)) => assert!(error.0.contains("token refresh failed")),
            other => panic!("expected a temporary error, got {other:?}"),
        }
        assert!(store.active().unwrap().contains_key("refresh_token"));
    })
    .await;
}

#[tokio::test]
async fn no_account_needs_login() {
    let dir = tempfile::tempdir().unwrap();
    let store = AuthStore::new(Some(dir.path().to_path_buf()));
    match store.access_token(false, Duration::from_secs(1)).await {
        Err(RefreshError::Login(NeedLogin(message))) => assert!(message.contains("drakon login")),
        other => panic!("expected NeedLogin, got {other:?}"),
    }
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn the_loopback_callback_delivers_the_code() {
    let cb = Callback::start("expected-state", 0).await.unwrap();
    let redirect = cb.redirect_uri();
    assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
    let client = loopback_client();
    let url = format!("{redirect}?code=the-code&state=expected-state&client_id=issued");
    let page = client.get(&url).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("Signed in with ChatGPT"));
    let result = cb.wait(Duration::from_secs(5)).await.unwrap();
    assert_eq!(result.get("code"), Some("the-code"));
    assert_eq!(result.get("client_id"), Some("issued"));
}

#[tokio::test]
async fn the_loopback_callback_refuses_a_wrong_state() {
    let cb = Callback::start("expected-state", 0).await.unwrap();
    let url = format!("{}?code=c&state=other", cb.redirect_uri());
    let page = loopback_client().get(&url).send().await.unwrap();
    assert_eq!(page.status(), 400);
    assert!(page.text().await.unwrap().contains("does not match"));
    // Like the Python listener, a mismatched state never completes the pending sign-in.
    assert!(cb.wait(Duration::from_millis(100)).await.is_err());
}

#[tokio::test]
async fn the_loopback_callback_reports_a_missing_code() {
    let cb = Callback::start("s", 0).await.unwrap();
    let url = format!("{}?state=s", cb.redirect_uri());
    let page = loopback_client().get(&url).send().await.unwrap();
    assert_eq!(page.status(), 400);
    let result = cb.wait(Duration::from_secs(5)).await.unwrap();
    assert_eq!(result.get("error"), Some("missing_code"));
}

#[tokio::test]
async fn the_callback_times_out() {
    let cb = Callback::start("s", 0).await.unwrap();
    assert!(cb.wait(Duration::from_millis(50)).await.is_err());
}

#[tokio::test]
async fn a_page_outside_the_callback_path_is_404() {
    let cb = Callback::start("s", 0).await.unwrap();
    let url = format!("http://127.0.0.1:{}/elsewhere", cb.port());
    assert_eq!(loopback_client().get(&url).send().await.unwrap().status(), 404);
}

#[test]
fn id_tokens_are_validated_against_the_issuer() {
    use drakon_runtime::auth::b64url;
    let _guard = AUTH_ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let claims = json!({"iss": auth_base(), "aud": ["client"], "exp": now() + 100.0, "nonce": "n", "sub": "s"});
    let token = format!(
        "{}.{}.x",
        b64url(b"{\"alg\":\"RS256\"}"),
        b64url(serde_json::to_string(&claims).unwrap().as_bytes())
    );
    assert_eq!(check_id_token(&token, "client", "n").unwrap()["sub"], "s");
    assert!(check_id_token(&token, "client", "wrong").is_err());
}

#[test]
fn plan_scope_is_part_of_the_requested_scopes() {
    assert!(drakon_runtime::auth::scope().contains(PLAN_SCOPE));
}

#[test]
fn google_credentials_prefer_the_named_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("creds.json");
    std::fs::write(&file, "{}").unwrap();
    let _guard = AUTH_ENV.lock().unwrap();
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &file);
    assert_eq!(drakon_runtime::auth::google_credentials_file(), Some(file.clone()));
    assert_eq!(drakon_runtime::auth::google_problem(), None);
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", dir.path().join("missing.json"));
    assert!(drakon_runtime::auth::google_problem()
        .unwrap()
        .contains("does not exist"));
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
}

// The environment lock is held across the token call on purpose: the variables must not change under it.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn google_authorized_user_credentials_refresh_through_the_token_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("adc.json");
    std::fs::write(
        &file,
        serde_json::to_string(&json!({
            "type": "authorized_user", "client_id": "cid", "client_secret": "secret",
            "refresh_token": "refresh"
        }))
        .unwrap(),
    )
    .unwrap();
    let seen: Arc<Mutex<Vec<BTreeMap<String, String>>>> = Arc::default();
    let app = Router::new().route(
        "/token",
        post(move |Form(fields): Form<BTreeMap<String, String>>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(fields);
                Json(json!({"access_token": "google-token", "expires_in": 3600}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let _guard = AUTH_ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &file);
    std::env::set_var("GOOGLE_TOKEN_ENDPOINT", format!("http://{addr}/token"));
    let result = drakon_runtime::auth::google_token(true).await;
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::remove_var("GOOGLE_TOKEN_ENDPOINT");
    assert_eq!(result.unwrap(), "google-token");
}

#[test]
fn the_usage_url_points_at_chatgpt() {
    assert_eq!(drakon_runtime::auth::USAGE_URL, "https://chatgpt.com/settings/usage");
}

const SERVICE_ACCOUNT_KEY: &str = include_str!("fixtures/service_account_key.pem");

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn google_service_account_rejects_an_untrusted_token_uri_without_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("adc.json");
    std::fs::write(
        &file,
        serde_json::to_string(&json!({
            "type": "service_account",
            "client_email": "sa@project.iam.gserviceaccount.com",
            "private_key": SERVICE_ACCOUNT_KEY,
            "token_uri": "https://evil.example/token"
        }))
        .unwrap(),
    )
    .unwrap();
    let seen: Arc<Mutex<Vec<BTreeMap<String, String>>>> = Arc::default();
    let seen_handler = Arc::clone(&seen);
    let app = Router::new().route(
        "/token",
        post(move |Form(fields): Form<BTreeMap<String, String>>| {
            let seen = seen_handler.clone();
            async move {
                seen.lock().unwrap().push(fields);
                Json(json!({"access_token": "unexpected"}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let _guard = AUTH_ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &file);
    std::env::set_var("GOOGLE_TOKEN_ENDPOINT", format!("http://{addr}/token"));
    let result = drakon_runtime::auth::google_token(true).await;
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::remove_var("GOOGLE_TOKEN_ENDPOINT");
    let err = result.expect_err("an untrusted token_uri must be refused");
    assert!(matches!(err, RefreshError::Login(_)), "unexpected error: {err}");
    assert!(err.to_string().contains("token_uri"), "{err}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "no request may be sent to an untrusted token_uri"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn google_service_account_accepts_the_configured_token_endpoint() {
    let seen: Arc<Mutex<Vec<BTreeMap<String, String>>>> = Arc::default();
    let seen_handler = Arc::clone(&seen);
    let app = Router::new().route(
        "/token",
        post(move |Form(fields): Form<BTreeMap<String, String>>| {
            let seen = seen_handler.clone();
            async move {
                seen.lock().unwrap().push(fields);
                Json(json!({"access_token": "google-token", "expires_in": 3600}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let endpoint = format!("http://{addr}/token");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("adc.json");
    std::fs::write(
        &file,
        serde_json::to_string(&json!({
            "type": "service_account",
            "client_email": "sa@project.iam.gserviceaccount.com",
            "private_key": SERVICE_ACCOUNT_KEY,
            "token_uri": endpoint
        }))
        .unwrap(),
    )
    .unwrap();
    let _guard = AUTH_ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &file);
    std::env::set_var("GOOGLE_TOKEN_ENDPOINT", &endpoint);
    let result = drakon_runtime::auth::google_token(true).await;
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::remove_var("GOOGLE_TOKEN_ENDPOINT");
    assert_eq!(result.unwrap(), "google-token");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["grant_type"], "urn:ietf:params:oauth:grant-type:jwt-bearer");
}

#[tokio::test]
async fn the_page_is_there_before_the_sign_in_goes_on_and_keeps_the_code_to_itself() {
    use std::io::{ErrorKind, Read, Write};

    for (query, status, title) in [
        ("code=SECRET-CODE&state=s", 200, "Signed in with ChatGPT"),
        (
            "error=access_denied%3Cscript%3E&state=s",
            400,
            "ChatGPT was not connected",
        ),
        ("state=s", 400, "The sign-in came back incomplete"),
    ] {
        let cb = Callback::start("s", 0).await.unwrap();
        let mut browser = std::net::TcpStream::connect(("127.0.0.1", cb.port())).unwrap();
        write!(
            browser,
            "GET /auth/callback?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        )
        .unwrap();
        cb.wait(Duration::from_secs(5)).await.unwrap();
        // The program may end here: all of the page has arrived, without waiting for any of it.
        drop(cb);
        browser.set_nonblocking(true).unwrap();
        let (mut page, mut part) = (Vec::new(), [0u8; 4096]);
        loop {
            match browser.read(&mut part) {
                Ok(0) => break,
                Ok(n) => page.extend_from_slice(&part[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => panic!("{err}"),
            }
        }
        let page = String::from_utf8(page).unwrap();
        let (head, body) = page.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
        assert!(
            head.contains(&format!("Content-Length: {}\r\n", body.len())),
            "cut off: {head}"
        );
        for header in [
            "Cache-Control: no-store",
            "Referrer-Policy: no-referrer",
            "default-src 'none'",
        ] {
            assert!(head.contains(header), "{header}: {head}");
        }
        assert!(body.contains(&format!("<h1>{title}</h1>")) && body.contains("aria-label=\"Drakon\""));
        assert!(!body.contains("{{") && !page.contains("SECRET-CODE") && !page.contains("access_denied"));
        assert!(
            !body.contains("src=") && !body.contains("url(http"),
            "a page without requests of its own"
        );
        // The policy allows one script, by its hash, and no fonts: anything else would be blocked without a word.
        assert_eq!(body.matches("<script").count(), 1, "one script");
        assert!(
            !body.contains("@font-face") && !body.contains("@import"),
            "no web fonts or imports"
        );
        assert!(
            body.contains("history.replaceState"),
            "the one-time code leaves the address bar"
        );
    }
}

#[tokio::test]
async fn terminal_refresh_error_preserves_tokens_rotated_externally() {
    // Simulate a race where another writer rotates auth.json while this refresh POST receives invalid_grant.
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_account(&dir, now() + 10.0);
    let auth_path = dir.path().join("home").join("auth.json");
    let auth_path_handler = auth_path.clone();
    let app = Router::new().route(
        "/api/accounts/oauth/token",
        post(move || {
            let auth_path = auth_path_handler.clone();
            async move {
                let rotated = json!({
                    "active": "u1",
                    "accounts": {"u1": {
                        "subject": "u1",
                        "client_id": "issued-client",
                        "access_token": "rotated-access",
                        "refresh_token": "r2",
                        "expires_at": now() + 3600.0,
                        "plan_usage": true
                    }}
                });
                std::fs::write(&auth_path, serde_json::to_string(&rotated).unwrap()).unwrap();
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant", "error_description": "already rotated"})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    with_auth_base(base, async {
        let token = store.access_token(false, Duration::from_secs(5)).await.unwrap();
        assert_eq!(token, "rotated-access");
        let acct = store.active().unwrap();
        assert_eq!(acct["refresh_token"], "r2");
        assert_eq!(acct["access_token"], "rotated-access");
    })
    .await;
}

#[tokio::test]
async fn concurrent_access_token_refresh_serializes_under_auth_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store_a = store_with_account(&dir, now() + 10.0);
    let store_b = AuthStore::new(Some(dir.path().join("home")));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_handler = Arc::clone(&calls);
    let app = Router::new().route(
        "/api/accounts/oauth/token",
        post(move || {
            let calls = Arc::clone(&calls_handler);
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                Json(json!({"access_token": "fresh-once", "refresh_token": "r2", "expires_in": 3600}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    with_auth_base(base, async {
        let (a, b) = tokio::join!(
            store_a.access_token(false, Duration::from_secs(5)),
            store_b.access_token(false, Duration::from_secs(5)),
        );
        assert_eq!(a.unwrap(), "fresh-once");
        assert_eq!(b.unwrap(), "fresh-once");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "auth.lock must serialize refresh POSTs"
        );
    })
    .await;
}

#[test]
fn corrupted_auth_json_is_not_wiped_by_set_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = home.join("auth.json");
    std::fs::write(&path, "{not valid json").unwrap();
    let store = AuthStore::new(Some(home));
    assert!(store.set_api_key("openai", Some("sk-test")).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not valid json");
}
