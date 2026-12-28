//! The application and its window: a header bar, the connection shown in
//! place, and the focused pane of the attached session's active window.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use baud_client_core::SessionId;
use baud_client_core::client::Client;
use baud_client_core::connection::ConnectionState;
use baud_client_core::engine::{CallError, EngineConfig, Event, PaneState, Refused};
use baud_client_core::link::local::LocalDialer;
use baud_client_core::session::{Block, Session};
use baud_proto::local;
use baud_proto::methods::client::{Selection, SetClipboardParams};
use baud_proto::methods::session::{SessionCreate, SessionCreateParams, SessionList};
use baud_proto::methods::{NoParams, Software};
use gtk::{gdk, gio, glib};

use crate::desktop;
use crate::gpu::Gpu;
use crate::terminal::TerminalView;

/// The application ID. Provisional: the reverse-DNS prefix waits on the
/// project's domain (#172).
pub const APP_ID: &str = "io.github.mateusrodrigues.Baud";

/// How the app names itself to the server.
const CLIENT_NAME: &str = "baud-gtk";

pub const USAGE: &str = "\
Usage: baud-gtk [--server NAME] [SESSION]

Opens a window on a session of the Baud server on this computer: SESSION
(an ID, label or position), or else the first session, or a new one if
there is none.

Options:
  --server NAME   The local server to connect to (default: default)
  -h, --help      Print this help
  -V, --version   Print the version
";

/// What the command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub server: String,
    pub session: Option<String>,
}

/// Reads the command line (without the program name). `Ok(None)` means
/// help or the version was asked for.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Options>, String> {
    let mut server = local::DEFAULT_SERVER.to_owned();
    let mut session = None;
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" | "-V" | "--version" => return Ok(None),
            "--server" => {
                server = args.next().ok_or("--server needs a name")?;
            }
            s if s.starts_with("--server=") => server = s["--server=".len()..].to_owned(),
            s if s.starts_with('-') && s != "-" => return Err(format!("unknown option `{s}`")),
            _ if session.is_some() => return Err(format!("unexpected argument `{a}`")),
            _ => session = Some(a),
        }
    }
    if !local::is_valid_server_name(&server) {
        return Err(format!("`{server}` isn't a server name"));
    }
    Ok(Some(Options { server, session }))
}

/// Runs the app until its last window closes.
pub fn run(options: Options) -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        // Each launch is its own window on its own connection, for now.
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| AppWindow::open(app, &options));
    // The command line was read already.
    app.run_with_args::<&str>(&[])
}

/// What the client's thread and the calls tell the window.
enum Msg {
    Core(Event),
    Listed(Result<Vec<String>, CallError>),
    Created(Result<String, CallError>),
}

/// The block a window shows for the attached session: the focused block of
/// its active window.
pub fn focused_block<'a>(sessions: &'a [Session], attached: &SessionId) -> Option<&'a Block> {
    let session = sessions.iter().find(|s| &s.id == attached)?;
    let window = session
        .windows
        .iter()
        .find(|w| w.id == session.active_window)?;
    window.blocks.iter().find(|b| b.id == window.focused)
}

/// The window's title: the program's title, else the block's or the
/// session's label.
pub fn title(session: Option<&Session>, block: Option<&Block>) -> String {
    block
        .and_then(|b| b.title.clone().or_else(|| b.label.clone()))
        .or_else(|| session.and_then(|s| s.label.clone()))
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "Baud".to_owned())
}

/// What the person should know about the connection: a line under the
/// title, and a banner while there is something to do or wait for.
pub fn connection_text(state: &ConnectionState) -> (&'static str, Option<String>) {
    match state {
        ConnectionState::Connecting => ("Connecting…", None),
        ConnectionState::Connected => ("This computer", None),
        ConnectionState::Reconnecting { .. } => (
            "Reconnecting…",
            Some("Reconnecting to the server on this computer. What you type is sent once it's back.".to_owned()),
        ),
        ConnectionState::Offline { reason, .. } => ("Offline", Some(format!("Offline: {reason}"))),
    }
}

fn refused_text(why: Refused) -> &'static str {
    match why {
        Refused::Offline => "Not sent: there is no connection to the server",
        Refused::Full => "Not sent: too much is waiting for the connection",
        Refused::ReadOnly => "Not sent: this device may only watch",
        Refused::NoProgram => "Not sent: nothing is running in this pane",
    }
}

