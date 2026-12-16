//! Loopvault for Windows: the Loopvault screens in a native window, signed in to the
//! same account as the website, with every saved GIF kept in Pictures\Loopvault.
//!
//! - Lives in the tray; a global hotkey (Ctrl+Alt+G, or the first free fallback) opens it. Closing the window hides it.
//! - Runs its own Loopvault server on 127.0.0.1 unless Settings points it at a hosted one.
//! - The page loads from a built-in `loopvault://` address. Its `/api` calls come here
//!   first, and this app forwards them to the server with the account's sign-in token.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tao::{
    dpi::LogicalSize,
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Icon as WindowIcon, Window, WindowBuilder},
};
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};
use wry::http::{header, Method, Request, Response, StatusCode};
use wry::{WebContext, WebViewBuilder};

const PAGE: &str = include_str!("../../static/index.html");
const TRAY_RGBA: &[u8] = include_bytes!("../assets/tray32.rgba");
const SYNC_EVERY: Duration = Duration::from_secs(60);
/// Held by the running copy; a second launch tells it to show itself and exits.
const INSTANCE_PORT: u16 = 47381;
/// Tried in order; the first one no other program holds becomes Loopvault's hotkey.
const HOTKEYS: [(Modifiers, Code, &str); 4] = [
    (Modifiers::CONTROL.union(Modifiers::ALT), Code::KeyG, "Ctrl+Alt+G"),
    (Modifiers::CONTROL.union(Modifiers::SHIFT), Code::KeyG, "Ctrl+Shift+G"),
    (Modifiers::CONTROL.union(Modifiers::ALT), Code::KeyL, "Ctrl+Alt+L"),
    (Modifiers::CONTROL.union(Modifiers::SHIFT).union(Modifiers::ALT), Code::KeyG, "Ctrl+Shift+Alt+G"),
];
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const NO_WINDOW: u32 = 0x0800_0000;

enum UserEvent {
    Tray(TrayIconEvent),
    Menu(MenuEvent),
    HotKey(GlobalHotKeyEvent),
    Show,
    Restart,
}

fn default_true() -> bool {
    true
}
fn default_port() -> u16 {
    47380
}

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    /// Run the server inside this program. Off means use `server` instead.
    #[serde(default = "default_true")]
    run_server: bool,
    #[serde(default = "default_port")]
    port: u16,
    /// A hosted Loopvault server, used when `run_server` is off.
    #[serde(default)]
    server: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    email: Option<String>,
    /// Server time of the last finished sync; the next one asks only for later changes.
    #[serde(default)]
    synced_until: i64,
    // GIF source keys for the built-in server.
    #[serde(default)]
    giphy_key: String,
    #[serde(default)]
    klipy_key: String,
    #[serde(default)]
    reddit_id: String,
    #[serde(default)]
    reddit_secret: String,
    #[serde(default)]
    serpapi_key: String,
}

impl Default for Config {
    fn default() -> Self {
        serde_json::from_str("{}").expect("defaults")
    }
}

impl Config {
    fn server_url(&self) -> String {
        if self.run_server {
            format!("http://127.0.0.1:{}", self.port)
        } else {
            self.server.trim_end_matches('/').to_string()
        }
    }

    fn sign_out(&mut self) {
        self.token = None;
        self.email = None;
        self.synced_until = 0;
    }
}

#[derive(Clone)]
struct Desktop {
    cfg: Arc<Mutex<Config>>,
    http: reqwest::blocking::Client,
    folder: PathBuf,
    data_dir: PathBuf,
    sync_now: Sender<()>,
    proxy: Arc<Mutex<EventLoopProxy<UserEvent>>>,
    problems: Arc<Mutex<Vec<String>>>,
    hotkey_label: Arc<Mutex<String>>,
}

impl Desktop {
    fn config(&self) -> Config {
        self.cfg.lock().map(|c| c.clone()).unwrap_or_default()
    }

