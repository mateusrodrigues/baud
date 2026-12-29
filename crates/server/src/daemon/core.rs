//! The main loop's state: the model and everything that changes with it.
//! See the [daemon docs](super) for who sends what here.

use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use baud_auth::scope::SessionUuid;
use baud_osc::clipboard::{self as osc52, ClipboardOp, Selections};
use baud_osc::cwd as osc7;
use baud_osc::resume::{ResumeRecord, ResumeTable};
use baud_osc::status::{self as osc7501, ProgressReport, StatusReport, StatusTable};
use baud_proto::ErrorCode;
use baud_proto::ErrorObject;
use baud_proto::methods::block as proto_block;
use baud_proto::methods::events as proto_events;
use baud_proto::methods::session as proto;
use baud_vt::OscTerminator;
use serde::Serialize;
use serde_json::Value;

use super::admin::{self, AdminCall};
use super::clipboard::{self, Recipient};
use super::conn::Cutoff;
use super::data::Tap;
use super::layout_events::Published;
use super::quic::Admin;
use super::{DaemonConfig, log};
use crate::events::{Event, EventBus, ExitInfo, Filter, PaneChange, Subscription};
use crate::model::{
    BlockId, CellRect, ClientId, DEFAULT_WINDOW_SIZE, Direction, Label, LayoutError, MIN_BLOCK,
    Model, ModelError, ObjectId, Orientation, Removed, ResolveError, Scope, SessionId, Size,
    SizeCause, SizePolicy, Window, WindowId,
};
use crate::network::Reach;
use crate::pane::{Pane, PaneConfig, PaneEvent, PaneInput, PaneReader};
use crate::persist::Store;
use crate::pty::{ExitStatus, PtyCommand, PtySize};
use crate::resume::engine::{Engine, Outcome};
use crate::resume::gates::Reason;
use crate::resume::key::Keys;
use crate::resume::{self, Token};

/// What the main loop is sent.
/// The client the model last saw act (see `Model::latest_active`), shared
/// with every connection: one that carries input while this names another
/// client sends [`Msg::Touch`], and stays quiet otherwise, so not every
/// keystroke goes through the main loop. The main loop writes it after
/// applying each action, so it never runs ahead of the model; a connection
/// that reads it just before it changes sends one touch too many, which
/// does no harm.
pub(super) type LatestActive = Arc<Mutex<Option<ClientId>>>;

pub(super) enum Msg {
    /// A control plane call that reads or changes the model.
    /// Refused if `cutoff` is set by the time the main loop gets to it.
    Call {
        call: Call,
        cutoff: Cutoff,
        reply: SyncSender<CallResult>,
    },
    /// A connection finished its handshake: register it as a client.
    Connect {
        label: Option<Label>,
        reply: SyncSender<Connected>,
    },
    /// A connection that switched to frames, and may be handed clipboard
    /// writes. Comes after the client's `Connect`, from the same thread.
    Frames {
        client: ClientId,
        recipient: Recipient,
    },
    /// A connection closed.
    Disconnect(ClientId),
    /// A connection reported its viewport (a viewport frame). Ignored, like
    /// `Call`, if `cutoff` is set by the time the main loop gets to it.
    Viewport {
        client: ClientId,
        size: Option<Size>,
        cause: SizeCause,
        cutoff: Cutoff,
    },
    /// A connection carried the person's input while [`LatestActive`]
    /// named another client: it is now the most recently active client, for
    /// the size policy. Ignored if `cutoff` is set by then.
    Touch { client: ClientId, cutoff: Cutoff },
    /// A connection asks for a running block's pane, to stream it or read
    /// its terminal. The target is resolved within `reach` (see
    /// [`Core::resolve_within`]).
    Lookup {
        target: String,
        reach: Reach,
        /// As for `Call`.
        cutoff: Cutoff,
        reply: SyncSender<Result<PaneAccess, ErrorObject>>,
    },
    /// A connection asks for an event subscription (`events.subscribe`).
    /// Its targets are resolved within `reach` and the bus subscription is
    /// made in the same step, so it misses no event after they resolved.
    /// Refused, like `Call`, if `cutoff` is set by then.
    Subscribe {
        params: proto_events::SubscribeParams,
        reach: Reach,
        cutoff: Cutoff,
        reply: SyncSender<Result<NewFeed, ErrorObject>>,
    },
    /// A pane reported something. `key` names the pane, not the block: a
    /// pane starts before its block exists.
    Pane { key: u64, report: PaneReport },
    /// The resume journal's key came after a wait: open the journal and
    /// restart the blocks restored from the last run.
    ResumeKey(Keys),
    /// The acceptor stopped: shut down.
    Shutdown,
}

/// Calls the main loop answers, with their typed params.
pub(super) enum Call {
    /// A call on the network listener: devices or the host key.
    Admin(AdminCall),
    SessionCreate(proto::SessionCreateParams),
    /// Lists the sessions `reach` reaches.
    SessionList(Reach),
    SessionClose(proto::SessionCloseParams),
    NewWindow(proto::NewWindowParams),
    NewSplit(proto::NewSplitParams),
    ResizeBlock(proto::ResizeBlockParams),
    MoveWindow(proto::MoveWindowParams),
    CloseBlock(proto::CloseBlockParams),
    /// Within `reach`, like `Attach`.
    SelectWindow(proto::SelectWindowParams, Reach),
    FocusBlock(proto::FocusBlockParams, Reach),
    SetSessionLabel(proto::SetLabelParams),
    SetWindowLabel(proto::SetWindowLabelParams),
    SetBlockLabel(proto_block::SetLabelParams),
    MarkViewed(proto_block::MarkViewedParams, Reach),
    /// Attaches `client` to the session the target names, within `reach`.
    Attach {
        client: ClientId,
        session: String,
        reach: Reach,
    },
    Detach(ClientId),
}

/// A running block's pane: what a connection needs to stream it, forward
/// input to it and read its terminal, without the main loop.
pub(super) struct PaneAccess {
    pub(super) block: BlockId,
    /// The block's session when it was looked up. No call moves a block to
    /// another session yet (the model can: `move_block`, `swap_blocks`); one
    /// that does must re-check, or end, subscriptions that per-session
    /// grants hold on it, since input is checked against this.
    pub(super) session: SessionId,
    pub(super) tap: Arc<Tap>,
    pub(super) input: PaneInput,
    pub(super) reader: PaneReader,
}

/// An event subscription the main loop made, for a connection to forward
/// (see `feed`).
pub(super) struct NewFeed {
    pub(super) subscription: Subscription,
    /// What the `session` param resolved to.
    pub(super) session: Option<SessionId>,
    /// What the `block` param resolved to.
    pub(super) block: Option<BlockId>,
    /// The session of a per-session grant, whose events alone may go out.
    pub(super) grant: Option<SessionId>,
}