struct AppWindow {
    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    banner: adw::Banner,
    toasts: adw::ToastOverlay,
    notice: gtk::Label,
    view: TerminalView,
    client: Rc<Client>,
    tx: async_channel::Sender<Msg>,
    state: RefCell<State>,
    /// The toast on screen, so a burst of refused keys shows one.
    toast: Rc<RefCell<Option<adw::Toast>>>,
    /// Kept so its change signal keeps coming.
    _interface: Option<gio::Settings>,
}

#[derive(Default)]
struct State {
    sessions: Arc<[Session]>,
    attached: Option<SessionId>,
    /// The session the command line named.
    wanted: Option<String>,
    /// A list or create to pick a session is under way.
    choosing: bool,
    connection: Option<ConnectionState>,
    /// The shown block's state, from its last event.
    pane: Option<PaneState>,
    attach_error: Option<String>,
}

impl AppWindow {
    fn open(app: &adw::Application, options: &Options) {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Baud")
            .build();
        match Self::build(&window, options) {
            Ok(()) => {}
            Err(e) => {
                let page = adw::StatusPage::builder()
                    .icon_name("dialog-error-symbolic")
                    .title("Baud can't start")
                    .description(glib::markup_escape_text(&e).as_str())
                    .build();
                let toolbar = adw::ToolbarView::new();
                toolbar.add_top_bar(&adw::HeaderBar::new());
                toolbar.set_content(Some(&page));
                window.set_content(Some(&toolbar));
                window.set_default_size(640, 480);
            }
        }
        window.present();
    }