    fn update(&self, f: impl FnOnce(&mut Config)) {
        if let Ok(mut c) = self.cfg.lock() {
            f(&mut c);
            if let Ok(text) = serde_json::to_string_pretty(&*c) {
                let _ = std::fs::write(self.data_dir.join("config.json"), text);
            }
        }
    }

    fn send(&self, e: UserEvent) {
        if let Ok(p) = self.proxy.lock() {
            let _ = p.send_event(e);
        }
    }

    fn problem(&self, msg: String) {
        eprintln!("{msg}");
        if let Ok(mut p) = self.problems.lock() {
            p.push(msg);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let start_hidden = args.iter().any(|a| a == "--hidden");
    let restarted = args.iter().any(|a| a == "--restarted");
    let Some(instance_lock) = claim_instance(restarted) else { return };

    let data_dir = dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("Loopvault");
    let folder = dirs::picture_dir().unwrap_or_else(|| data_dir.clone()).join("Loopvault");
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = std::fs::create_dir_all(&folder);

    let mut cfg: Config = std::fs::read_to_string(data_dir.join("config.json"))
        .ok()
        // Windows PowerShell writes a byte-order mark that JSON readers reject.
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    if let Ok(server) = std::env::var("LOOPVAULT_SERVER") {
        cfg.run_server = false;
        cfg.server = server;
    }
    if cfg.server.is_empty() {
        cfg.server = "https://".into();
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let (tx, rx) = channel::<()>();
    let app = Desktop {
        cfg: Arc::new(Mutex::new(cfg.clone())),
        http: reqwest::blocking::Client::builder()
            .user_agent("loopvault-desktop/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .expect("http client"),
        folder,
        data_dir: data_dir.clone(),
        sync_now: tx,
        proxy: Arc::new(Mutex::new(proxy)),
        problems: Default::default(),
        hotkey_label: Default::default(),
    };

    // Events from the tray, its menu and the hotkey wake the window's event loop.
    let p = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |e| {
        let _ = p.send_event(UserEvent::Tray(e));
    }));
    let p = Mutex::new(event_loop.create_proxy());
    MenuEvent::set_event_handler(Some(Arc::new(move |e| {
        if let Ok(p) = p.lock() {
            let _ = p.send_event(UserEvent::Menu(e));
        }
    })));
    let p = event_loop.create_proxy();
    GlobalHotKeyEvent::set_event_handler(Some(move |e| {
        let _ = p.send_event(UserEvent::HotKey(e));
    }));
    let shower = app.clone();
    std::thread::spawn(move || {
        for _ in instance_lock.incoming().flatten() {
            shower.send(UserEvent::Show);
        }
    });

    if cfg.run_server {
        start_builtin_server(&app, &cfg);
    }

    let syncer = app.clone();
    std::thread::spawn(move || loop {
        if let Err(e) = sync(&syncer) {
            eprintln!("sync: {e}");
        }
        let _ = rx.recv_timeout(SYNC_EVERY);
    });

    let hotkeys = GlobalHotKeyManager::new().ok();
    let mut hotkey = None;
    for (mods, code, label) in HOTKEYS {
        let hk = HotKey::new(Some(mods), code);
        if hotkeys.as_ref().is_some_and(|m| m.register(hk).is_ok()) {
            hotkey = Some(hk);
            println!("Hotkey: {label}");
            if let Ok(mut l) = app.hotkey_label.lock() {
                *l = label.to_string();
            }
            break;
        }
    }
    let hotkey_label = app.hotkey_label.lock().map(|l| l.clone()).unwrap_or_default();
    if hotkey.is_none() {
        app.problem("Every Loopvault hotkey is taken by other programs, so the hotkey is off. Use the tray icon.".into());
    }

    let window = WindowBuilder::new()
        .with_title("Loopvault")
        .with_window_icon(window_icon())
        .with_inner_size(LogicalSize::new(1200.0, 820.0))
        .with_min_inner_size(LogicalSize::new(520.0, 480.0))
        .with_visible(!start_hidden)
        .build(&event_loop)
        .expect("window");

    let mut context = WebContext::new(Some(data_dir.join("webview")));
    let handler_app = app.clone();
    let _webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_asynchronous_custom_protocol("loopvault".into(), move |_id, request, responder| {
            let app = handler_app.clone();
            std::thread::spawn(move || responder.respond(handle(&app, request)));
        })
        .with_url("loopvault://app/")
        .build(&window)
        .expect("webview (needs Microsoft Edge WebView2, built into Windows 11)");

    let menu = Menu::new();
    let open_item = MenuItem::new(
        if hotkey_label.is_empty() { "Open Loopvault".to_string() } else { format!("Open Loopvault\t{hotkey_label}") },
        true,
        None,
    );
    let folder_item = MenuItem::new("Open GIF folder", true, None);
    let startup_item = CheckMenuItem::new("Start with Windows", true, starts_with_windows(), None);
    let quit_item = MenuItem::new("Quit", true, None);
    let _ = menu.append_items(&[
        &open_item,
        &folder_item,
        &PredefinedMenuItem::separator(),
        &startup_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ]);
    let mut tray = None;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                // Created once the loop runs, as tray-icon asks.
                tray = TrayIconBuilder::new()
                    .with_menu(Box::new(menu.clone()))
                    .with_menu_on_left_click(false)
                    .with_tooltip(if hotkey_label.is_empty() { "Loopvault".to_string() } else { format!("Loopvault ({hotkey_label})") })
                    .with_icon(tray_image())
                    .build()
                    .ok();
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => window.set_visible(false),
            Event::UserEvent(UserEvent::Show) => show(&window),
            Event::UserEvent(UserEvent::HotKey(e)) => {
                if hotkey.is_some_and(|h| h.id() == e.id) && e.state == HotKeyState::Pressed {
                    toggle(&window);
                }
            }
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) => toggle(&window),
            Event::UserEvent(UserEvent::Menu(e)) => {
                if e.id == open_item.id() {
                    show(&window);
                } else if e.id == folder_item.id() {
                    open_in_explorer(&app.folder);
                } else if e.id == startup_item.id() {
                    let on = !starts_with_windows();
                    set_start_with_windows(on);
                    startup_item.set_checked(starts_with_windows());
                } else if e.id == quit_item.id() {
                    tray.take();
                    *flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Restart) => {
                if let Ok(exe) = std::env::current_exe() {
                    let mut cmd = std::process::Command::new(exe);
                    cmd.arg("--restarted");
                    if !window.is_visible() {
                        cmd.arg("--hidden");
                    }
                    let _ = cmd.spawn();
                }
                tray.take();
                *flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

fn show(window: &Window) {
    window.set_visible(true);
    window.set_minimized(false);
    window.set_focus();
}

fn toggle(window: &Window) {
    if window.is_visible() && window.is_focused() && !window.is_minimized() {
        window.set_visible(false);
    } else {
        show(window);
    }
}

fn tray_image() -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(TRAY_RGBA.to_vec(), 32, 32).expect("tray icon is 32x32 RGBA")
}

fn window_icon() -> Option<WindowIcon> {
    WindowIcon::from_rgba(TRAY_RGBA.to_vec(), 32, 32).ok()
}

/// Returns the lock that marks this as the running copy, or `None` after asking that copy to show itself.
fn claim_instance(restarted: bool) -> Option<TcpListener> {
    // A restart waits for the old copy to finish closing.
    let tries = if restarted { 50 } else { 1 };
    for _ in 0..tries {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", INSTANCE_PORT)) {
            return Some(l);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Ok(mut s) = TcpStream::connect(("127.0.0.1", INSTANCE_PORT)) {
        let _ = s.write_all(b"show");
    }
    None
}

fn start_builtin_server(app: &Desktop, cfg: &Config) {
    let some = |s: &String| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let server_cfg = loopvault::ServerConfig {
        port: cfg.port,
        local_only: true,
        public_url: Some(cfg.server_url()),
        db_path: app.data_dir.join("loopvault.db").display().to_string(),
        giphy_key: some(&cfg.giphy_key),
        klipy_key: some(&cfg.klipy_key),
        reddit_app: some(&cfg.reddit_id).zip(some(&cfg.reddit_secret)),
        serpapi_key: some(&cfg.serpapi_key),
        smtp: None,
        show_codes: true,
    };
    let app = app.clone();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(loopvault::serve(server_cfg)));
        if let Err(e) = result {
            app.problem(format!("The built-in server couldn't start: {e}"));
        }
    });
}

fn hidden_command(program: &str) -> std::process::Command {
    let mut c = std::process::Command::new(program);
    c.creation_flags(NO_WINDOW);
    c
}

fn open_in_explorer(path: &std::path::Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

fn starts_with_windows() -> bool {
    hidden_command("reg")
        .args(["query", RUN_KEY, "/v", "Loopvault"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn set_start_with_windows(on: bool) {
    let mut cmd = hidden_command("reg");
    if on {
        let Ok(exe) = std::env::current_exe() else { return };
        cmd.args(["add", RUN_KEY, "/v", "Loopvault", "/t", "REG_SZ", "/f", "/d"])
            .arg(format!("\"{}\" --hidden", exe.display()));
    } else {
        cmd.args(["delete", RUN_KEY, "/v", "Loopvault", "/f"]);
    }
    let _ = cmd.output();
}

// ---------- requests from the page ----------

type Reply = Response<Cow<'static, [u8]>>;

fn reply(status: StatusCode, content_type: &str, body: Vec<u8>) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Cow::<'static, [u8]>::Owned(body))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
}

fn json_reply(status: StatusCode, v: Value) -> Reply {
    reply(status, "application/json", v.to_string().into_bytes())
}

fn fail(status: StatusCode, msg: &str) -> Reply {
    json_reply(status, json!({ "error": msg }))
}

fn handle(app: &Desktop, req: Request<Vec<u8>>) -> Reply {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(String::from);
    match (req.method(), path.as_str()) {
        (&Method::GET, "/") => {
            let page = PAGE.replacen("<script>", "<script>window.LOOPVAULT_DESKTOP = true;</script>\n<script>", 1);
            reply(StatusCode::OK, "text/html; charset=utf-8", page.into_bytes())
        }
        (&Method::GET, "/desktop/info") => info(app),
        (&Method::POST, "/desktop/settings") => settings(app, req.body()),
        (&Method::POST, "/desktop/open-url") => {
            // An https page (a Google search, Google Lens, a GIF's original), opened in the default browser.
            let v: Value = serde_json::from_slice(req.body()).unwrap_or_default();
            let url = v["url"].as_str().unwrap_or("");
            if !url.starts_with("https://") || url.len() > 2000 || url.contains(['"', '\n', '\r', ' ']) {
                return fail(StatusCode::BAD_REQUEST, "can't open that address");
            }
            let _ = hidden_command("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
            json_reply(StatusCode::OK, json!({ "ok": true }))
        }
        (&Method::POST, "/desktop/copy-gif") => copy_gif(app, req.body()),
        (&Method::POST, "/desktop/open-folder") => {
            open_in_explorer(&app.folder);
            json_reply(StatusCode::OK, json!({ "ok": true }))
        }
        (&Method::POST, "/api/auth/verify") => verify(app, req.body()),
        (&Method::POST, "/api/auth/logout") => {
            let _ = forward(app, Method::POST, "/api/auth/logout", None, Vec::new());
            app.update(Config::sign_out);
            json_reply(StatusCode::OK, json!({ "ok": true }))
        }
        (&Method::GET, "/api/download") => download(app, query.as_deref()),
        (m, p) if p.starts_with("/api/") => {
            let changes_saved = p.starts_with("/api/saved") && *m != Method::GET;
            let (m, p) = (m.clone(), p.to_string());
            let out = forward(app, m, &p, query.as_deref(), req.into_body());
            if changes_saved && out.status().is_success() {
                let _ = app.sync_now.send(());
            }
            out
        }
        _ => fail(StatusCode::NOT_FOUND, "not found"),
    }
}

fn info(app: &Desktop) -> Reply {
    let c = app.config();
    let problems = app.problems.lock().map(|p| p.clone()).unwrap_or_default();
    json_reply(
        StatusCode::OK,
        json!({
            "run_server": c.run_server, "server": c.server, "folder": app.folder.display().to_string(),
            "hotkey": app.hotkey_label.lock().map(|l| l.clone()).unwrap_or_default(), "problems": problems,
            "giphy_key": c.giphy_key, "klipy_key": c.klipy_key, "reddit_id": c.reddit_id, "reddit_secret": c.reddit_secret, "serpapi_key": c.serpapi_key,
        }),
    )
}

/// Saves Settings and restarts the app so the server picks them up.
fn settings(app: &Desktop, body: &[u8]) -> Reply {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_string();
    let run_server = v["run_server"].as_bool().unwrap_or(true);
    let server = text("server").trim_end_matches('/').to_string();
    if !run_server && !(server.starts_with("http://") || server.starts_with("https://")) || !run_server && server.len() < 10 {
        return fail(StatusCode::BAD_REQUEST, "Enter the server address, starting with https://");
    }
    app.update(|c| {
        if c.run_server != run_server || (!run_server && c.server != server) {
            c.sign_out();
        }
        c.run_server = run_server;
        if !server.is_empty() {
            c.server = server;
        }
        c.giphy_key = text("giphy_key");
        c.klipy_key = text("klipy_key");
        c.reddit_id = text("reddit_id");
        c.reddit_secret = text("reddit_secret");
        c.serpapi_key = text("serpapi_key");
    });
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        app.send(UserEvent::Restart);
    });
    json_reply(StatusCode::OK, json!({ "restarting": true }))
}

fn forward(app: &Desktop, method: Method, path: &str, query: Option<&str>, body: Vec<u8>) -> Reply {
    let c = app.config();
    let server = c.server_url();
    let mut url = format!("{server}{path}");
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    let method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    // The built-in server may still be starting: give it a few seconds.
    let attempts = if c.run_server { 25 } else { 1 };
    for attempt in 1..=attempts {
        let mut rb = app.http.request(method.clone(), &url).header("Content-Type", "application/json").body(body.clone());
        if let Some(t) = &c.token {
            rb = rb.bearer_auth(t);
        }
        match rb.send() {
            Ok(resp) => {
                let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/json")
                    .to_string();
                return reply(status, &ct, resp.bytes().map(|b| b.to_vec()).unwrap_or_default());
            }
            Err(e) if e.is_connect() && attempt < attempts => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break,
        }
    }
    let msg = if c.run_server {
        "The built-in server isn't running. Check Settings.".to_string()
    } else {
        format!("Can't reach the Loopvault server at {server}")
    };
    fail(StatusCode::BAD_GATEWAY, &msg)
}

/// Signs in as a desktop client, so the server returns a token instead of setting a cookie.
fn verify(app: &Desktop, body: &[u8]) -> Reply {
    let mut v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    v["client"] = json!("desktop");
    let out = forward(app, Method::POST, "/api/auth/verify", None, v.to_string().into_bytes());
    if !out.status().is_success() {
        return out;
    }
    let r: Value = serde_json::from_slice(out.body()).unwrap_or_default();
    let (Some(token), Some(email)) = (r["token"].as_str(), r["email"].as_str()) else {
        return fail(StatusCode::BAD_GATEWAY, "the server didn't return a sign-in token");
    };
    app.update(|c| {
        c.token = Some(token.to_string());
        c.email = Some(email.to_string());
        c.synced_until = 0;
    });
    let _ = app.sync_now.send(());
    // The token stays in this app; the page only needs the email.
    json_reply(StatusCode::OK, json!({ "email": email }))
}

/// Saves a GIF straight into the Loopvault folder instead of a browser download.
fn download(app: &Desktop, query: Option<&str>) -> Reply {
    let out = forward(app, Method::GET, "/api/download", query, Vec::new());
    if !out.status().is_success() {
        return out;
    }
    let name = query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("name=")))
        .map(percent_decode)
        .unwrap_or_else(|| "gif".into());
    let path = unique_path(&app.folder, &safe_name(&name));
    match std::fs::write(&path, out.body()) {
        Ok(()) => json_reply(StatusCode::OK, json!({ "saved_to": path.display().to_string() })),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, &format!("couldn't write the file: {e}")),
    }
}

