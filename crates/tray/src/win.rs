//! The Windows tray app: event loop, tray icon + menu, settings window
//! (WebView2) and the glue to `Mounted`.

use crate::app::{self, Envelope, Reply, Request, State};
use crate::icon::{cloud_rgba, Badge};
use crate::sys;
use anyhow::{Context, Result};
use cloudmount_core::config::{config_dir, ProviderConfig};
use cloudmount_core::Config;
use cloudmount_winmount::{free_drive_letters, winfsp_status, Mounted};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Icon as WindowIcon, Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{
    Icon as TrayIco, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};
use wry::{WebContext, WebView, WebViewBuilder};

const SETTINGS_HTML: &str = include_str!("../ui/settings.html");
const WINFSP_URL: &str = "https://winfsp.dev/rel/";

enum UserEvent {
    Menu(MenuEvent),
    Tray(TrayIconEvent),
    /// Raw JSON from the settings page.
    Ipc(String),
    /// Result of a background job, to send to the page.
    Reply(u64, std::result::Result<serde_json::Value, String>),
    /// Something changed (e.g. Google sign-in finished): refresh page + tray.
    StateChanged,
}

/// Field order matters: the web view must be dropped before its window.
struct Settings {
    webview: WebView,
    window: Window,
}

struct TrayMenu {
    menu: Menu,
    status: MenuItem,
    open: MenuItem,
    toggle: MenuItem,
    refresh: MenuItem,
    settings: MenuItem,
    autostart: CheckMenuItem,
    log: MenuItem,
    quit: MenuItem,
}

impl TrayMenu {
    fn new(autostart: bool) -> Result<Self> {
        let m = TrayMenu {
            menu: Menu::new(),
            status: MenuItem::with_id("status", "CloudMount", false, None),
            open: MenuItem::with_id("open", "Open drive", false, None),
            toggle: MenuItem::with_id("toggle", "Mount drive", true, None),
            refresh: MenuItem::with_id("refresh", "Refresh folders", false, None),
            settings: MenuItem::with_id("settings", "Settings…", true, None),
            autostart: CheckMenuItem::with_id(
                "autostart",
                "Start with Windows",
                true,
                autostart,
                None,
            ),
            log: MenuItem::with_id("log", "Open log", true, None),
            quit: MenuItem::with_id("quit", "Quit CloudMount", true, None),
        };
        m.menu.append_items(&[
            &m.status,
            &PredefinedMenuItem::separator(),
            &m.open,
            &m.toggle,
            &m.refresh,
            &PredefinedMenuItem::separator(),
            &m.settings,
            &m.autostart,
            &m.log,
            &PredefinedMenuItem::separator(),
            &m.quit,
        ])?;
        Ok(m)
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    cfg_path: PathBuf,
    log_path: PathBuf,
    cfg: Config,
    first_run: bool,
    mounted: Option<Mounted>,
    mount_error: Option<String>,
    tray: Option<TrayIcon>,
    menu: TrayMenu,
    settings: Option<Settings>,
    /// WebView2 keeps its cache here. By default it would use a folder next
    /// to the exe, which is read-only under Program Files.
    web_context: WebContext,
}

/// `%LOCALAPPDATA%\CloudMount\WebView2`
fn webview_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(config_dir);
    let dir = base.join("CloudMount").join("WebView2");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn run() -> Result<()> {
    if sys::already_running() {
        sys::info_box(
            "CloudMount",
            "CloudMount is already running.\n\nLook for the cloud icon in the notification area \
             (click the ^ arrow on the taskbar if it is hidden).",
        );
        return Ok(());
    }
    let log_path = init_logging();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    {
        let p = proxy.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let _ = p.send_event(UserEvent::Menu(e));
        })));
    }
    {
        let p = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            let _ = p.send_event(UserEvent::Tray(e));
        }));
    }

    let cfg_path = Config::default_path();
    let first_run = !cfg_path.exists();
    let cfg = if first_run {
        let c = Config::default();
        c.save(&cfg_path).context("creating the config file")?;
        c
    } else {
        Config::load(&cfg_path).unwrap_or_else(|e| {
            sys::error_box(
                "CloudMount",
                &format!("Your config file could not be read, so defaults are shown.\n\n{e:#}"),
            );
            Config::default()
        })
    };

    let mut app = App {
        proxy,
        cfg_path,
        log_path,
        cfg,
        first_run,
        mounted: None,
        mount_error: None,
        tray: None,
        menu: TrayMenu::new(sys::autostart_enabled())?,
        settings: None,
        web_context: WebContext::new(Some(webview_data_dir())),
    };

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => app.init(target),
            Event::UserEvent(ev) => app.on_user_event(ev, target, control_flow),
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Closing settings only hides the UI; the drive stays mounted.
                app.settings = None;
            }
            _ => {}
        }
    })
}

