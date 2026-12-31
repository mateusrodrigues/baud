//! A tab's panes, laid out where the server has them, with the lines
//! between them to drag; and the space the tabs' panes are in.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

use baud_client_core::BlockId;
use baud_client_core::engine::PaneState;
use baud_client_core::session::Window;
use baud_proto::methods::session::Direction;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};

use crate::canvas::{Canvas, PaneEvent};
use crate::connection::Chip;
use crate::layout::{self, Axis, Divider, PADDING};
use crate::names;
use crate::terminal::TerminalView;

/// How wide a divider is to the pointer, in logical pixels. It lies on the
/// panes' padding, not on their text.
const GRAB: i32 = 2 * PADDING + layout::LINE;

/// The size a window asks for before it knows better, in cells.
const NATURAL: (u16, u16) = (80, 24);

glib::wrapper! {
    /// The panes of one window of the session.
    pub struct PaneGrid(ObjectSubclass<imp::PaneGrid>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

/// A block shown in the grid.
pub struct Pane {
    view: TerminalView,
    /// The view, with the notice over it.
    holder: gtk::Overlay,
    /// Says why there is no program to see.
    notice: gtk::Label,
    /// Says how the connection is, when it isn't fine.
    chip: Chip,
}

/// A divider on screen.
struct Handle {
    divider: Divider,
    widget: gtk::Box,
    /// Where it is, in the grid.
    rect: gdk::Rectangle,
}

impl PaneGrid {
    pub fn new(canvas: Rc<Canvas>) -> Self {
        let grid: Self = glib::Object::new();
        let _ = grid.imp().canvas.set(canvas);
        grid.connect_dragging();
        grid
    }

    fn canvas(&self) -> &Rc<Canvas> {
        self.imp().canvas.get().expect("made with PaneGrid::new")
    }

    /// Shows the window's blocks as they are now.
    pub fn update(&self, window: &Window) {
        let imp = self.imp();
        if imp.window.borrow().as_ref() == Some(window) {
            return;
        }
        let gone: Vec<Pane> = {
            let mut panes = imp.panes.borrow_mut();
            let (kept, gone) = std::mem::take(&mut *panes).into_iter().partition(|p| {
                window
                    .blocks
                    .iter()
                    .any(|b| p.view.block() == Some(b.id.clone()))
            });
            *panes = kept;
            gone
        };
        for pane in gone {
            pane.view.set_block(None);
            pane.holder.unparent();
        }
        for b in &window.blocks {
            if self.view(&b.id).is_none() {
                let pane = Pane::new(Rc::clone(self.canvas()), &b.id);
                // Under the dividers.
                let above = imp.handles.borrow().first().map(|h| h.widget.clone());
                pane.holder.insert_before(self, above.as_ref());
                imp.panes.borrow_mut().push(pane);
            }
            if let Some(view) = self.view(&b.id) {
                let title = names::pane(b);
                view.update_property(&[gtk::accessible::Property::Label(&title)]);
            }
        }
        self.update_handles(layout::dividers(
            &window.blocks,
            (window.size.cols, window.size.rows),
        ));
        imp.window.replace(Some(window.clone()));
        self.queue_allocate();
        self.queue_draw();
    }

    /// Ends what is being composed in its panes, as
    /// [`TerminalView::reset_im`] does.
    pub fn reset_im(&self) {
        let views: Vec<_> = {
            let panes = self.imp().panes.borrow();
            panes.iter().map(|p| p.view.clone()).collect()
        };
        for view in views {
            view.reset_im();
        }
    }

    /// Shows nothing any more: its window is another server's.
    pub fn clear(&self) {
        let imp = self.imp();
        for pane in imp.panes.take() {
            pane.view.set_block(None);
            pane.holder.unparent();
        }
        self.update_handles(Vec::new());
        imp.window.take();
    }

    fn update_handles(&self, dividers: Vec<Divider>) {
        let mut handles = self.imp().handles.borrow_mut();
        // The same widgets as long as there are as many of them.
        while handles.len() > dividers.len() {
            if let Some(h) = handles.pop() {
                h.widget.unparent();
            }
        }
        for (i, divider) in dividers.into_iter().enumerate() {
            if let Some(h) = handles.get_mut(i) {
                h.divider = divider;
            } else {
                let widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                widget.set_parent(self);
                handles.push(Handle {
                    divider,
                    widget,
                    rect: gdk::Rectangle::new(0, 0, 0, 0),
                });
            }
        }
        for h in handles.iter() {
            h.widget.set_cursor_from_name(Some(match h.divider.side {
                Direction::Left | Direction::Right => "col-resize",
                Direction::Up | Direction::Down => "row-resize",
            }));
        }
    }

    /// Whether it has shown its window yet.
    pub fn is_populated(&self) -> bool {
        self.imp().window.borrow().is_some()
    }

    pub fn view(&self, block: &BlockId) -> Option<TerminalView> {
        let panes = self.imp().panes.borrow();
        panes
            .iter()
            .map(|p| &p.view)
            .find(|v| v.block().as_ref() == Some(block))
            .cloned()
    }

    /// Follows the state of a block's program.
    pub fn set_state(&self, block: &BlockId, state: &PaneState) {
        let text = match state {
            PaneState::NotRunning => Some("The program in this pane isn't running.".to_owned()),
            PaneState::Failed(why) => Some(format!("Can't show this pane: {why}")),
            _ => None,
        };
        let panes = self.imp().panes.borrow();
        if let Some(p) = panes
            .iter()
            .find(|p| p.view.block().as_ref() == Some(block))
        {
            p.notice.set_text(text.as_deref().unwrap_or_default());
            p.notice.set_visible(text.is_some());
            p.chip.set_pane(state);
        }
    }

    /// Follows the connection the canvas has.
    pub fn connection_changed(&self) {
        for p in self.imp().panes.borrow().iter() {
            p.chip.update();
        }
    }

    /// Something typed into a block went nowhere: there is no connection.
    pub fn refuse(&self, block: &BlockId) {
        let panes = self.imp().panes.borrow();
        if let Some(p) = panes
            .iter()
            .find(|p| p.view.block().as_ref() == Some(block))
        {
            p.chip.refuse();
        }
    }

    /// Draws everything again: the font, theme or scale factor changed.
    pub fn refresh(&self) {
        for p in self.imp().panes.borrow().iter() {
            p.view.queue_draw();
        }
        self.queue_allocate();
        self.queue_draw();
    }

    /// The columns and rows as they are on screen.
    fn axes(&self) -> Option<(Axis, Axis)> {
        let window = self.imp().window.borrow();
        let w = window.as_ref()?;
        Some(Axis::both(
            &w.blocks,
            (w.size.cols, w.size.rows),
            self.canvas().cell(),
            (self.width(), self.height()),
        ))
    }

    fn allocate_children(&self) {
        let Some((x, y)) = self.axes() else { return };
        let imp = self.imp();
        let window = imp.window.borrow();
        let blocks = window.iter().flat_map(|w| &w.blocks);
        for block in blocks {
            let panes = imp.panes.borrow();
            let Some(pane) = panes
                .iter()
                .find(|p| p.view.block().as_ref() == Some(&block.id))
            else {
                continue;
            };
            let (left, width) = x.span(block.area.col, block.area.cols);
            let (top, height) = y.span(block.area.row, block.area.rows);
            place(&pane.holder, left, top, width, height);
            pane.chip.fit(width);
        }
        for h in imp.handles.borrow_mut().iter_mut() {
            let (at, along) = (h.divider.at, h.divider.along);
            let middle = GRAB / 2 + layout::LINE;
            h.rect = match h.divider.side {
                Direction::Left | Direction::Right => {
                    let (top, height) = y.span(along.0, along.1);
                    gdk::Rectangle::new(x.span(at, 1).0 - middle, top, GRAB, height)
                }
                Direction::Up | Direction::Down => {
                    let (left, width) = x.span(along.0, along.1);
                    gdk::Rectangle::new(left, y.span(at, 1).0 - middle, width, GRAB)
                }
            };
            let r = h.rect;
            place(&h.widget, r.x(), r.y(), r.width(), r.height());
        }
    }

    /// The grid has the gesture rather than the dividers: they move under
    /// the pointer as they are dragged.
    fn connect_dragging(&self) {
        let drag = gtk::GestureDrag::new();
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        // With the column or row it was last dragged to.
        let dragged: Rc<RefCell<Option<(Divider, u16)>>> = Rc::default();
        let grid = self.downgrade();
        let start = Rc::clone(&dragged);
        drag.connect_drag_begin(move |g, x, y| {
            let found = grid.upgrade().and_then(|grid| {
                let handles = grid.imp().handles.borrow();
                // Where two cross, the later one is on top.
                handles
                    .iter()
                    .rev()
                    .find(|h| h.rect.contains_point(x as i32, y as i32))
                    .map(|h| (h.divider.clone(), h.divider.at))
            });
            g.set_state(if found.is_some() {
                gtk::EventSequenceState::Claimed
            } else {
                gtk::EventSequenceState::Denied
            });
            start.replace(found);
        });
        let grid = self.downgrade();
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(grid) = grid.upgrade() else { return };
            let mut dragged = dragged.borrow_mut();
            let (Some((d, last)), Some((x, y))) = (dragged.as_mut(), grid.axes()) else {
                return;
            };
            let to = match d.side {
                Direction::Left | Direction::Right => x.dragged(d.at, dx),
                Direction::Up | Direction::Down => y.dragged(d.at, dy),
            };
            if std::mem::replace(last, to) == to {
                return;
            }
            grid.canvas().emit(PaneEvent::Dragged {
                block: d.block.clone(),
                side: d.side,
                to,
            });
        });
        self.add_controller(drag);
    }
}