// ---------- copying a GIF to the clipboard ----------

/// Width and height from a GIF's header.
fn gif_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 10 || !(b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) {
        return None;
    }
    Some((u16::from_le_bytes([b[6], b[7]]) as u32, u16::from_le_bytes([b[8], b[9]]) as u32))
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The Windows "HTML Format" clipboard text: a header of byte offsets, then the fragment.
fn cf_html(fragment: &str) -> String {
    let pre = "<html><body><!--StartFragment-->";
    let post = "<!--EndFragment--></body></html>";
    let header_len = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
    let start_frag = header_len + pre.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + post.len();
    format!("Version:0.9\r\nStartHTML:{header_len:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n{pre}{fragment}{post}")
}

const COPY_SCRIPT: &str = r#"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$d = New-Object System.Windows.Forms.DataObject
$files = New-Object System.Collections.Specialized.StringCollection
[void]$files.Add($env:LV_GIF)
$d.SetFileDropList($files)
$d.SetData([System.Windows.Forms.DataFormats]::Html, [IO.File]::ReadAllText($env:LV_HTML, [Text.Encoding]::UTF8))
$d.SetData('GIF', (New-Object IO.MemoryStream (,[IO.File]::ReadAllBytes($env:LV_GIF))))
$d.SetText($env:LV_URL)
$img = [System.Drawing.Image]::FromFile($env:LV_GIF)
$d.SetImage($img)
[System.Windows.Forms.Clipboard]::SetDataObject($d, $true, 5, 100)
$img.Dispose()
"#;

