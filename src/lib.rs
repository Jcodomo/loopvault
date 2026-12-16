//! Loopvault server: search GIFs from several sources and save them to an account
//! you open with just your email (magic link or 6-digit code, no password).
//!
//! The JSON API under /api is shared by the web page and the future desktop app.
//! Browsers authenticate with a cookie; other clients send `Authorization: Bearer <token>`.

mod sources;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rand::{distributions::Alphanumeric, Rng};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sources::{Gif, SafeSearch, Sources};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const COOKIE: &str = "lv_session";
const LOGIN_TTL: i64 = 15 * 60;
const SESSION_TTL: i64 = 60 * 60 * 24 * 90;
const MAX_CODE_TRIES: i64 = 5;

#[derive(Clone)]
struct App {
    db: Arc<Mutex<Connection>>,
    sources: Sources,
    public_url: String,
    smtp: Option<Smtp>,
    show_codes: bool,
}

#[derive(Clone, Default)]
pub struct Smtp {
    pub host: String,
    pub user: String,
    pub pass: String,
    pub from: String,
}

type ApiResult = Result<Response, (StatusCode, Json<Value>)>;

fn err(code: StatusCode, msg: &str) -> (StatusCode, Json<Value>) {
    (code, Json(json!({ "error": msg })))
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn random_token() -> String {
    rand::thread_rng().sample_iter(&Alphanumeric).take(40).map(char::from).collect()
}

fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else { return };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            if std::env::var_os(k).is_none() {
                std::env::set_var(k, v);
            }
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn open_db(path: &str) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS users(
           id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, created_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS logins(
           token TEXT PRIMARY KEY, code TEXT NOT NULL, email TEXT NOT NULL,
           expires_at INTEGER NOT NULL, used INTEGER NOT NULL DEFAULT 0, tries INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS sessions(
           token TEXT PRIMARY KEY, user_id INTEGER NOT NULL, client TEXT NOT NULL,
           created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS saved(
           id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, source TEXT NOT NULL, source_id TEXT NOT NULL,
           title TEXT NOT NULL, url TEXT NOT NULL, preview TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL,
           created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, deleted INTEGER NOT NULL DEFAULT 0,
           UNIQUE(user_id, source, source_id));
         CREATE INDEX IF NOT EXISTS saved_sync ON saved(user_id, updated_at);",
    )?;
    // Added in 0.2.0; fails harmlessly when the column is already there.
    let _ = db.execute("ALTER TABLE users ADD COLUMN safe_search TEXT NOT NULL DEFAULT 'moderate'", []);
    // Added in 0.5.0.
    let _ = db.execute("ALTER TABLE users ADD COLUMN theme TEXT NOT NULL DEFAULT 'dark'", []);
    let _ = db.execute("ALTER TABLE users ADD COLUMN quality TEXT NOT NULL DEFAULT 'standard'", []);
    Ok(db)
}

/// Everything the server needs to run. `from_env` reads it the way the standalone server does.
#[derive(Clone, Default)]
pub struct ServerConfig {
    pub port: u16,
    /// Listen on 127.0.0.1 only, so nothing else on the network can reach it.
    pub local_only: bool,
    pub public_url: Option<String>,
    pub db_path: String,
    pub giphy_key: Option<String>,
    pub klipy_key: Option<String>,
    pub reddit_app: Option<(String, String)>,
    /// SerpApi key, for Google Images.
    pub serpapi_key: Option<String>,
    pub smtp: Option<Smtp>,
    /// Without email, hand the sign-in code back to the page. Only safe with `local_only`.
    pub show_codes: bool,
}

impl ServerConfig {
    pub fn from_env() -> Self {
        load_dotenv();
        let smtp = match (env("SMTP_HOST"), env("SMTP_USER"), env("SMTP_PASS"), env("SMTP_FROM")) {
            (Some(host), Some(user), Some(pass), Some(from)) => Some(Smtp { host, user, pass, from }),
            _ => None,
        };
        ServerConfig {
            port: env("PORT").and_then(|p| p.parse().ok()).unwrap_or(8080),
            local_only: env("LOCAL_ONLY").is_some_and(|v| v == "1" || v == "true"),
            public_url: env("PUBLIC_URL"),
            db_path: env("DATABASE_PATH").unwrap_or_else(|| "loopvault.db".into()),
            giphy_key: env("GIPHY_API_KEY"),
            klipy_key: env("KLIPY_API_KEY"),
            reddit_app: env("REDDIT_CLIENT_ID").zip(env("REDDIT_CLIENT_SECRET")),
            serpapi_key: env("SERPAPI_KEY"),
            smtp,
            show_codes: false,
        }
    }
}

/// Runs the server until the process ends. Returns an error if it can't start.
pub async fn serve(cfg: ServerConfig) -> Result<(), String> {
    let db = open_db(&cfg.db_path).map_err(|e| format!("can't open database {}: {e}", cfg.db_path))?;
    let http = reqwest::Client::builder()
        .user_agent("loopvault/0.1 (GIF search)")
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?;
    let public_url = cfg.public_url.clone().unwrap_or_else(|| format!("http://localhost:{}", cfg.port));
    let app = App {
        db: Arc::new(Mutex::new(db)),
        sources: Sources {
            http,
            giphy_key: cfg.giphy_key.clone(),
            klipy_key: cfg.klipy_key.clone(),
            reddit_app: cfg.reddit_app.clone(),
            reddit_token: Default::default(),
            serpapi_key: cfg.serpapi_key.clone(),
            google_cache: Default::default(),
        },
        public_url: public_url.trim_end_matches('/').to_string(),
        smtp: cfg.smtp.clone(),
        show_codes: cfg.show_codes && cfg.smtp.is_none(),
    };

    println!("Loopvault on {}", app.public_url);
    let enabled = app.sources.enabled();
    if enabled.is_empty() {
        println!("No GIF sources are on");
    } else {
        println!("Sources: {}", enabled.join(", "));
    }
    if app.smtp.is_none() {
        println!("No SMTP settings: sign-in links and codes print here instead of being emailed.");
    }

    let router = Router::new()
        .route("/", get(|| async { Html(include_str!("../static/index.html")) }))
        .route("/auth/verify", get(verify_link))
        .route("/api/auth/request", post(request_login))
        .route("/api/auth/verify", post(verify_code))
        .route("/api/auth/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/sources", get(list_sources))
        .route("/api/search", get(search))
        .route("/api/suggest", get(suggest))
        .route("/api/size", get(size))
        .route("/api/saved", get(list_saved).post(save))
        .route("/api/saved/{id}", delete(unsave))
        .route("/api/download", get(download))
        .with_state(app);

    let host = if cfg.local_only { "127.0.0.1" } else { "0.0.0.0" };
    let listener = tokio::net::TcpListener::bind(format!("{host}:{}", cfg.port))
        .await
        .map_err(|e| format!("can't use port {}: {e}", cfg.port))?;
    axum::serve(listener, router).await.map_err(|e| e.to_string())
}

// ---------- auth ----------

fn session_from(headers: &HeaderMap) -> Option<String> {
    if let Some(b) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(t) = b.strip_prefix("Bearer ") {
            return Some(t.trim().to_string());
        }
    }
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    cookies.split(';').find_map(|c| c.trim().strip_prefix(&format!("{COOKIE}=")).map(String::from))
}

fn user_of(app: &App, headers: &HeaderMap) -> Result<(i64, String), (StatusCode, Json<Value>)> {
    let token = session_from(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "sign in first"))?;
    let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
    db.query_row(
        "SELECT u.id, u.email FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token = ?1 AND s.expires_at > ?2",
        params![token, now()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(db_err)?
    .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "sign in first"))
}

