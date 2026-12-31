//! What the panes of one window share: the client, and the renderer with its
//! font, theme and glyph atlas, which would otherwise be made again for each
//! pane.

use std::cell::{Ref, RefCell};
use std::rc::Rc;

use baud_client_core::BlockId;
use baud_client_core::connection::ConnectionState;
use baud_proto::methods::session::Direction;
use baud_render::{FontConfig, Renderer, Theme, View};
use gtk::{gdk, glib};

use crate::client::Client;
use crate::connection::Connection;
use crate::gpu::{self, Gpu};
use crate::terminal::TerminalView;

/// Something a pane or the space around it tells the window.
pub enum PaneEvent {
    /// A pane got keyboard focus.
    Focused(BlockId),
    /// The person asked for a pane's menu, at a point in it.
    Menu(TerminalView, f64, f64),
    /// A divider is being dragged to a column or row.
    Dragged {
        block: BlockId,
        side: Direction,
        to: u16,
    },
    /// The panes have more or less room, or their cells another size.
    Room,
    /// Drawing started to fail, fails otherwise, or works again.
    Error,
}

type Handler = Rc<dyn Fn(PaneEvent)>;

pub struct Canvas {
    /// The window's, until it goes to another server.
    client: RefCell<Rc<Client>>,
    connection: RefCell<Connection>,
    gpu: Rc<Gpu>,
    drawing: RefCell<Drawing>,
    handler: RefCell<Option<Handler>>,
}

struct Drawing {
    renderer: Renderer,
    /// The font, at a scale factor of 1.
    font: FontConfig,
    scale: f64,
    /// Goes up when every pane has to be drawn again.
    generation: u64,
    /// The last failure, until something is drawn.
    error: Option<String>,
}

impl Canvas {
    /// For a client of the server called `host`. Fails if the renderer finds
    /// no font.
    pub fn new(
        client: Rc<Client>,
        host: String,
        gpu: Rc<Gpu>,
        font: FontConfig,
        theme: Theme,
    ) -> Result<Self, baud_render::Error> {
        let renderer = Renderer::new(&gpu.device, gpu::FORMAT, font.clone(), theme)?;
        Ok(Self {
            client: RefCell::new(client),
            connection: RefCell::new(Connection {
                state: ConnectionState::Connecting,
                host,
                read_only: false,
            }),
            gpu,
            drawing: RefCell::new(Drawing {
                renderer,
                font,
                scale: 1.0,
                generation: 0,
                error: None,
            }),
            handler: RefCell::default(),
        })
    }

    pub fn client(&self) -> Rc<Client> {
        Rc::clone(&self.client.borrow())
    }

    /// The panes there will be are this client's, of the server called
    /// `host`. Those there are go to nothing with
    /// [`PaneGrid::clear`](crate::panes::PaneGrid::clear).
    pub fn set_client(&self, client: Rc<Client>, host: String) {
        self.client.replace(client);
        self.connection.replace(Connection {
            state: ConnectionState::Connecting,
            host,
            read_only: false,
        });
    }

    /// Calls `f` with what the panes have to say.
    pub fn connect(&self, f: impl Fn(PaneEvent) + 'static) {
        self.handler.replace(Some(Rc::new(f)));
    }

    pub fn emit(&self, event: PaneEvent) {
        let handler = self.handler.borrow().clone();
        if let Some(f) = handler {
            f(event);
        }
    }