/// Downloads the full-size GIF and puts it on the clipboard: as the file (apps such as Discord, Slack
/// and Explorer paste the animated GIF), as HTML with the GIF's real width and height (browsers, mail),
/// as raw GIF data, as a still image at full size, and as the link.
fn copy_gif(app: &Desktop, body: &[u8]) -> Reply {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let url = v["url"].as_str().unwrap_or("");
    if !url.starts_with("https://") || url.len() > 2048 {
        return fail(StatusCode::BAD_REQUEST, "can't copy that GIF");
    }
    let title = v["title"].as_str().unwrap_or("gif");
    let out = forward(app, Method::GET, "/api/download", Some(&format!("url={}", percent_encode(url))), Vec::new());
    if !out.status().is_success() {
        return out;
    }
    let bytes = out.body();
    let Some((w, h)) = gif_size(bytes) else {
        return fail(StatusCode::BAD_GATEWAY, "that file isn't a GIF");
    };
    let dir = std::env::temp_dir().join("Loopvault").join("Copied");
    let _ = std::fs::create_dir_all(&dir);
    // Copies from earlier days aren't on the clipboard any more.
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a > Duration::from_secs(86_400))) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let gif = unique_path(&dir, &safe_name(title));
    let html = dir.join("clipboard.html");
    let fragment = format!("<img src=\"{}\" width=\"{w}\" height=\"{h}\" alt=\"{}\">", html_escape(url), html_escape(title));
    if std::fs::write(&gif, bytes).and_then(|_| std::fs::write(&html, cf_html(&fragment))).is_err() {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "couldn't write the GIF");
    }
    let done = hidden_command("powershell")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-Command", COPY_SCRIPT])
        .env("LV_GIF", &gif)
        .env("LV_HTML", &html)
        .env("LV_URL", url)
        .output();
    match done {
        Ok(o) if o.status.success() => json_reply(StatusCode::OK, json!({ "width": w, "height": h })),
        _ => fail(StatusCode::INTERNAL_SERVER_ERROR, "couldn't put the GIF on the clipboard"),
    }
}