/// A call's result as JSON, or the error to answer with.
pub(super) type CallResult = Result<Value, ErrorObject>;

/// What a pane's event sink forwards.
pub(super) enum PaneReport {
    Title(String),
    /// A valid OSC 7501 report, parsed on the pane thread.
    Status(StatusReport),
    /// A new shell prompt (OSC 133 A).
    Prompt,
    /// An OSC 9;4 progress report.
    Progress(ProgressReport),
    /// The working directory a shell reported with OSC 7, on this machine.
    /// Only when the server's config opts in.
    Cwd(PathBuf),
    /// An OSC 52 clipboard write, for the active client.
    Clipboard {
        selections: Selections,
        data: Vec<u8>,
    },
    /// An OSC 7577 report whose MAC and time passed, checked on the pane
    /// thread.
    Resume(Box<resume::Report>),
    Exited(ExitStatus),
}

/// The runtime's handle on a block: its pane and what the main loop
/// remembers about it.
pub(super) struct LivePane {
    pane: Pane,
    key: u64,
    /// Hands the pane's output to subscribed connections.
    tap: Arc<Tap>,
    /// The size the pane was last given, in cells.
    size: Size,
    title: Option<String>,
    /// The working directory last reported with OSC 7.
    cwd: Option<PathBuf>,
    /// Program status records (OSC 7501).
    status: StatusTable,
    /// Program resume records (OSC 7577), journaled when program resume
    /// is on.
    resume: ResumeTable,
}

/// The answer to [`Msg::Connect`].
pub(super) struct Connected {
    pub client: ClientId,
    pub latest: LatestActive,
    /// This run of the server, as `server.hello` names it.
    pub instance: Arc<str>,
}

pub(super) struct Core {
    model: Model<LivePane>,
    store: Store,
    bus: EventBus,
    /// The layouts, focus and labels subscribers were last told of.
    published: Published,
    /// For pane event sinks.
    tx: Sender<Msg>,
    command: PtyCommand,
    pane_config: PaneConfig,
    next_key: u64,
    /// Which block each live pane belongs to.
    blocks: HashMap<u64, BlockId>,
    /// Threads dropping closed panes.
    reapers: Vec<JoinHandle<()>>,
    /// The resume engine, when program resume is on.
    resume: Option<Engine>,
    /// This machine's name, when OSC 7 reports are on (see
    /// [`DaemonConfig::cwd_reports`]): a report naming another host is
    /// ignored.
    cwd_host: Option<Arc<str>>,
    /// Frames connections: they may be handed clipboard writes (OSC 52),
    /// and are told when the host key changes.
    recipients: HashMap<ClientId, Recipient>,
    /// The model's latest active client, for connections to read.
    latest: LatestActive,
    /// The network listener's devices and host key, if it is on.
    admin: Option<Admin>,
    /// This run of the server, as `server.hello` names it.
    instance: Arc<str>,
}

impl Core {
    pub(super) fn new(
        model: Model<LivePane>,
        store: Store,
        bus: EventBus,
        tx: Sender<Msg>,
        config: &DaemonConfig,
        resume: Option<Engine>,
        admin: Option<Admin>,
    ) -> Self {
        // Nobody has to be told of what was there at startup.
        let mut published = Published::default();
        published.update(&model);
        let mut core = Self {
            model,
            store,
            bus,
            published,
            tx,
            command: config.command.clone(),
            pane_config: config.pane,
            next_key: 0,
            blocks: HashMap::new(),
            reapers: Vec::new(),
            resume,
            cwd_host: config.cwd_reports.then(|| Arc::from(host_name())),
            recipients: HashMap::new(),
            latest: LatestActive::default(),
            admin,
            instance: uuid::Uuid::now_v7().to_string().into(),
        };
        // A fixed policy may resize restored windows; save that.
        core.model.set_default_size_policy(config.size_policy);
        core.commit(Vec::new());
        core
    }

    /// Handles one message. Breaks on shutdown.
    pub(super) fn handle(&mut self, msg: Msg) -> ControlFlow<()> {
        match msg {
            Msg::Call {
                call,
                cutoff,
                reply,
            } => {
                let result = if cutoff.is_cut() {
                    Err(cut_off())
                } else {
                    self.call(call)
                };
                let _ = reply.send(result);
            }
            Msg::Connect { label, reply } => {
                let client = self.model.connect_client(label);
                self.commit(vec![Event::ClientConnected { client }]);
                let _ = reply.send(Connected {
                    client,
                    latest: Arc::clone(&self.latest),
                    instance: Arc::clone(&self.instance),
                });
            }
            Msg::Frames { client, recipient } => {
                self.recipients.insert(client, recipient);
            }
            Msg::Disconnect(client) => self.disconnect(client),
            Msg::Viewport {
                client,
                size,
                cause,
                cutoff,
            } => {
                // A revoked or rescoped device's viewport, sent before the
                // cut, must not resize windows after the admin call answered.
                if !cutoff.is_cut() && self.model.set_client_size(client, size, cause).is_ok() {
                    self.publish_latest();
                    self.commit_resized();
                }
            }
            Msg::Touch { client, cutoff } => {
                if !cutoff.is_cut() && self.model.touch_client(client).is_ok() {
                    self.publish_latest();
                    self.commit_resized();
                }
            }
            Msg::Lookup {
                target,
                reach,
                cutoff,
                reply,
            } => {
                let result = if cutoff.is_cut() {
                    Err(cut_off())
                } else {
                    self.lookup(&target, reach)
                };
                let _ = reply.send(result);
            }
            Msg::Subscribe {
                params,
                reach,
                cutoff,
                reply,
            } => {
                let result = if cutoff.is_cut() {
                    Err(cut_off())
                } else {
                    self.subscribe(params, reach)
                };
                let _ = reply.send(result);
            }
            Msg::Pane { key, report } => self.pane_report(key, report),
            Msg::ResumeKey(keys) => {
                if let Some(engine) = &mut self.resume {
                    for note in engine.unlock(keys) {
                        log(format_args!("{note}"));
                    }
                    self.restart_restored();
                }
            }
            Msg::Shutdown => return ControlFlow::Break(()),
        }
        ControlFlow::Continue(())
    }

    /// While program resume waits for the journal key, starts the thread
    /// that asks for it and sends it here as [`Msg::ResumeKey`].
    pub(super) fn watch_resume_key(&mut self, tx: &Sender<Msg>) -> std::io::Result<()> {
        match &mut self.resume {
            Some(engine) => {
                let tx = tx.clone();
                engine.watch_key(move |keys| tx.send(Msg::ResumeKey(keys)).is_ok())
            }
            None => Ok(()),
        }
    }