fn db_err(e: rusqlite::Error) -> (StatusCode, Json<Value>) {
    eprintln!("database error: {e}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else { return false };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !email.contains(char::is_whitespace) && email.len() <= 254
}

#[derive(Deserialize)]
struct LoginRequest {
    email: String,
}

async fn request_login(State(app): State<App>, Json(body): Json<LoginRequest>) -> ApiResult {
    let email = body.email.trim().to_lowercase();
    if !valid_email(&email) {
        return Err(err(StatusCode::BAD_REQUEST, "that doesn't look like an email address"));
    }
    let token = random_token();
    let code = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
    {
        let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
        let recent: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM logins WHERE email = ?1 AND expires_at > ?2",
                params![email, now() + LOGIN_TTL - 600],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if recent >= 5 {
            return Err(err(StatusCode::TOO_MANY_REQUESTS, "too many sign-in emails, try again in a few minutes"));
        }
        db.execute(
            "INSERT INTO logins(token, code, email, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token, code, email, now() + LOGIN_TTL],
        )
        .map_err(db_err)?;
    }
    let link = format!("{}/auth/verify?token={token}", app.public_url);
    match &app.smtp {
        Some(smtp) => send_email(smtp, &email, &link, &code).await.map_err(|e| {
            eprintln!("email to {email} failed: {e}");
            err(StatusCode::BAD_GATEWAY, "couldn't send the sign-in email")
        })?,
        None => println!("Sign-in for {email}: {link}  (code {code})"),
    }
    if app.show_codes {
        return Ok(Json(json!({ "sent": false, "code": code })).into_response());
    }
    Ok(Json(json!({ "sent": true })).into_response())
}

async fn send_email(smtp: &Smtp, to: &str, link: &str, code: &str) -> Result<(), String> {
    use lettre::{message::header::ContentType, transport::smtp::authentication::Credentials, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
    let msg = Message::builder()
        .from(smtp.from.parse().map_err(|e| format!("{e}"))?)
        .to(to.parse().map_err(|e| format!("{e}"))?)
        .subject(format!("Your Loopvault sign-in code: {code}"))
        .header(ContentType::TEXT_PLAIN)
        .body(format!("Sign in to Loopvault:\n\n{link}\n\nOr enter this code: {code}\n\nThe link and code expire in 15 minutes. If you didn't ask for this, ignore this email.\n"))
        .map_err(|e| e.to_string())?;
    let mailer = AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)
        .map_err(|e| e.to_string())?
        .credentials(Credentials::new(smtp.user.clone(), smtp.pass.clone()))
        .build();
    mailer.send(msg).await.map(|_| ()).map_err(|e| e.to_string())
}

/// Marks a login used and opens a session for its email, creating the account on first sign-in.
fn start_session(db: &Connection, email: &str, client: &str) -> rusqlite::Result<String> {
    db.execute("INSERT OR IGNORE INTO users(email, created_at) VALUES (?1, ?2)", params![email, now()])?;
    let user_id: i64 = db.query_row("SELECT id FROM users WHERE email = ?1", [email], |r| r.get(0))?;
    let token = random_token();
    db.execute(
        "INSERT INTO sessions(token, user_id, client, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![token, user_id, client, now(), now() + SESSION_TTL],
    )?;
    Ok(token)
}

fn session_cookie(token: &str, max_age: i64) -> HeaderValue {
    HeaderValue::from_str(&format!("{COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}"))
        .unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[derive(Deserialize)]
struct VerifyLink {
    token: String,
}

async fn verify_link(State(app): State<App>, Query(q): Query<VerifyLink>) -> Response {
    let result = (|| {
        let db = app.db.lock().ok()?;
        let email: String = db
            .query_row(
                "UPDATE logins SET used = 1 WHERE token = ?1 AND used = 0 AND expires_at > ?2 RETURNING email",
                params![q.token, now()],
                |r| r.get(0),
            )
            .optional()
            .ok()??;
        start_session(&db, &email, "web").ok()
    })();
    match result {
        Some(session) => {
            let mut resp = Redirect::to("/").into_response();
            resp.headers_mut().insert(header::SET_COOKIE, session_cookie(&session, SESSION_TTL));
            resp
        }
        None => Redirect::to("/?login=expired").into_response(),
    }
}

#[derive(Deserialize)]
struct VerifyCode {
    email: String,
    code: String,
    /// "web" sets a cookie; anything else (e.g. "desktop") gets the token back as JSON.
    #[serde(default)]
    client: Option<String>,
}

async fn verify_code(State(app): State<App>, Json(body): Json<VerifyCode>) -> ApiResult {
    let email = body.email.trim().to_lowercase();
    let code = body.code.trim();
    let client = body.client.unwrap_or_else(|| "web".into());
    let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
    let pending: Option<(String, String, i64)> = db
        .query_row(
            "SELECT token, code, tries FROM logins WHERE email = ?1 AND used = 0 AND expires_at > ?2 ORDER BY expires_at DESC LIMIT 1",
            params![email, now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((token, expected, tries)) = pending else {
        return Err(err(StatusCode::UNAUTHORIZED, "that code has expired, ask for a new one"));
    };
    if tries >= MAX_CODE_TRIES || expected != code {
        db.execute("UPDATE logins SET tries = tries + 1 WHERE token = ?1", [&token]).map_err(db_err)?;
        return Err(err(StatusCode::UNAUTHORIZED, "wrong code"));
    }
    db.execute("UPDATE logins SET used = 1 WHERE token = ?1", [&token]).map_err(db_err)?;
    let session = start_session(&db, &email, &client).map_err(db_err)?;
    let mut resp = Json(json!({ "email": email, "token": if client == "web" { None } else { Some(&session) } })).into_response();
    if client == "web" {
        resp.headers_mut().insert(header::SET_COOKIE, session_cookie(&session, SESSION_TTL));
    }
    Ok(resp)
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let (Some(token), Ok(db)) = (session_from(&headers), app.db.lock()) {
        let _ = db.execute("DELETE FROM sessions WHERE token = ?1", [token]);
    }
    let mut resp = Json(json!({ "ok": true })).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, session_cookie("", 0));
    resp
}

async fn me(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    let (_, email) = user_of(&app, &headers)?;
    Ok(Json(json!({ "email": email })).into_response())
}

// ---------- search ----------

async fn list_sources(State(app): State<App>) -> Json<Value> {
    Json(json!({ "all": sources::ALL, "enabled": app.sources.enabled() }))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    /// Comma-separated source names; all enabled sources when absent.
    sources: Option<String>,
    /// Page of results, from 0. Scrolling down asks for the next one.
    #[serde(default)]
    page: u32,
}

fn safe_search_of(app: &App, user_id: i64) -> SafeSearch {
    app.db
        .lock()
        .ok()
        .and_then(|db| db.query_row("SELECT safe_search FROM users WHERE id = ?1", [user_id], |r| r.get::<_, String>(0)).ok())
        .and_then(|s| SafeSearch::parse(&s))
        .unwrap_or(SafeSearch::Moderate)
}

const THEMES: [&str; 3] = ["dark", "light", "oled"];
const QUALITIES: [&str; 3] = ["saver", "standard", "best"];

fn settings_json(app: &App, user_id: i64) -> Value {
    let (theme, quality) = app
        .db
        .lock()
        .ok()
        .and_then(|db| db.query_row("SELECT theme, quality FROM users WHERE id = ?1", [user_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok())
        .unwrap_or_else(|| ("dark".into(), "standard".into()));
    json!({ "safe_search": safe_search_of(app, user_id).as_str(), "theme": theme, "quality": quality })
}

async fn get_settings(State(app): State<App>, headers: HeaderMap) -> ApiResult {
    let (user_id, _) = user_of(&app, &headers)?;
    Ok(Json(settings_json(&app, user_id)).into_response())
}

/// Any of the fields; the ones left out stay as they are.
#[derive(Deserialize)]
struct SettingsBody {
    safe_search: Option<String>,
    /// Must be true to turn safe search off.
    #[serde(default)]
    confirm_adult: bool,
    theme: Option<String>,
    quality: Option<String>,
}

async fn put_settings(State(app): State<App>, headers: HeaderMap, Json(body): Json<SettingsBody>) -> ApiResult {
    let (user_id, _) = user_of(&app, &headers)?;
    let level = match &body.safe_search {
        Some(s) => Some(SafeSearch::parse(s).ok_or_else(|| err(StatusCode::BAD_REQUEST, "safe search is strict, moderate or off"))?),
        None => None,
    };
    if level == Some(SafeSearch::Off) && !body.confirm_adult {
        return Err(err(StatusCode::BAD_REQUEST, "confirm you are 18 or older to turn safe search off"));
    }
    if body.theme.as_deref().is_some_and(|t| !THEMES.contains(&t)) {
        return Err(err(StatusCode::BAD_REQUEST, "theme is dark, light or oled"));
    }
    if body.quality.as_deref().is_some_and(|q| !QUALITIES.contains(&q)) {
        return Err(err(StatusCode::BAD_REQUEST, "quality is saver, standard or best"));
    }
    {
        let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
        if let Some(level) = level {
            db.execute("UPDATE users SET safe_search = ?1 WHERE id = ?2", params![level.as_str(), user_id]).map_err(db_err)?;
        }
        if let Some(t) = &body.theme {
            db.execute("UPDATE users SET theme = ?1 WHERE id = ?2", params![t, user_id]).map_err(db_err)?;
        }
        if let Some(q) = &body.quality {
            db.execute("UPDATE users SET quality = ?1 WHERE id = ?2", params![q, user_id]).map_err(db_err)?;
        }
    }
    Ok(Json(settings_json(&app, user_id)).into_response())
}

#[derive(Deserialize)]
struct SuggestQuery {
    q: String,
}

async fn suggest(State(app): State<App>, Query(q): Query<SuggestQuery>) -> Json<Value> {
    let text = q.q.trim();
    if text.is_empty() || text.len() > 100 {
        return Json(json!({ "suggestions": [] }));
    }
    // Suggestions are a nicety: a failure just means none.
    let list = app.sources.suggest(text).await.unwrap_or_default();
    Json(json!({ "suggestions": list }))
}

#[derive(Deserialize)]
struct SizeQuery {
    url: String,
}

/// The real width and height of the full-size GIF, read from the first bytes of the file.
async fn probe_size(address: &str) -> Option<(u32, u32)> {
    let resp = fetch_public(url::Url::parse(address).ok()?, true).await.ok()?;
    let mut resp = resp;
    let mut head = Vec::new();
    while head.len() < 32 {
        match resp.chunk().await {
            Ok(Some(c)) => head.extend_from_slice(&c),
            _ => break,
        }
    }
    sources::image_size(&head)
}

async fn size(Query(q): Query<SizeQuery>) -> ApiResult {
    let (w, h) = probe_size(&q.url).await.ok_or_else(|| err(StatusCode::BAD_GATEWAY, "couldn't read the GIF's size"))?;
    Ok(Json(json!({ "width": w, "height": h })).into_response())
}

async fn search(State(app): State<App>, headers: HeaderMap, Query(q): Query<SearchQuery>) -> ApiResult {
    let query = q.q.trim();
    if query.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "type something to search for"));
    }
    // Signed in: the account's setting. Signed out: never off.
    let safe = match user_of(&app, &headers) {
        Ok((user_id, _)) => safe_search_of(&app, user_id),
        Err(_) => SafeSearch::Moderate,
    };
    let enabled = app.sources.enabled();
    let picked: Vec<&str> = match &q.sources {
        Some(list) => enabled.iter().copied().filter(|s| list.split(',').any(|x| x.trim() == *s)).collect(),
        None => enabled,
    };
    let results = futures::future::join_all(picked.iter().map(|s| app.sources.search(s, query, safe, q.page.min(50)))).await;

    let mut lists: Vec<Vec<Gif>> = Vec::new();
    let mut errors = serde_json::Map::new();
    for (name, result) in picked.iter().zip(results) {
        match result {
            Ok(list) => lists.push(list),
            Err(e) => {
                errors.insert(name.to_string(), json!(e));
            }
        }
    }
    // Interleave so every source shows up near the top.
    let mut gifs = Vec::new();
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..longest {
        for list in &lists {
            if let Some(g) = list.get(i) {
                gifs.push(g.clone());
            }
        }
    }
    Ok(Json(json!({ "results": gifs, "errors": errors, "safe_search": safe.as_str() })).into_response())
}

// ---------- saved GIFs (also the sync API for the desktop app) ----------

#[derive(Deserialize)]
struct SavedQuery {
    /// Unix seconds. With it, returns every change after that time, deletions included.
    since: Option<i64>,
}

async fn list_saved(State(app): State<App>, headers: HeaderMap, Query(q): Query<SavedQuery>) -> ApiResult {
    let (user_id, _) = user_of(&app, &headers)?;
    let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
    let server_time = now();
    let (sql, since) = match q.since {
        Some(s) => ("SELECT id, source, source_id, title, url, preview, width, height, created_at, updated_at, deleted FROM saved WHERE user_id = ?1 AND updated_at > ?2 ORDER BY updated_at", s),
        None => ("SELECT id, source, source_id, title, url, preview, width, height, created_at, updated_at, deleted FROM saved WHERE user_id = ?1 AND deleted = 0 AND ?2 = ?2 ORDER BY created_at DESC", 0),
    };
    let mut stmt = db.prepare(sql).map_err(db_err)?;
    let rows = stmt
        .query_map(params![user_id, since], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "source": r.get::<_, String>(1)?, "source_id": r.get::<_, String>(2)?,
                "title": r.get::<_, String>(3)?, "url": r.get::<_, String>(4)?, "preview": r.get::<_, String>(5)?,
                "width": r.get::<_, i64>(6)?, "height": r.get::<_, i64>(7)?, "created_at": r.get::<_, i64>(8)?,
                "updated_at": r.get::<_, i64>(9)?, "deleted": r.get::<_, i64>(10)? != 0,
            }))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    Ok(Json(json!({ "saved": rows, "server_time": server_time })).into_response())
}