// ---------- keeping Pictures\Loopvault\Saved in step with the account ----------

fn sync(app: &Desktop) -> Result<(), String> {
    let c = app.config();
    let Some(token) = c.token.clone() else { return Ok(()) };
    let url = format!("{}/api/saved?since={}", c.server_url(), c.synced_until);
    let resp = app.http.get(url).bearer_auth(token).send().map_err(|e| e.to_string())?;
    if resp.status().as_u16() == 401 {
        app.update(Config::sign_out);
        return Err("signed out by the server".into());
    }
    let v: Value = resp.json().map_err(|e| e.to_string())?;
    let synced_dir = app.folder.join("Saved");
    std::fs::create_dir_all(&synced_dir).map_err(|e| e.to_string())?;
    for g in v["saved"].as_array().into_iter().flatten() {
        let file = synced_dir.join(synced_file_name(g));
        if g["deleted"].as_bool() == Some(true) {
            let _ = std::fs::remove_file(&file);
            continue;
        }
        if file.exists() {
            continue;
        }
        let Some(src) = g["url"].as_str() else { continue };
        match app.http.get(src).send().and_then(|r| r.error_for_status()).and_then(|r| r.bytes()) {
            Ok(bytes) => {
                let _ = std::fs::write(&file, &bytes);
            }
            Err(e) => eprintln!("sync: couldn't fetch {src}: {e}"),
        }
    }
    if let Some(t) = v["server_time"].as_i64() {
        // Re-read from a second earlier next time, so a change in the same second isn't missed.
        app.update(|c| c.synced_until = t - 1);
    }
    Ok(())
}