    /// Gives every block restored from a previous run a program, when
    /// program resume is on: its resumed program if its chosen record
    /// passes the gates, else the default command (in the record's folder,
    /// if it still is the user's). Each record is marked as tried, durably,
    /// before its program starts; afterwards the journal keeps only the
    /// new panes' records, so no loaded record is ever tried again.
    ///
    /// While the engine waits for the journal key, restored blocks stay
    /// not running: this runs again when the key comes.
    pub(super) fn restart_restored(&mut self) {
        if self.resume.as_ref().is_some_and(Engine::is_waiting) {
            return;
        }
        let Some(mut engine) = self.resume.take() else {
            return;
        };
        let areas: Vec<(BlockId, CellRect)> = self
            .model
            .windows_in(Scope::Server)
            .into_iter()
            .flat_map(|w| self.model.window(w).expect("listed").cells())
            .filter(|(b, _)| self.model.block(*b).is_some_and(|b| b.terminal().is_none()))
            .collect();
        let mut events = Vec::new();
        for (block, area) in areas {
            let size = Size::new(area.cols, area.rows);
            let (live, resumed, reason) = match engine.outcome(block) {
                Outcome::Resume { owner, plan } => {
                    if let Err(e) = engine.mark_attempted(block, owner) {
                        log(format_args!(
                            "{block}: cannot journal the resume attempt: {e}"
                        ));
                        let live = self.spawn_fresh(block, Some(&plan.cwd), size);
                        (live, false, Some(Reason::JournalFailed))
                    } else {
                        let cmd = resume::run::command(&plan, engine.shell());
                        match self.spawn(&cmd, size) {
                            Ok(live) => (Some(live), true, None),
                            Err(e) => {
                                log(format_args!("{block}: cannot resume: {}", e.message));
                                let live = self.spawn_fresh(block, Some(&plan.cwd), size);
                                (live, false, Some(Reason::StartFailed))
                            }
                        }
                    }
                }
                Outcome::Fresh { cwd, reason } => {
                    (self.spawn_fresh(block, cwd.as_deref(), size), false, reason)
                }
            };
            match (resumed, reason) {
                (true, _) => log(format_args!("{block}: resumed its program")),
                (false, Some(r)) => log(format_args!("{block}: not resumed ({r})")),
                (false, None) => {}
            }
            let Some(live) = live else { continue };
            self.adopt(block, live);
            let window = self.model.block(block).expect("exists").window();
            events.push(Event::BlockRestarted {
                session: self.session_of(block),
                window,
                block,
                resumed,
                reason: reason.map(Reason::as_str),
            });
        }
        self.resume = Some(engine);
        self.compact_resume();
        self.commit(events);
    }

    /// Starts the default command for a restored block, in `cwd` if given
    /// and it can, else where new blocks start. `None` if it can't start.
    fn spawn_fresh(
        &mut self,
        block: BlockId,
        cwd: Option<&std::path::Path>,
        size: Size,
    ) -> Option<LivePane> {
        if let Some(cwd) = cwd {
            let mut cmd = self.command.clone();
            cmd.cwd(cwd);
            if let Ok(live) = self.spawn(&cmd, size) {
                return Some(live);
            }
        }
        let cmd = self.command.clone();
        match self.spawn(&cmd, size) {
            Ok(live) => Some(live),
            Err(e) => {
                log(format_args!(
                    "{block}: cannot start a program: {}",
                    e.message
                ));
                None
            }
        }
    }

    /// Rewrites the resume journal with only the live panes' records.
    fn compact_resume(&mut self) {
        let Some(engine) = &mut self.resume else {
            return;
        };
        let model = &self.model;
        let records: Vec<(BlockId, &ResumeRecord)> = model
            .blocks_in(Scope::Server)
            .into_iter()
            .filter_map(|b| Some((b, model.block(b)?.terminal()?)))
            .flat_map(|(b, live)| live.resume.iter().map(move |r| (b, r)))
            .collect();
        if let Err(e) = engine.rewrite(records) {
            log(format_args!("cannot rewrite the resume journal: {e}"));
        }
    }

    /// Stops every program and records the model a last time. The blocks
    /// stay in the model, so they come back (not running) after a restart.
    pub(super) fn shutdown(mut self) {
        let mut panes = Vec::new();
        for block in self.model.blocks_in(Scope::Server) {
            if let Ok(Some(live)) = self.model.take_terminal(block) {
                panes.push(live);
            }
        }
        self.reap(panes);
        for reaper in self.reapers.drain(..) {
            let _ = reaper.join();
        }
        self.record();
    }