    fn build(window: &adw::ApplicationWindow, options: &Options) -> Result<(), String> {
        let socket = socket_path(&options.server)?;
        let gpu = Rc::new(Gpu::new().map_err(|e| e.to_string())?);
        let interface = desktop::interface_settings();
        let style = adw::StyleManager::default();

        let (tx, rx) = async_channel::unbounded();
        let events = tx.clone();
        let config = EngineConfig {
            // The local socket is fast: a pane's snapshot can bring all
            // the scrollback the terminal keeps.
            snapshot_scrollback: u32::try_from(EngineConfig::default().scrollback_lines)
                .unwrap_or(u32::MAX),
            ..EngineConfig::default()
        };
        let client = Rc::new(Client::start(
            LocalDialer {
                path: socket,
                client: Software {
                    name: CLIENT_NAME.to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                },
            },
            config,
            move |e| {
                let _ = events.send_blocking(Msg::Core(e));
            },
        ));

        let view = TerminalView::new(
            Rc::clone(&client),
            gpu,
            desktop::font(interface.as_ref()),
            desktop::theme(style.is_dark()),
        )
        .map_err(|e| e.to_string())?;

        let title = adw::WindowTitle::new("Baud", "Connecting…");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let banner = adw::Banner::builder()
            .use_markup(false)
            .button_label("Retry Now")
            .build();
        let notice = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .visible(false)
            .css_classes(["title-4", "dim-label"])
            .build();
        let overlay = gtk::Overlay::builder().child(&view).build();
        overlay.add_overlay(&notice);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&overlay));
        let toolbar = adw::ToolbarView::builder()
            .content(&toasts)
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&banner);
        window.set_content(Some(&toolbar));

        let win = Rc::new(AppWindow {
            window: window.clone(),
            title,
            banner,
            toasts,
            notice,
            view: view.clone(),
            client: Rc::clone(&client),
            tx,
            state: RefCell::new(State {
                wanted: options.session.clone(),
                ..State::default()
            }),
            toast: Rc::default(),
            _interface: interface.clone(),
        });

        if let Some(session) = &options.session {
            client.attach(session.clone());
        }

        let c = Rc::clone(&client);
        win.banner.connect_button_clicked(move |_| c.retry_now());
        let w = Rc::downgrade(&win);
        view.connect_error_changed(move |_| {
            if let Some(win) = w.upgrade() {
                win.update_notice();
            }
        });

        // Handlers on the app-wide style and GTK settings hold the view
        // weakly, and go when the window does.
        let mut globals: Vec<(glib::Object, glib::SignalHandlerId)> = Vec::new();
        let v = view.downgrade();
        let id = style.connect_dark_notify(move |s| {
            if let Some(v) = v.upgrade() {
                v.set_theme(desktop::theme(s.is_dark()));
            }
        });
        globals.push((style.upcast(), id));
        if let Some(settings) = &interface {
            let v = view.downgrade();
            desktop::on_font_changed(settings, move |s| {
                if let Some(v) = v.upgrade() {
                    v.set_font(desktop::font(Some(s)));
                }
            });
        }
        if let Some(gtk_settings) = gtk::Settings::default() {
            let v = view.downgrade();
            let s = interface.as_ref().map(|i| i.downgrade());
            let id = gtk_settings.connect_gtk_xft_dpi_notify(move |_| {
                if let Some(v) = v.upgrade() {
                    let s = s.as_ref().and_then(|s| s.upgrade());
                    v.set_font(desktop::font(s.as_ref()));
                }
            });
            globals.push((gtk_settings.upcast(), id));
        }

        let w = Rc::downgrade(&win);
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                let Some(win) = w.upgrade() else { break };
                win.handle(msg);
            }
        });
        // The window owns the controller from here on; closing it drops
        // the client, which sends what was typed and hangs up.
        let keep = RefCell::new(Some((win, globals)));
        window.connect_close_request(move |_| {
            if let Some((_win, globals)) = keep.take() {
                for (object, id) in globals {
                    object.disconnect(id);
                }
            }
            glib::Propagation::Proceed
        });
        view.grab_focus();
        Ok(())
    }

    fn handle(&self, msg: Msg) {
        match msg {
            Msg::Core(e) => self.event(e),
            Msg::Listed(Ok(ids)) => match ids.first() {
                Some(id) => {
                    self.state.borrow_mut().choosing = false;
                    self.client.attach(id.clone());
                }
                None => self.create_session(),
            },
            Msg::Created(Ok(id)) => {
                self.state.borrow_mut().choosing = false;
                self.client.attach(id);
            }
            Msg::Listed(Err(e)) | Msg::Created(Err(e)) => {
                self.state.borrow_mut().choosing = false;
                // Lost with the connection: the next one tries again.
                if e != CallError::Disconnected {
                    self.show_attach_error(format!("Can't open a session: {e}"));
                }
            }
        }
    }

    fn event(&self, event: Event) {
        match event {
            Event::Connection(state) => {
                let connected = state == ConnectionState::Connected;
                self.state.borrow_mut().connection = Some(state);
                self.update_connection();
                if connected {
                    self.choose_session();
                }
            }
            Event::Sessions(sessions) => {
                self.state.borrow_mut().sessions = sessions;
                self.update_block();
            }
            Event::Attached(Some(id)) => {
                {
                    let mut s = self.state.borrow_mut();
                    s.attached = Some(id);
                    s.attach_error = None;
                }
                self.update_block();
            }
            Event::Attached(None) => {
                // The session closed: its last program exited, as when a
                // terminal's shell does.
                let was = self.state.borrow_mut().attached.take();
                if was.is_some() {
                    self.window.close();
                }
            }
            Event::AttachFailed(e) => {
                let wanted = self.state.borrow().wanted.clone();
                let what = wanted.map_or_else(|| "the session".to_owned(), |w| format!("“{w}”"));
                self.show_attach_error(format!("Can't open {what}: {}", e.message));
            }
            Event::Pane { block, state } => {
                if self.view.block().as_ref() == Some(&block) {
                    self.state.borrow_mut().pane = Some(state);
                    self.update_notice();
                }
            }
            Event::PaneChanged(block) => {
                if self.view.block().as_ref() == Some(&block) {
                    self.view.changed();
                }
            }
            Event::SetClipboard(p) => self.set_clipboard(&p),
            Event::InputRefused { why, .. } => self.toast(refused_text(why)),
            Event::InputDiscarded { count, .. } => self.toast(&format!(
                "{count} {} typed while disconnected weren't sent",
                if count == 1 { "input" } else { "inputs" }
            )),
            Event::ServerError(e) => self.toast(&e.message),
            // Program status (badges, notifications) and host keys come
            // with the tabs and remote servers.
            Event::Status(_) | Event::Exited { .. } | Event::HostKeyRotated(_) => {}
        }
    }

    /// With no session named, shows the first there is, or a new one.
    fn choose_session(&self) {
        {
            let mut s = self.state.borrow_mut();
            if s.attached.is_some() || s.wanted.is_some() || s.choosing {
                return;
            }
            s.choosing = true;
        }
        let tx = self.tx.clone();
        self.client.call::<SessionList>(NoParams {}, move |r| {
            let ids = r.map(|l| l.sessions.into_iter().map(|s| s.id).collect());
            let _ = tx.send_blocking(Msg::Listed(ids));
        });
    }

    fn create_session(&self) {
        let tx = self.tx.clone();
        self.client
            .call::<SessionCreate>(SessionCreateParams::default(), move |r| {
                let _ = tx.send_blocking(Msg::Created(r.map(|c| c.session)));
            });
    }

    /// Shows the block the attached session has in focus.
    fn update_block(&self) {
        let (block, title) = {
            let s = self.state.borrow();
            let session = s
                .attached
                .as_ref()
                .and_then(|id| s.sessions.iter().find(|x| &x.id == id));
            let block = s
                .attached
                .as_ref()
                .and_then(|id| focused_block(&s.sessions, id));
            (block.map(|b| b.id.clone()), title(session, block))
        };
        if block != self.view.block() {
            self.state.borrow_mut().pane = None;
            self.view.set_block(block.clone());
        }
        self.title.set_title(&title);
        self.window.set_title(Some(&title));
        self.update_notice();
    }

    fn update_connection(&self) {
        let s = self.state.borrow();
        let Some(state) = &s.connection else { return };
        let (subtitle, banner) = connection_text(state);
        self.title.set_subtitle(subtitle);
        let retry = matches!(state, ConnectionState::Offline { .. });
        self.banner
            .set_button_label(if retry { Some("Retry Now") } else { None });
        match banner {
            Some(text) => {
                self.banner.set_title(&text);
                self.banner.set_revealed(true);
            }
            None => self.banner.set_revealed(false),
        }
    }

    /// Says why the pane shows no program, over it, when it doesn't.
    fn update_notice(&self) {
        let s = self.state.borrow();
        let text = if let Some(e) = &s.attach_error {
            Some(e.clone())
        } else {
            match &s.pane {
                Some(PaneState::NotRunning) => {
                    Some("The program in this pane isn't running.".to_owned())
                }
                Some(PaneState::Failed(why)) => Some(format!("Can't show this pane: {why}")),
                _ => self
                    .view
                    .error()
                    .map(|e| format!("Can't draw this pane: {e}")),
            }
        };
        match text {
            Some(t) => {
                self.notice.set_text(&t);
                self.notice.set_visible(true);
            }
            None => self.notice.set_visible(false),
        }
    }

    fn show_attach_error(&self, text: String) {
        self.state.borrow_mut().attach_error = Some(text);
        self.update_notice();
    }

    fn toast(&self, text: &str) {
        if let Some(t) = self.toast.borrow().as_ref()
            && t.title().as_deref() == Some(text)
        {
            return;
        }
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        let shown = Rc::clone(&self.toast);
        toast.connect_dismissed(move |t| {
            let mut shown = shown.borrow_mut();
            if shown.as_ref() == Some(t) {
                *shown = None;
            }
        });
        self.toast.replace(Some(toast.clone()));
        self.toasts.add_toast(toast);
    }

    /// A program wrote to the clipboard (OSC 52), and the server chose this
    /// client to put it there.
    fn set_clipboard(&self, p: &SetClipboardParams) {
        let data = glib::base64_decode(&p.data);
        // GTK's clipboard holds text here: other bytes are dropped.
        let Ok(text) = String::from_utf8(data) else {
            return;
        };
        // Nor can it hold a NUL: GLib would cut the text there.
        if text.contains('\0') {
            return;
        }
        let display = WidgetExt::display(&self.window);
        for selection in &p.selections {
            let clipboard = match selection {
                Selection::Clipboard => display.clipboard(),
                Selection::Primary => display.primary_clipboard(),
            };
            if text.is_empty() {
                let _ = clipboard.set_content(None::<&gdk::ContentProvider>);
            } else {
                clipboard.set_text(&text);
            }
        }
    }
}

/// The local server's socket.
fn socket_path(server: &str) -> Result<PathBuf, String> {
    let dir = local::runtime_dir().ok_or(
        "no runtime directory for the server's socket: XDG_RUNTIME_DIR is unset and /run/user/<uid> isn't usable",
    )?;
    Ok(local::socket_path(&dir.path, server))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Result<Option<Options>, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn command_line() {
        assert_eq!(
            args(&[]),
            Ok(Some(Options {
                server: "default".into(),
                session: None
            }))
        );
        assert_eq!(
            args(&["--server", "work", "api"]),
            Ok(Some(Options {
                server: "work".into(),
                session: Some("api".into())
            }))
        );
        assert_eq!(
            args(&["--server=work"]).unwrap().unwrap().server,
            "work".to_owned()
        );
        assert_eq!(args(&["--help"]), Ok(None));
        assert!(args(&["--server"]).is_err());
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["a", "b"]).is_err());
        assert!(args(&["--server", "../x"]).is_err());
    }
}