/// One stable file per saved GIF: readable title, plus source and id so it never collides.
fn synced_file_name(g: &Value) -> String {
    let title: String = safe_name(g["title"].as_str().unwrap_or("")).chars().take(50).collect();
    let id = safe_name(&format!(
        "{}-{}",
        g["source"].as_str().unwrap_or("gif"),
        g["source_id"].as_str().unwrap_or("0")
    ));
    if title == "gif" {
        format!("{id}.gif")
    } else {
        format!("{} [{id}].gif", title.trim())
    }
}

fn safe_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim().trim_matches('_').trim().to_string();
    if cleaned.is_empty() {
        "gif".into()
    } else {
        cleaned
    }
}

fn unique_path(dir: &std::path::Path, stem: &str) -> PathBuf {
    let stem: String = stem.chars().take(60).collect();
    let mut path = dir.join(format!("{stem}.gif"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).gif"));
        n += 1;
    }
    path
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 3 <= bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(percent_decode("happy%20dance+now"), "happy dance now");
        assert_eq!(percent_decode(&percent_encode("https://a.b/c d?e=f&g")), "https://a.b/c d?e=f&g");
        assert_eq!(gif_size(b"GIF89a\xe0\x01\x0e\x01"), Some((480, 270)));
        let h = cf_html("<img>");
        let start: usize = h[h.find("StartFragment:").unwrap() + 14..][..10].parse().unwrap();
        assert_eq!(&h[start..start + 5], "<img>");
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(safe_name("a/b:c"), "a_b_c");
        assert_eq!(safe_name("..."), "gif");
        let g = json!({ "title": "Mind blown!", "source": "giphy", "source_id": "abc" });
        assert_eq!(synced_file_name(&g), "Mind blown [giphy-abc].gif");
        let g = json!({ "title": "", "source": "reddit", "source_id": "x1" });
        assert_eq!(synced_file_name(&g), "reddit-x1.gif");
    }

    #[test]
    fn config_with_bom() {
        let text = "\u{feff}{\"serpapi_key\":\"k\"}";
        let c: Config = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(c.serpapi_key, "k");
    }

    #[test]
    fn config_defaults() {
        let c = Config::default();
        assert!(c.run_server, "the built-in server is on by default");
        assert_eq!(c.server_url(), "http://127.0.0.1:47380");
    }
}