    fn call(&mut self, call: Call) -> CallResult {
        match call {
            Call::Admin(call) => admin::call(self.admin.as_ref(), call, &self.recipients),
            Call::SessionCreate(p) => self.session_create(p),
            Call::SessionList(reach) => json(&self.session_list(reach)),
            Call::SessionClose(p) => {
                let session = self
                    .model
                    .resolve_session(&p.session)
                    .map_err(resolve_error)?;
                let removed = self.model.close_session(session).map_err(model_error)?;
                self.closed(session, removed)
            }
            Call::NewWindow(p) => self.new_window(p),
            Call::NewSplit(p) => self.new_split(p),
            Call::ResizeBlock(p) => {
                let block = self.resolve_block(&p.block)?;
                let side = direction(p.direction);
                let ratio = match (p.delta, p.to) {
                    (Some(delta), None) => self.model.resize(block, side, delta),
                    (None, Some(to)) => self.model.place_divider(block, side, to),
                    _ => return Err(invalid_params("give delta or to, one of them")),
                }
                .map_err(model_error)?;
                self.commit(Vec::new());
                json(&proto::ResizeBlockResult { ratio })
            }
            Call::CloseBlock(p) => {
                let block = self.resolve_block(&p.block)?;
                let session = self.session_of(block);
                let removed = self.model.close_block(block).map_err(model_error)?;
                self.closed(session, removed)
            }
            Call::MoveWindow(p) => {
                let window = self.resolve_window_within(&p.window, Reach::All)?;
                let to = p.to.checked_sub(1).ok_or_else(|| {
                    ErrorObject::new(ErrorCode::InvalidParams, "`to` counts from 1")
                })?;
                self.model
                    .move_window(window, usize::try_from(to).unwrap_or(usize::MAX))
                    .map_err(model_error)?;
                self.commit(Vec::new());
                let session = self.model.window(window).expect("resolved").session();
                let windows = self.model.session(session).expect("exists").windows();
                json(&proto::MoveWindowResult {
                    session: session.to_string(),
                    windows: windows.iter().map(ToString::to_string).collect(),
                })
            }
            Call::SelectWindow(p, reach) => {
                let window = self.resolve_window_within(&p.window, reach)?;
                self.model.select_window(window).map_err(model_error)?;
                self.commit(Vec::new());
                let session = self.model.window(window).expect("resolved").session();
                json(&proto::SelectWindowResult {
                    session: session.to_string(),
                    window: window.to_string(),
                })
            }
            Call::FocusBlock(p, reach) => {
                let block = self.resolve_within(&p.block, reach)?;
                self.model.focus(block).map_err(model_error)?;
                self.commit(Vec::new());
                let window = self.model.block(block).expect("resolved").window();
                json(&proto::FocusBlockResult {
                    session: self.session_of(block).to_string(),
                    window: window.to_string(),
                    block: block.to_string(),
                })
            }
            Call::SetSessionLabel(p) => {
                let session = self
                    .model
                    .resolve_session(&p.session)
                    .map_err(resolve_error)?;
                self.set_label(session, p.label)?;
                json(&proto::SetLabelResult {
                    session: session.to_string(),
                })
            }
            Call::SetWindowLabel(p) => {
                let window = self.resolve_window_within(&p.window, Reach::All)?;
                self.set_label(window, p.label)?;
                json(&proto::SetWindowLabelResult {
                    window: window.to_string(),
                })
            }
            Call::SetBlockLabel(p) => {
                let block = self.resolve_block(&p.block)?;
                self.set_label(block, p.label)?;
                json(&proto_block::SetLabelResult {
                    block: block.to_string(),
                })
            }
            Call::MarkViewed(p, reach) => {
                let block = self.resolve_within(&p.block, reach)?;
                self.status_changed(block, StatusTable::viewed);
                json(&proto_block::MarkViewedResult {
                    block: block.to_string(),
                })
            }
            Call::Attach {
                client,
                session,
                reach,
            } => self.attach(client, &session, reach),
            Call::Detach(client) => {
                let old = self.model.detach(client).map_err(model_error)?;
                let events = old
                    .map(|session| Event::ClientDetached { client, session })
                    .into_iter()
                    .collect();
                self.commit(events);
                json(&proto::DetachResult {
                    session: old.map(|s| s.to_string()),
                })
            }
        }
    }

    /// Attaches `client` to a session: its viewport counts towards the
    /// session's size from now on, and attaching is activity, so under the
    /// default policy its viewport sets the size now.
    fn attach(&mut self, client: ClientId, target: &str, reach: Reach) -> CallResult {
        let session = match reach {
            Reach::All => self.model.resolve_session(target).map_err(resolve_error)?,
            Reach::Session(id) => {
                let own = session_id(id);
                match self.model.resolve_session_among(target, own) {
                    Ok(s) if s == own => s,
                    _ => {
                        return Err(ErrorObject::new(
                            ErrorCode::PermissionDenied,
                            format!(
                                "{target:?} names no session this device's session grant reaches"
                            ),
                        ));
                    }
                }
            }
        };
        let old = self.model.client(client).and_then(|c| c.attached());
        self.model.attach(client, session).map_err(model_error)?;
        self.publish_latest();
        let mut events = Vec::new();
        if old != Some(session) {
            if let Some(old) = old {
                events.push(Event::ClientDetached {
                    client,
                    session: old,
                });
            }
            events.push(Event::ClientAttached { client, session });
        }
        self.commit(events);
        let session = self.model.session(session).expect("attached");
        json(&proto::AttachResult {
            session: self.session_info(session),
            event_seq: self.bus.last_seq(),
        })
    }

    fn session_create(&mut self, p: proto::SessionCreateParams) -> CallResult {
        let label = label(p.label)?;
        let cmd = self.command_for(p.command)?;
        // What create_session will give the window, which its only block
        // fills.
        // Laid out at least MIN_BLOCK, however small the window.
        let size = match self.model.default_size_policy() {
            SizePolicy::Fixed(size) => size,
            _ => DEFAULT_WINDOW_SIZE,
        }
        .capped()
        .max(MIN_BLOCK);
        let live = self.spawn(&cmd, size)?;
        let new = self.model.create_session(label);
        self.adopt(new.block, live);
        self.commit(Event::session_created(new).into());
        json(&proto::SessionCreateResult {
            session: new.session.to_string(),
            window: new.window.to_string(),
            block: new.block.to_string(),
        })
    }

    fn new_window(&mut self, p: proto::NewWindowParams) -> CallResult {
        let session = self
            .model
            .resolve_session(&p.session)
            .map_err(resolve_error)?;
        let label = label(p.label)?;
        let cmd = self.command_for(p.command)?;
        // A new window takes its session's size.
        let active = self
            .model
            .session(session)
            .expect("resolved")
            .active_window();
        let size = self
            .model
            .window(active)
            .expect("exists")
            .size()
            .max(MIN_BLOCK);
        let live = self.spawn(&cmd, size)?;
        let new = match self.model.create_window(session, label) {
            Ok(new) => new,
            Err(e) => {
                self.reap(vec![live]);
                return Err(model_error(e));
            }
        };
        self.adopt(new.block, live);
        self.commit(Event::window_created(session, new).into());
        json(&proto::NewWindowResult {
            window: new.window.to_string(),
            block: new.block.to_string(),
        })
    }

    fn new_split(&mut self, p: proto::NewSplitParams) -> CallResult {
        let target = self.resolve_block(&p.block)?;
        let dir = direction(p.direction);
        let label = label(p.label)?;
        let cmd = self.command_for(p.command)?;
        // Split a copy first: that checks for room and gives the new block's
        // size before its program starts.
        let window = self.model.block(target).expect("resolved").window();
        let w = self.model.window(window).expect("exists");
        let mut layout = w.layout().clone();
        let probe = BlockId::new();
        layout
            .split(target, dir, probe, Some(w.size()))
            .map_err(layout_error)?;
        let area = layout
            .cells(w.size())
            .into_iter()
            .find(|&(b, _)| b == probe)
            .map(|(_, area)| area)
            .expect("the split block is in the layout");
        let live = self.spawn(&cmd, Size::new(area.cols, area.rows))?;
        let block = match self.model.split(target, dir, label) {
            Ok(block) => block,
            Err(e) => {
                self.reap(vec![live]);
                return Err(model_error(e));
            }
        };
        self.adopt(block, live);
        let session = self.session_of(block);
        self.commit(vec![Event::BlockCreated {
            session,
            window,
            block,
        }]);
        json(&proto::NewSplitResult {
            block: block.to_string(),
        })
    }