fn init_logging() -> PathBuf {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("cloudmount.log");
    // Start a fresh log when it gets large.
    if std::fs::metadata(&path)
        .map(|m| m.len() > 5 << 20)
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    }
    path
}

fn tray_icon(active: bool, badge: Badge) -> Option<TrayIco> {
    TrayIco::from_rgba(cloud_rgba(32, active, badge), 32, 32).ok()
}

impl App {
    fn init(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(self.menu.menu.clone()))
            .with_menu_on_left_click(false)
            .with_tooltip("CloudMount")
            .with_icon(tray_icon(false, Badge::None).expect("icon"))
            .build();
        match tray {
            Ok(t) => self.tray = Some(t),
            Err(e) => sys::error_box(
                "CloudMount",
                &format!("Could not create the tray icon: {e}"),
            ),
        }
        tracing::info!("CloudMount {} started", env!("CARGO_PKG_VERSION"));

        let ready = !self.cfg.providers.is_empty();
        if ready && self.cfg.mount_on_startup && winfsp_status().is_ok() {
            self.mount();
        }
        self.update_tray();
        if self.first_run || !ready || winfsp_status().is_err() {
            self.open_settings(target);
        }
    }

    // ----- mounting -----

    fn mount(&mut self) {
        if self.mounted.is_some() {
            return;
        }
        if self.cfg.providers.is_empty() {
            self.mount_error = Some("Add an account in Settings first.".into());
            return;
        }
        match Mounted::start(&self.cfg) {
            Ok(m) => {
                self.mounted = Some(m);
                self.mount_error = None;
            }
            Err(e) => {
                tracing::warn!("mount failed: {e:#}");
                self.mount_error = Some(format!("{e:#}"));
            }
        }
    }

    fn unmount(&mut self) {
        if let Some(m) = self.mounted.take() {
            m.stop();
        }
    }

    fn mount_label(&self) -> String {
        self.mounted
            .as_ref()
            .map(|m| m.mount_point.clone())
            .unwrap_or_default()
    }

    fn update_tray(&mut self) {
        let mounted = self.mounted.is_some();
        let mp = self.mount_label();
        let status = if mounted {
            format!("Mounted at {mp}")
        } else if let Some(e) = &self.mount_error {
            format!("Not mounted — {}", first_line(e, 60))
        } else {
            "Not mounted".to_string()
        };
        self.menu.status.set_text(format!("CloudMount: {status}"));
        self.menu.open.set_enabled(mounted);
        self.menu.refresh.set_enabled(mounted);
        self.menu.open.set_text(if mounted {
            format!("Open {mp}")
        } else {
            "Open drive".into()
        });
        self.menu.toggle.set_text(if mounted {
            format!("Unmount {mp}")
        } else {
            "Mount drive".into()
        });
        self.menu.autostart.set_checked(sys::autostart_enabled());
        if let Some(t) = &self.tray {
            let badge = if mounted {
                Badge::Ok
            } else if self.mount_error.is_some() {
                Badge::Error
            } else {
                Badge::None
            };
            let _ = t.set_icon(tray_icon(mounted, badge));
            let _ = t.set_tooltip(Some(format!("CloudMount: {status}")));
        }
    }

    fn state(&self) -> State {
        let winfsp = winfsp_status();
        let mut free = free_drive_letters();
        // The current letter is "in use" while we are mounted on it: keep it selectable.
        let mp = self.cfg.mount_point.trim().to_uppercase();
        if mp.len() == 2 && !free.contains(&mp) {
            free.push(mp);
            free.sort();
        }
        State {
            config: self.cfg.clone(),
            config_path: self.cfg_path.display().to_string(),
            log_path: self.log_path.display().to_string(),
            first_run: self.first_run,
            mounted: self.mounted.is_some(),
            mount_point: self.mounted.as_ref().map(|m| m.mount_point.clone()),
            mount_error: self.mount_error.clone(),
            winfsp_ok: winfsp.is_ok(),
            winfsp_detail: match winfsp {
                Ok(p) => format!("WinFsp found ({p})"),
                Err(e) => e,
            },
            autostart: sys::autostart_enabled(),
            free_letters: free,
            signed_in: State::signed_in_map(&self.cfg),
            version: env!("CARGO_PKG_VERSION"),
        }
    }

    fn state_json(&self) -> serde_json::Value {
        serde_json::to_value(self.state()).unwrap_or(json!({}))
    }

    // ----- settings window -----

    fn open_settings(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        if let Some(s) = &self.settings {
            s.window.set_minimized(false);
            s.window.set_visible(true);
            s.window.set_focus();
            return;
        }
        let icon = WindowIcon::from_rgba(cloud_rgba(64, true, Badge::None), 64, 64).ok();
        let window = match WindowBuilder::new()
            .with_title("CloudMount Settings")
            .with_inner_size(LogicalSize::new(920.0, 680.0))
            .with_window_icon(icon)
            .build(target)
        {
            Ok(w) => w,
            Err(e) => {
                sys::error_box(
                    "CloudMount",
                    &format!("Could not open the settings window: {e}"),
                );
                return;
            }
        };
        let proxy = self.proxy.clone();
        let webview = WebViewBuilder::new_with_web_context(&mut self.web_context)
            .with_html(SETTINGS_HTML)
            .with_devtools(cfg!(debug_assertions))
            .with_ipc_handler(move |req: wry::http::Request<String>| {
                let _ = proxy.send_event(UserEvent::Ipc(req.body().clone()));
            })
            .build(&window);
        match webview {
            Ok(webview) => self.settings = Some(Settings { webview, window }),
            Err(e) => {
                tracing::error!("WebView2 failed to start: {e:?}");
                sys::error_box(
                    "CloudMount",
                    &format!(
                        "The settings window could not start Microsoft Edge WebView2.\n\nError: {e}\n\n\
                         If WebView2 is missing, install the Evergreen Runtime from \
                         https://developer.microsoft.com/microsoft-edge/webview2/"
                    ),
                )
            }
        }
    }

    fn eval(&self, js: &str) {
        if let Some(s) = &self.settings {
            if let Err(e) = s.webview.evaluate_script(js) {
                tracing::warn!("webview script failed: {e}");
            }
        }
    }

    fn push_state(&self) {
        self.eval(&self.state().to_js());
    }

    fn reply(&self, id: u64, result: std::result::Result<serde_json::Value, String>) {
        self.eval(&Reply::new(id, result).to_js());
    }

    /// Run a blocking job off the UI thread and reply when done.
    fn background<F>(&self, id: u64, refresh_state: bool, job: F)
    where
        F: FnOnce() -> std::result::Result<serde_json::Value, String> + Send + 'static,
    {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = job();
            let _ = proxy.send_event(UserEvent::Reply(id, result));
            if refresh_state {
                let _ = proxy.send_event(UserEvent::StateChanged);
            }
        });
    }

    // ----- events -----

    fn on_user_event(
        &mut self,
        ev: UserEvent,
        target: &EventLoopWindowTarget<UserEvent>,
        control_flow: &mut ControlFlow,
    ) {
        match ev {
            UserEvent::Tray(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }) => self.open_settings(target),
            UserEvent::Tray(_) => {}
            UserEvent::Menu(e) => self.on_menu(e, target, control_flow),
            UserEvent::Ipc(body) => self.on_ipc(&body),
            UserEvent::Reply(id, result) => self.reply(id, result),
            UserEvent::StateChanged => {
                self.update_tray();
                self.push_state();
            }
        }
    }

    fn on_menu(
        &mut self,
        e: MenuEvent,
        target: &EventLoopWindowTarget<UserEvent>,
        control_flow: &mut ControlFlow,
    ) {
        let id = e.id.0.as_str();
        match id {
            "open" => sys::shell_open(&format!("{}\\", self.mount_label())),
            "toggle" => {
                if self.mounted.is_some() {
                    self.unmount();
                } else {
                    self.mount();
                    if let Some(err) = self.mount_error.clone() {
                        if winfsp_status().is_err() || self.cfg.providers.is_empty() {
                            self.open_settings(target);
                        } else {
                            std::thread::spawn(move || sys::error_box("Could not mount", &err));
                        }
                    }
                }
                self.update_tray();
                self.push_state();
            }
            "refresh" => {
                if let Some(m) = &self.mounted {
                    m.refresh();
                }
            }
            "settings" => self.open_settings(target),
            "autostart" => {
                let want = !sys::autostart_enabled();
                if let Err(err) = sys::set_autostart(want) {
                    std::thread::spawn(move || sys::error_box("CloudMount", &err));
                }
                self.update_tray();
                self.push_state();
            }
            "log" => sys::open_in_notepad(&self.log_path),
            "quit" => {
                self.settings = None;
                self.unmount();
                self.tray = None;
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    }

    fn on_ipc(&mut self, body: &str) {
        let env: Envelope = match serde_json::from_str(body) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("bad message from settings page: {e}: {body}");
                return;
            }
        };
        let id = env.id;
        match env.req {
            Request::GetState => self.reply(id, Ok(self.state_json())),
            Request::Save { config } => {
                let errors = config.validate();
                if !errors.is_empty() {
                    return self.reply(id, Err(errors.join("\n")));
                }
                if let Err(e) = config.save(&self.cfg_path) {
                    return self.reply(id, Err(format!("Could not save: {e:#}")));
                }
                self.cfg = config;
                self.first_run = false;
                // Apply: remount with the new settings if mounted (or mount now
                // if this save made the setup complete).
                let was_mounted = self.mounted.is_some();
                if was_mounted {
                    self.unmount();
                }
                if was_mounted || (self.cfg.mount_on_startup && !self.cfg.providers.is_empty()) {
                    self.mount();
                }
                self.update_tray();
                self.reply(id, Ok(self.state_json()));
            }
            Request::Mount => {
                self.mount();
                self.update_tray();
                match &self.mount_error {
                    Some(e) => self.reply(id, Err(e.clone())),
                    None => self.reply(id, Ok(self.state_json())),
                }
            }
            Request::Unmount => {
                self.unmount();
                self.update_tray();
                self.reply(id, Ok(self.state_json()));
            }
            Request::Refresh => {
                if let Some(m) = &self.mounted {
                    m.refresh();
                }
                self.reply(id, Ok(json!("Folder listings refreshed.")));
            }
            Request::TestProvider { provider } => self.background(id, false, move || {
                app::test_provider(&provider).map(|s| json!(s))
            }),
            Request::GoogleSignIn { provider } => {
                let p: ProviderConfig = provider;
                self.background(id, true, move || app::google_sign_in(&p).map(|s| json!(s)))
            }
            Request::SetAutostart { enabled } => {
                let r = sys::set_autostart(enabled);
                self.update_tray();
                match r {
                    Ok(()) => self.reply(id, Ok(self.state_json())),
                    Err(e) => self.reply(id, Err(e)),
                }
            }
            Request::PickFolder => self.background(id, false, || {
                Ok(rfd::FileDialog::new()
                    .set_title("Choose a folder to show in CloudMount")
                    .pick_folder()
                    .map(|p| json!(p.display().to_string()))
                    .unwrap_or(serde_json::Value::Null))
            }),
            Request::Open { target } => {
                match target.as_str() {
                    "drive" if self.mounted.is_some() => {
                        sys::shell_open(&format!("{}\\", self.mount_label()))
                    }
                    "config" => sys::shell_open(&config_dir().display().to_string()),
                    "log" => sys::open_in_notepad(&self.log_path),
                    "winfsp" => sys::shell_open(WINFSP_URL),
                    t if t.starts_with("url:https://") => sys::shell_open(&t[4..]),
                    _ => {}
                }
                self.reply(id, Ok(serde_json::Value::Null));
            }
        }
    }
}

fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max).collect::<String>())
    } else {
        line.to_string()
    }
}