impl Pane {
    fn new(canvas: Rc<Canvas>, block: &BlockId) -> Self {
        let view = TerminalView::new(Rc::clone(&canvas));
        view.set_block(Some(block.clone()));
        let notice = notice();
        let holder = gtk::Overlay::builder()
            .child(&view)
            .overflow(gtk::Overflow::Hidden)
            .build();
        holder.add_overlay(&notice);
        let chip = Chip::new(canvas, &view);
        holder.add_overlay(chip.widget());
        Self {
            view,
            holder,
            notice,
            chip,
        }
    }
}

/// A line of text for the middle of a pane, hidden.
pub fn notice() -> gtk::Label {
    gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .margin_start(24)
        .margin_end(24)
        .visible(false)
        .css_classes(["title-4", "dim-label"])
        .build()
}

fn place(widget: &impl IsA<gtk::Widget>, x: i32, y: i32, width: i32, height: i32) {
    // GTK wants a widget measured before it is given its size.
    let _ = widget.measure(gtk::Orientation::Horizontal, -1);
    let to = gsk::Transform::new().translate(&graphene::Point::new(x as f32, y as f32));
    widget.allocate(width, height, -1, Some(to));
}

glib::wrapper! {
    /// The space the panes of every tab are in. It asks for room for a
    /// terminal, follows the screen's scale factor, and says when the room
    /// changes.
    pub struct Area(ObjectSubclass<imp::Area>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Area {
    pub fn new(canvas: Rc<Canvas>, child: &impl IsA<gtk::Widget>) -> Self {
        let area: Self = glib::Object::new();
        let _ = area.imp().canvas.set(canvas);
        child.set_parent(&area);
        area
    }

    fn canvas(&self) -> &Rc<Canvas> {
        self.imp().canvas.get().expect("made with Area::new")
    }

    /// The scale factor of the screen the widget is on: fractional where
    /// the compositor scales so.
    fn surface_scale(&self) -> f64 {
        self.native()
            .and_then(|n| n.surface())
            .map(|s| s.scale())
            .filter(|s| *s > 0.0)
            .unwrap_or_else(|| f64::from(self.scale_factor().max(1)))
    }

    /// Follows the scale factor and the size. The window hears about them
    /// from the main loop, as this is while GTK lays out or draws.
    fn update(&self) {
        let scaled = self.canvas().set_scale(self.surface_scale());
        let size = (self.width(), self.height());
        if self.imp().size.replace(size) != size || scaled {
            let canvas = Rc::clone(self.canvas());
            glib::idle_add_local_once(move || canvas.emit(PaneEvent::Room));
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PaneGrid {
        pub canvas: OnceCell<Rc<Canvas>>,
        pub window: RefCell<Option<Window>>,
        pub panes: RefCell<Vec<Pane>>,
        pub(super) handles: RefCell<Vec<Handle>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PaneGrid {
        const NAME: &'static str = "BaudPaneGrid";
        type Type = super::PaneGrid;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for PaneGrid {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_hexpand(true);
            obj.set_vexpand(true);
            obj.set_overflow(gtk::Overflow::Hidden);
        }

        fn dispose(&self) {
            for p in self.panes.take() {
                p.view.set_block(None);
                p.holder.unparent();
            }
            for h in self.handles.take() {
                h.widget.unparent();
            }
        }
    }

    impl WidgetImpl for PaneGrid {
        /// The tab bar gives a tab's content the focus: the pane that has
        /// the window's gets it, not the first.
        fn grab_focus(&self) -> bool {
            let focused = self.window.borrow().as_ref().map(|w| w.focused.clone());
            focused
                .and_then(|b| self.obj().view(&b))
                .is_some_and(|v| v.grab_focus())
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().allocate_children();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            if self.panes.borrow().len() > 1 {
                // What the panes leave uncovered are the lines.
                snapshot.append_color(&obj.canvas().line(), &bounds(&*obj));
            }
            self.parent_snapshot(snapshot);
        }
    }

    #[derive(Default)]
    pub struct Area {
        pub canvas: OnceCell<Rc<Canvas>>,
        pub size: Cell<(i32, i32)>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Area {
        const NAME: &'static str = "BaudArea";
        type Type = super::Area;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Area {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Area {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let obj = self.obj();
            let cell = obj.canvas().cell();
            let (cells, cell) = match orientation {
                gtk::Orientation::Horizontal => (NATURAL.0, cell.0),
                _ => (NATURAL.1, cell.1),
            };
            let of = |cells: u16| (cell * f64::from(cells)).ceil() as i32 + 2 * PADDING;
            let min = obj
                .first_child()
                .map_or(0, |c| c.measure(orientation, -1).0);
            (of(1).max(min), of(cells).max(min), -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            let obj = self.obj();
            if let Some(child) = obj.first_child() {
                child.allocate(width, height, baseline, None);
            }
            obj.update();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            obj.update();
            snapshot.append_color(&obj.canvas().background(), &bounds(&*obj));
            self.parent_snapshot(snapshot);
        }

        fn realize(&self) {
            self.parent_realize();
            self.obj().update();
        }
    }

    fn bounds(widget: &impl IsA<gtk::Widget>) -> graphene::Rect {
        graphene::Rect::new(0.0, 0.0, widget.width() as f32, widget.height() as f32)
    }
}