    /// Sets or clears an object's label.
    fn set_label(
        &mut self,
        object: impl Into<ObjectId>,
        text: Option<String>,
    ) -> Result<(), ErrorObject> {
        let label = label(text)?;
        self.model.set_label(object, label).map_err(model_error)?;
        self.commit(Vec::new());
        Ok(())
    }

    fn session_list(&self, reach: Reach) -> proto::SessionListResult {
        let sessions = self
            .model
            .sessions()
            .filter(|s| match reach {
                Reach::All => true,
                Reach::Session(id) => s.id() == session_id(id),
            })
            .map(|s| self.session_info(s))
            .collect();
        proto::SessionListResult {
            sessions,
            event_seq: self.bus.last_seq(),
        }
    }

    /// A session as `session.list` and `session.attach` describe it.
    fn session_info(&self, s: &crate::model::Session) -> proto::SessionInfo {
        proto::SessionInfo {
            id: s.id().to_string(),
            label: label_text(s.label()),
            active_window: s.active_window().to_string(),
            windows: s
                .windows()
                .iter()
                .map(|&w| self.window_info(self.model.window(w).expect("listed windows exist")))
                .collect(),
        }
    }

    fn window_info(&self, w: &Window) -> proto::WindowInfo {
        proto::WindowInfo {
            id: w.id().to_string(),
            label: label_text(w.label()),
            size: cell_size(w.size()),
            effective_size: cell_size(w.effective_size()),
            focused: w.focused().to_string(),
            blocks: w
                .cells()
                .into_iter()
                .map(|(b, area)| {
                    let block = self.model.block(b).expect("laid out blocks exist");
                    let live = block.terminal();
                    proto::BlockInfo {
                        id: b.to_string(),
                        label: label_text(block.label()),
                        area: cell_area(area),
                        running: live.is_some(),
                        title: live.and_then(|l| l.title.clone()),
                        cwd: live
                            .and_then(|l| l.cwd.as_ref())
                            .map(|c| c.to_string_lossy().into_owned()),
                        status: live.and_then(|l| block_status(&l.status)),
                    }
                })
                .collect(),
        }
    }

    /// Finishes a close: events, stopping the removed blocks' programs, and
    /// the answer listing what went.
    fn closed(&mut self, session: SessionId, removed: Removed<LivePane>) -> CallResult {
        let events = Event::closed(session, &removed);
        let result = proto::Closed {
            blocks: removed.blocks.iter().map(|b| b.id().to_string()).collect(),
            windows: removed.windows.iter().map(ToString::to_string).collect(),
            sessions: removed.sessions.iter().map(ToString::to_string).collect(),
        };
        self.drop_blocks(removed);
        self.commit(events);
        json(&result)
    }

    fn lookup(&self, target: &str, reach: Reach) -> Result<PaneAccess, ErrorObject> {
        let block = self.resolve_within(target, reach)?;
        let live = self
            .model
            .block(block)
            .and_then(|b| b.terminal())
            .ok_or_else(|| not_running(block))?;
        Ok(PaneAccess {
            block,
            session: self.session_of(block),
            tap: Arc::clone(&live.tap),
            input: live.pane.input(),
            reader: live.pane.reader(),
        })
    }

    /// Resolves `events.subscribe`'s targets within `reach` and subscribes
    /// to the bus with the filter they make.
    fn subscribe(
        &self,
        p: proto_events::SubscribeParams,
        reach: Reach,
    ) -> Result<NewFeed, ErrorObject> {
        if p.session.is_some() && p.block.is_some() {
            return Err(invalid_params("give session or block, not both"));
        }
        let mut filter = Filter::all();
        if let Some(kinds) = &p.kinds {
            if kinds.is_empty() {
                return Err(invalid_params(
                    "kinds is empty: leave it out for every kind",
                ));
            }
            for (i, kind) in kinds.iter().enumerate() {
                if kinds[..i].contains(kind) {
                    return Err(invalid_params(format!(
                        "kinds lists {} twice",
                        kind.as_str()
                    )));
                }
                filter = filter.kind(super::feed::bus_kind(*kind));
            }
        }
        let grant = match reach {
            Reach::All => None,
            Reach::Session(id) => Some(session_id(id)),
        };
        let session = p
            .session
            .map(|t| self.resolve_session_within(&t, reach))
            .transpose()?;
        let block = p
            .block
            .map(|t| self.resolve_within(&t, reach))
            .transpose()?;
        filter = match (session, block, grant) {
            (Some(s), _, _) => filter.object(s),
            (_, Some(b), _) => filter.object(b),
            (None, None, Some(g)) => filter.object(g),
            (None, None, None) => filter,
        };
        Ok(NewFeed {
            subscription: self.bus.subscribe(filter),
            session,
            block,
            grant,
        })
    }

    fn disconnect(&mut self, client: ClientId) {
        self.recipients.remove(&client);
        // Its pairing goes with it.
        if let Some(admin) = &self.admin {
            admin.pairing.cancel(client);
        }
        let Ok(c) = self.model.disconnect_client(client) else {
            return;
        };
        let mut events = Vec::new();
        if let Some(session) = c.attached() {
            events.push(Event::ClientDetached { client, session });
        }
        events.push(Event::ClientDisconnected { client });
        self.commit(events);
    }

    fn pane_report(&mut self, key: u64, report: PaneReport) {
        // A pane whose block is gone (closed, or never made because the call
        // failed) has nothing left to report to.
        let Some(&block) = self.blocks.get(&key) else {
            return;
        };
        match report {
            PaneReport::Title(title) => {
                let Some(live) = self.model.terminal_mut(block) else {
                    return;
                };
                if live.title.as_ref() == Some(&title) {
                    return;
                }
                live.title = Some(title.clone());
                if let Some(e) = Event::pane(&self.model, block, PaneChange::Title(title)) {
                    self.bus.publish(e);
                }
            }
            PaneReport::Status(report) => {
                self.status_changed(block, |t| t.apply(report));
            }
            PaneReport::Prompt => {
                self.status_changed(block, StatusTable::prompt);
            }
            PaneReport::Progress(p) => {
                self.status_changed(block, |t| t.apply_progress(p));
            }
            PaneReport::Cwd(cwd) => {
                let Some(live) = self.model.terminal_mut(block) else {
                    return;
                };
                if live.cwd.as_ref() == Some(&cwd) {
                    return;
                }
                live.cwd = Some(cwd.clone());
                if let Some(e) = Event::pane(&self.model, block, PaneChange::Cwd(cwd)) {
                    self.bus.publish(e);
                }
            }
            PaneReport::Clipboard { selections, data } => {
                let session = self.session_of(block);
                let reaches = |reach| match reach {
                    Reach::All => true,
                    Reach::Session(id) => session_id(id) == session,
                };
                let Some(to) = clipboard::active(&self.recipients, reaches) else {
                    return;
                };
                if let Some(frame) = clipboard::notification(block, selections, &data) {
                    to.outbox.set_clipboard(frame);
                }
            }
            PaneReport::Resume(report) => self.resume_changed(block, *report),
            PaneReport::Exited(status) => {
                let exit = PaneChange::Exited(ExitInfo::from(status));
                let Some(exited) = Event::pane(&self.model, block, exit) else {
                    return;
                };
                // The program is done: close its block.
                let session = self.session_of(block);
                let Ok(removed) = self.model.close_block(block) else {
                    return;
                };
                let mut events = vec![exited];
                events.extend(Event::closed(session, &removed));
                self.drop_blocks(removed);
                self.commit(events);
            }
        }
    }