#[derive(Deserialize)]
struct SaveBody {
    source: String,
    id: String,
    #[serde(default)]
    title: String,
    url: String,
    preview: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

async fn save(State(app): State<App>, headers: HeaderMap, Json(g): Json<SaveBody>) -> ApiResult {
    let (user_id, _) = user_of(&app, &headers)?;
    let https = |u: &str| u.len() <= 2048 && url::Url::parse(u).is_ok_and(|u| u.scheme() == "https");
    if !https(&g.url) || !g.preview.as_deref().is_none_or(https) || g.source.len() > 20 || g.id.len() > 200 {
        return Err(err(StatusCode::BAD_REQUEST, "that GIF address can't be saved"));
    }
    // Keep the full-size GIF's real dimensions with the save.
    let (mut width, mut height) = (g.width.unwrap_or(0), g.height.unwrap_or(0));
    if let Some((w, h)) = probe_size(&g.url).await {
        (width, height) = (w, h);
    }
    let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
    let t = now();
    let id: i64 = db
        .query_row(
            "INSERT INTO saved(user_id, source, source_id, title, url, preview, width, height, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(user_id, source, source_id) DO UPDATE SET deleted = 0, updated_at = ?9, title = ?4, url = ?5, preview = ?6, width = ?7, height = ?8
             RETURNING id",
            params![user_id, g.source, g.id, g.title, g.url, g.preview.as_deref().unwrap_or(&g.url), width, height, t],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    Ok(Json(json!({ "id": id })).into_response())
}

async fn unsave(State(app): State<App>, headers: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    let (user_id, _) = user_of(&app, &headers)?;
    let db = app.db.lock().map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "database busy"))?;
    // Kept as a deletion marker so synced devices learn about it.
    let n = db
        .execute("UPDATE saved SET deleted = 1, updated_at = ?1 WHERE id = ?2 AND user_id = ?3", params![now(), id, user_id])
        .map_err(db_err)?;
    if n == 0 {
        return Err(err(StatusCode::NOT_FOUND, "not in your saved GIFs"));
    }
    Ok(Json(json!({ "ok": true })).into_response())
}