    /// How the panes are connected to their server.
    pub fn connection(&self) -> Ref<'_, Connection> {
        self.connection.borrow()
    }

    /// The panes hear of it with
    /// [`connection_changed`](crate::panes::PaneGrid::connection_changed).
    pub fn set_connection(&self, state: ConnectionState, read_only: bool) {
        let mut c = self.connection.borrow_mut();
        c.state = state;
        c.read_only = read_only;
    }

    pub fn set_theme(&self, theme: Theme) {
        let mut d = self.drawing.borrow_mut();
        d.renderer.set_theme(theme);
        d.generation += 1;
    }

    /// Switches fonts (at a scale factor of 1; the window's is applied).
    pub fn set_font(&self, font: FontConfig) {
        self.drawing.borrow_mut().font = font;
        self.apply_font();
    }

    /// Follows the scale factor of the screen: glyphs are rasterized for it.
    /// Returns whether it changed.
    pub fn set_scale(&self, scale: f64) -> bool {
        if (self.scale() - scale).abs() < f64::EPSILON {
            return false;
        }
        self.drawing.borrow_mut().scale = scale;
        self.apply_font();
        true
    }

    fn apply_font(&self) {
        let changed = {
            let mut d = self.drawing.borrow_mut();
            let config = FontConfig {
                scale: d.scale as f32,
                ..d.font.clone()
            };
            let r = d.renderer.set_font(config).map_err(|e| e.to_string());
            d.generation += 1;
            d.note(r.err())
        };
        self.error_changed(changed);
    }

    pub fn scale(&self) -> f64 {
        self.drawing.borrow().scale
    }

    pub fn generation(&self) -> u64 {
        self.drawing.borrow().generation
    }

    pub fn with_theme<R>(&self, f: impl FnOnce(&Theme) -> R) -> R {
        f(self.drawing.borrow().renderer.theme())
    }

    /// The font family the text is in, as it was asked for.
    pub fn family(&self) -> String {
        let d = self.drawing.borrow();
        d.font
            .families
            .first()
            .map_or_else(|| "Monospace".to_owned(), Clone::clone)
    }

    /// A cell in device pixels.
    pub fn cell_px(&self) -> (u32, u32) {
        let m = self.drawing.borrow().renderer.metrics();
        (m.width.max(1), m.height.max(1))
    }

    /// A cell in logical pixels.
    pub fn cell(&self) -> (f64, f64) {
        let (w, h) = self.cell_px();
        let scale = self.scale();
        (f64::from(w) / scale, f64::from(h) / scale)
    }

    /// The panes' background.
    pub fn background(&self) -> gdk::RGBA {
        self.shade(0.0)
    }

    /// The lines between panes: quiet, and visible on any theme.
    pub fn line(&self) -> gdk::RGBA {
        self.shade(0.18)
    }

    /// The background, this far towards the text's color.
    fn shade(&self, towards: f32) -> gdk::RGBA {
        let d = self.drawing.borrow();
        let (bg, fg) = (d.renderer.theme().background, d.renderer.theme().foreground);
        let mix = |b: u8, f: u8| {
            (f32::from(b) + (f32::from(f) - f32::from(b)) * towards) / f32::from(u8::MAX)
        };
        gdk::RGBA::new(mix(bg.r, fg.r), mix(bg.g, fg.g), mix(bg.b, fg.b), 1.0)
    }

    /// Draws a pane into `target`. `None` if that failed: see
    /// [`error`](Self::error).
    pub fn draw(
        &self,
        target: &mut Option<gpu::Target>,
        view: &View<'_>,
    ) -> Option<gdk::MemoryTexture> {
        let (texture, changed) = {
            let mut d = self.drawing.borrow_mut();
            let r = gpu::Target::draw(target, &self.gpu, &mut d.renderer, view);
            let (texture, error) = match r {
                Ok(t) => (Some(t), None),
                Err(e) => (None, Some(e)),
            };
            (texture, d.note(error))
        };
        self.error_changed(changed);
        texture
    }

    /// Why the last pane wasn't drawn, if it wasn't.
    pub fn error(&self) -> Option<String> {
        self.drawing.borrow().error.clone()
    }

    /// Told from the main loop: this may be while a pane is being drawn.
    fn error_changed(&self, changed: bool) {
        if changed && let Some(f) = self.handler.borrow().clone() {
            glib::idle_add_local_once(move || f(PaneEvent::Error));
        }
    }
}

impl Drawing {
    fn note(&mut self, error: Option<String>) -> bool {
        let changed = self.error != error;
        self.error = error;
        changed
    }
}