    /// Changes `block`'s status table with `f` and publishes what changed,
    /// if anything did. Status records live in memory only, so there is
    /// nothing to record.
    fn status_changed(
        &mut self,
        block: BlockId,
        f: impl FnOnce(&mut StatusTable) -> Vec<osc7501::StatusChange>,
    ) {
        let Some(live) = self.model.terminal_mut(block) else {
            return;
        };
        let changes = f(&mut live.status);
        if changes.is_empty() {
            return;
        }
        let state = live.status.rolled_up();
        if let Some(e) = Event::pane(&self.model, block, PaneChange::Status { changes, state }) {
            self.bus.publish(e);
        }
    }

    /// Applies an OSC 7577 report to `block`'s resume table and publishes
    /// what changed, if anything did.
    fn resume_changed(&mut self, block: BlockId, report: resume::Report) {
        let Some(live) = self.model.terminal_mut(block) else {
            return;
        };
        let pid = live.pane.pid();
        let changes = resume::apply(&mut live.resume, report, pid, resume::server_uid());
        if changes.is_empty() {
            return;
        }
        // Durable before anyone hears of it.
        if let Some(engine) = &mut self.resume {
            if let Err(e) = engine.changed(block, &changes) {
                log(format_args!("cannot journal {block}'s resume records: {e}"));
            }
            if engine.wants_compacting() {
                self.compact_resume();
            }
        }
        let changes = changes.iter().map(Into::into).collect();
        if let Some(e) = Event::pane(&self.model, block, PaneChange::Resume(changes)) {
            self.bus.publish(e);
        }
    }