// ---------- download proxy ----------

#[derive(Deserialize)]
struct DownloadQuery {
    url: String,
    name: Option<String>,
}

/// Fetches a GIF from any public https address. Every hop, redirects included, must resolve to a
/// public internet address, and the connection goes to the address that was checked.
async fn fetch_public(mut target: url::Url, head_only: bool) -> Result<reqwest::Response, (StatusCode, Json<Value>)> {
    for _ in 0..5 {
        if target.scheme() != "https" {
            return Err(err(StatusCode::BAD_REQUEST, "only https addresses can be downloaded"));
        }
        let host = target.host_str().ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad address"))?.to_string();
        let port = target.port_or_known_default().unwrap_or(443);
        let addr = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| err(StatusCode::BAD_GATEWAY, "couldn't find that site"))?
            .find(|a| sources::is_public_ip(a.ip()))
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "that address isn't on the public internet"))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&host, addr)
            .timeout(std::time::Duration::from_secs(30))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) loopvault/0.2")
            .build()
            .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "download failed"))?;
        let mut req = client.get(target.clone());
        if head_only {
            req = req.header(header::RANGE, "bytes=0-63");
        }
        let resp = req.send().await.map_err(|_| err(StatusCode::BAD_GATEWAY, "couldn't fetch the GIF"))?;
        if resp.status().is_redirection() {
            let next = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).and_then(|l| target.join(l).ok());
            target = next.ok_or_else(|| err(StatusCode::BAD_GATEWAY, "bad redirect"))?;
            continue;
        }
        return Ok(resp);
    }
    Err(err(StatusCode::BAD_GATEWAY, "too many redirects"))
}