    /// After a change that can only have resized windows (a client's
    /// viewport or activity): like [`commit`](Self::commit) if some window
    /// did resize, else nothing, so activity that changes nothing costs no
    /// write.
    /// Updates [`LatestActive`] after the model's latest active client may
    /// have changed. Only this thread writes it, in the model's order.
    fn publish_latest(&self) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = self.model.latest_active();
    }

    fn commit_resized(&mut self) {
        let resized = self.model.take_resized();
        if !resized.is_empty() {
            self.commit_with(Vec::new(), &resized);
        }
    }

    /// After every change: make it durable, publish its events, any window
    /// resizes and what they did to layouts, focus and labels, then give
    /// every pane its block's size.
    fn commit(&mut self, events: Vec<Event>) {
        let resized = self.model.take_resized();
        self.commit_with(events, &resized);
    }

    fn commit_with(&mut self, events: Vec<Event>, resized: &[WindowId]) {
        self.record();
        for e in events
            .into_iter()
            .chain(Event::windows_resized(&self.model, resized))
            .chain(self.published.update(&self.model))
        {
            self.bus.publish(e);
        }
        self.sync_sizes();
    }

    fn record(&mut self) {
        // Not durable, but the change stands: the store retries everything
        // since its last good record on the next change.
        if let Err(e) = self.store.record(&self.model) {
            log(format_args!("cannot save state: {e}"));
        }
    }

    /// Resizes each pane whose block's area no longer matches its size.
    /// Layout changes (splits, closes, dividers) and window resizes both end
    /// up here. Each pane's tap marks the resize in its subscribers'
    /// streams, at the offset the new size starts at.
    fn sync_sizes(&mut self) {
        let areas: Vec<(BlockId, CellRect)> = self
            .model
            .windows_in(Scope::Server)
            .into_iter()
            .flat_map(|w| self.model.window(w).expect("listed").cells())
            .collect();
        for (block, area) in areas {
            let size = Size::new(area.cols, area.rows);
            let Some(live) = self.model.terminal_mut(block) else {
                continue;
            };
            if live.size == size {
                continue;
            }
            let tap = Arc::clone(&live.tap);
            let cells = cell_size(size);
            let resized =
                live.pane
                    .resize_then(PtySize::new(size.cols, size.rows), move |offset| {
                        tap.resized(offset, cells);
                    });
            match resized {
                Ok(()) => live.size = size,
                Err(e) => log(format_args!("cannot resize {block}: {e}")),
            }
        }
    }

    /// Starts `cmd` at `size`. Its reports reach the main loop tagged with
    /// a fresh key, which [`adopt`](Self::adopt) ties to a block.
    fn spawn(&mut self, cmd: &PtyCommand, size: Size) -> Result<LivePane, ErrorObject> {
        let mut cmd = cmd.clone();
        cmd.size(PtySize::new(size.cols, size.rows));
        // A fresh OSC 7577 token for this PTY's first process; none when
        // the server runs as root, which turns program resume off.
        let token = resume::new_token();
        if let Some(token) = &token {
            cmd.env(resume::TOKEN_ENV, token.expose());
        }
        let key = self.next_key;
        self.next_key += 1;
        let tx = self.tx.clone();
        let cwd_host = self.cwd_host.clone();
        // A program that sets the same title over and over (every prompt,
        // say) shouldn't queue a message each time; nor a shell that reports
        // its folder at every prompt.
        let mut last_title = None;
        let mut last_cwd = None;
        let tap = Tap::with_size(cell_size(size));
        let output = {
            let tap = Arc::clone(&tap);
            move |bytes| tap.output(bytes)
        };
        let events = move |event: PaneEvent| {
            let Some(report) = report(&event, token.as_ref(), cwd_host.as_deref()) else {
                return;
            };
            if let PaneReport::Title(t) = &report {
                if last_title.as_ref() == Some(t) {
                    return;
                }
                last_title = Some(t.clone());
            }
            if let PaneReport::Cwd(c) = &report {
                if last_cwd.as_ref() == Some(c) {
                    return;
                }
                last_cwd = Some(c.clone());
            }
            // The main loop may be gone at shutdown; nothing to do then.
            let _ = tx.send(Msg::Pane { key, report });
        };
        let pane =
            Pane::spawn_with_output(&cmd, self.pane_config, events, output).map_err(|e| {
                ErrorObject::new(
                    ErrorCode::InternalError,
                    format!("cannot start the program: {e}"),
                )
            })?;
        Ok(LivePane {
            pane,
            key,
            tap,
            size,
            title: None,
            cwd: None,
            status: StatusTable::new(),
            resume: ResumeTable::new(),
        })
    }

    fn adopt(&mut self, block: BlockId, live: LivePane) {
        self.blocks.insert(live.key, block);
        self.model
            .set_terminal(block, live)
            .expect("the block was just made");
    }

    /// Stops the programs of removed blocks. Their resume records go: a
    /// block that closes (its program exited, or a person closed it) has
    /// nothing to resume.
    fn drop_blocks(&mut self, removed: Removed<LivePane>) {
        let panes: Vec<(BlockId, LivePane)> = removed
            .blocks
            .into_iter()
            .filter_map(|b| Some((b.id(), b.into_terminal()?)))
            .collect();
        if let Some(engine) = &mut self.resume {
            let had_records = panes
                .iter()
                .filter(|(_, live)| !live.resume.is_empty())
                .map(|(b, _)| *b);
            if let Err(e) = engine.dropped(had_records) {
                log(format_args!(
                    "cannot journal closed blocks' resume records: {e}"
                ));
            }
        }
        self.reap(panes.into_iter().map(|(_, live)| live).collect());
    }

    /// Drops panes on their own threads: dropping one kills its program,
    /// which can take a moment (see [`Pty`](crate::pty::Pty)'s drop).
    fn reap(&mut self, panes: Vec<LivePane>) {
        self.reapers.retain(|r| !r.is_finished());
        for live in panes {
            self.blocks.remove(&live.key);
            // Subscribers get the rest of the output and a closed frame;
            // whatever the program prints while it is killed isn't sent.
            live.tap.close();
            let reaper = thread::Builder::new()
                .name("baud-reap".into())
                .spawn(move || drop(live));
            match reaper {
                Ok(r) => self.reapers.push(r),
                // The closure, and the pane in it, was dropped right here.
                Err(e) => log(format_args!("cannot start a thread to stop a pane: {e}")),
            }
        }
    }

    fn command_for(&self, argv: Option<Vec<String>>) -> Result<PtyCommand, ErrorObject> {
        match argv.as_deref() {
            None => Ok(self.command.clone()),
            Some([]) => Err(invalid_params("command must name a program")),
            Some([program, args @ ..]) => {
                let mut cmd = PtyCommand::new(program);
                cmd.args(args);
                Ok(cmd)
            }
        }
    }

    fn resolve_block(&self, target: &str) -> Result<BlockId, ErrorObject> {
        self.model
            .resolve_block(target, Scope::Server)
            .map_err(resolve_error)
    }

    /// Resolves a block target for a call that may reach only `reach`.
    ///
    /// For a per-session grant the target is resolved among the session's
    /// blocks only (so a label, position or ID suffix counts within it), and
    /// the block found must be in the session (a full ID resolves anywhere,
    /// so this check is what stops one). Every failure but ambiguity, which
    /// can only list the session's own blocks, is the same
    /// `permission_denied`, whether the target names a block elsewhere or
    /// nothing at all: nothing outside the grant shows through.
    fn resolve_within(&self, target: &str, reach: Reach) -> Result<BlockId, ErrorObject> {
        let session = match reach {
            Reach::All => return self.resolve_block(target),
            Reach::Session(id) => session_id(id),
        };
        match self.model.resolve_block(target, Scope::Session(session)) {
            Ok(block) if self.session_of(block) == session => Ok(block),
            Err(e @ ResolveError::Ambiguous { .. }) => Err(resolve_error(e)),
            Ok(_) | Err(ResolveError::NotFound(_)) => Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!("{target:?} names no block this device's session grant reaches"),
            )),
        }
    }

    /// Resolves a window target for a call that may reach only `reach`:
    /// for a per-session grant, among its session's windows only, with the
    /// same refusals as [`resolve_within`](Self::resolve_within).
    fn resolve_window_within(&self, target: &str, reach: Reach) -> Result<WindowId, ErrorObject> {
        let session = match reach {
            Reach::All => {
                return self
                    .model
                    .resolve_window(target, Scope::Server)
                    .map_err(resolve_error);
            }
            Reach::Session(id) => session_id(id),
        };
        match self.model.resolve_window(target, Scope::Session(session)) {
            Ok(w) if self.model.window(w).is_some_and(|w| w.session() == session) => Ok(w),
            Err(e @ ResolveError::Ambiguous { .. }) => Err(resolve_error(e)),
            Ok(_) | Err(ResolveError::NotFound(_)) => Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!("{target:?} names no window this device's session grant reaches"),
            )),
        }
    }

    /// Resolves a session target for a call that may reach only `reach`:
    /// for a per-session grant, among its own session only, and every
    /// failure is the same `permission_denied` (see
    /// [`resolve_within`](Self::resolve_within)).
    fn resolve_session_within(&self, target: &str, reach: Reach) -> Result<SessionId, ErrorObject> {
        let own = match reach {
            Reach::All => {
                return self.model.resolve_session(target).map_err(resolve_error);
            }
            Reach::Session(id) => session_id(id),
        };
        match self.model.resolve_session_among(target, own) {
            Ok(session) if session == own => Ok(session),
            _ => Err(ErrorObject::new(
                ErrorCode::PermissionDenied,
                format!("{target:?} names no session this device's session grant reaches"),
            )),
        }
    }

    /// The session of an existing block.
    fn session_of(&self, block: BlockId) -> SessionId {
        let window = self.model.block(block).expect("exists").window();
        self.model.window(window).expect("exists").session()
    }
}

/// The report a pane event becomes, if the main loop cares about it. Runs
/// on the pane thread, so OSC 7501 and 7577 are parsed there and only
/// valid (for 7577, authenticated) reports reach the main loop; so are
/// OSC 7, 52 and 9;4. `token` is the PTY's OSC 7577 token; without one
/// every OSC 7577 sequence is ignored. `cwd_host` is this machine's name
/// when OSC 7 reports are on; without one they are ignored.
fn report(event: &PaneEvent, token: Option<&Token>, cwd_host: Option<&str>) -> Option<PaneReport> {
    match event {
        PaneEvent::Exited(status) => Some(PaneReport::Exited(*status)),
        PaneEvent::Osc { .. } => {
            let osc = event.as_osc()?;
            let number = osc.number()?;
            // OSC 133, 7, 52 and 9;4 cut short by another escape sequence
            // may be missing their end (a path, base64 data): not reports.
            let whole = osc.terminator != OscTerminator::Esc;
            match number {
                // OSC 0 sets the icon name and title, OSC 2 the title.
                0 | 2 => Some(PaneReport::Title(
                    String::from_utf8_lossy(osc.payload()).into_owned(),
                )),
                osc7501::OSC_NUMBER => {
                    let terminator = match osc.terminator {
                        OscTerminator::Bel => osc7501::Terminator::Bel,
                        OscTerminator::St => osc7501::Terminator::St,
                        // Cut short by another escape sequence: the spec's
                        // terminators are BEL and ST only.
                        OscTerminator::Esc => return None,
                    };
                    match osc7501::parse_osc(osc.data, terminator) {
                        Ok(osc7501::Message::Report(r)) => Some(PaneReport::Status(r)),
                        // The pane answered the query already, on its own
                        // thread (see `pane::OSC_7501_SUPPORT_REPLY`).
                        Ok(osc7501::Message::Query) | Err(_) => None,
                    }
                }
                // The spec reserves `OSC 7577 ; ?` and nothing answers it,
                // so there is no reply to send from the pane thread.
                resume::OSC_NUMBER => {
                    let report = resume::on_osc(token?, &osc)?;
                    Some(PaneReport::Resume(Box::new(report)))
                }
                // OSC 133 A: a new prompt, which ends idle, working and
                // blocked records.
                133 if whole => {
                    let p = osc.payload();
                    (p == b"A" || p.starts_with(b"A;")).then_some(PaneReport::Prompt)
                }
                osc7501::PROGRESS_OSC_NUMBER if whole => {
                    osc7501::parse_progress(osc.data).map(PaneReport::Progress)
                }
                osc7::OSC_NUMBER if whole => {
                    let host = cwd_host?;
                    let r = osc7::parse(osc.data)?;
                    r.is_local(host)
                        .then(|| PaneReport::Cwd(PathBuf::from(OsString::from_vec(r.path))))
                }
                // Reads are never answered: no program reads a client's
                // clipboard.
                osc52::OSC_NUMBER if whole => match osc52::parse(osc.data)? {
                    ClipboardOp::Write { selections, data } => {
                        Some(PaneReport::Clipboard { selections, data })
                    }
                    ClipboardOp::Read { .. } => None,
                },
                _ => None,
            }
        }
    }
}

/// This machine's name, as OSC 7 reports name it; empty if it has none.
pub(super) fn host_name() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

fn json<T: Serialize>(value: &T) -> CallResult {
    serde_json::to_value(value).map_err(|e| {
        ErrorObject::new(
            ErrorCode::InternalError,
            format!("cannot encode result: {e}"),
        )
    })
}

fn label(label: Option<String>) -> Result<Option<Label>, ErrorObject> {
    label
        .map(|l| Label::new(l.clone()).map_err(|e| invalid_params(format!("label {l:?}: {e}"))))
        .transpose()
}

fn direction(d: proto::Direction) -> Direction {
    match d {
        proto::Direction::Left => Direction::Left,
        proto::Direction::Right => Direction::Right,
        proto::Direction::Up => Direction::Up,
        proto::Direction::Down => Direction::Down,
    }
}

fn label_text(l: Option<&Label>) -> Option<String> {
    l.map(|l| l.as_str().to_owned())
}

/// A block's status table as `session.list` gives it, or `None` when it
/// has no records.
fn block_status(table: &StatusTable) -> Option<proto::BlockStatus> {
    Some(proto::BlockStatus {
        state: super::feed::status_state(table.rolled_up()?),
        records: table
            .iter()
            .map(|(id, r)| proto::StatusEntry {
                id: id.as_str().to_owned(),
                record: super::feed::status_record(r),
            })
            .collect(),
    })
}

pub(super) fn cell_size(s: Size) -> proto::CellSize {
    proto::CellSize {
        cols: s.cols,
        rows: s.rows,
    }
}

pub(super) fn cell_area(a: CellRect) -> proto::CellArea {
    proto::CellArea {
        col: a.col,
        row: a.row,
        cols: a.cols,
        rows: a.rows,
    }
}

/// The model's ID of the session a per-session grant names.
fn session_id(uuid: SessionUuid) -> SessionId {
    SessionId::from_uuid(uuid::Uuid::from_bytes(uuid.0))
}

/// The error for a block with no running program to stream or read.
/// The refusal for a call from a connection whose device was revoked or
/// rescoped after it sent the call. The connection is closing; this
/// reply most likely never arrives.
fn cut_off() -> ErrorObject {
    ErrorObject::new(
        ErrorCode::PermissionDenied,
        "this connection's device is no longer trusted with its scope",
    )
}

pub(super) fn not_running(block: BlockId) -> ErrorObject {
    invalid_params(format!("{block} has no running program"))
}

fn invalid_params(message: impl Into<String>) -> ErrorObject {
    ErrorObject::new(ErrorCode::InvalidParams, message)
}

fn resolve_error(e: ResolveError) -> ErrorObject {
    let code = match e {
        ResolveError::NotFound(_) => ErrorCode::NotFound,
        ResolveError::Ambiguous { .. } => ErrorCode::Ambiguous,
    };
    ErrorObject::new(code, e.to_string())
}

fn model_error(e: ModelError) -> ErrorObject {
    match e {
        ModelError::NotFound(_) => ErrorObject::new(ErrorCode::NotFound, e.to_string()),
        ModelError::Layout(e) => layout_error(e),
    }
}

/// A layout error as the control plane answers it: `no_space` and
/// `too_large` carry their fields as `data`.
fn layout_error(e: LayoutError) -> ErrorObject {
    let orientation = |o: Orientation| match o {
        Orientation::Horizontal => proto::Orientation::Horizontal,
        Orientation::Vertical => proto::Orientation::Vertical,
    };
    let message = e.to_string();
    let (code, data) = match e {
        LayoutError::NoSpace {
            block,
            orientation: o,
            have,
            need,
        } => (
            ErrorCode::NoSpace,
            serde_json::to_value(proto::NoSpaceData {
                block: block.to_string(),
                orientation: orientation(o),
                have,
                need,
            }),
        ),
        LayoutError::TooLarge {
            orientation: o,
            need,
        } => (
            ErrorCode::TooLarge,
            serde_json::to_value(proto::TooLargeData {
                orientation: orientation(o),
                need,
            }),
        ),
        _ => return ErrorObject::new(ErrorCode::InvalidParams, message),
    };
    let e = ErrorObject::new(code, message);
    match data {
        Ok(data) => e.with_data(data),
        Err(_) => e,
    }
}