async fn download(Query(q): Query<DownloadQuery>) -> ApiResult {
    let parsed = url::Url::parse(&q.url).map_err(|_| err(StatusCode::BAD_REQUEST, "bad address"))?;
    let resp = fetch_public(parsed, false).await?;
    if !resp.status().is_success() {
        return Err(err(StatusCode::BAD_GATEWAY, "the source refused the download"));
    }
    if resp.content_length().unwrap_or(0) > 40 * 1024 * 1024 {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "GIF is too large"));
    }
    let bytes = resp.bytes().await.map_err(|_| err(StatusCode::BAD_GATEWAY, "download interrupted"))?;
    if bytes.len() > 40 * 1024 * 1024 {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "GIF is too large"));
    }
    let stem: String = q
        .name
        .unwrap_or_else(|| "gif".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' })
        .take(60)
        .collect();
    let stem = if stem.trim().is_empty() { "gif".to_string() } else { stem.trim().to_string() };
    let disposition = format!("attachment; filename=\"{stem}.gif\"");
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/gif")),
            (header::CONTENT_DISPOSITION, HeaderValue::from_str(&disposition).unwrap_or(HeaderValue::from_static("attachment"))),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails() {
        assert!(valid_email("a@b.co"));
        assert!(!valid_email("nope"));
        assert!(!valid_email("a@b"));
        assert!(!valid_email("a b@c.com"));
    }

    #[test]
    fn session_round_trip() {
        let db = open_db(":memory:").unwrap();
        let t1 = start_session(&db, "x@y.com", "web").unwrap();
        let t2 = start_session(&db, "x@y.com", "desktop").unwrap();
        assert_ne!(t1, t2);
        let users: i64 = db.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0)).unwrap();
        assert_eq!(users, 1, "same email on two devices is one account");
    }
}
