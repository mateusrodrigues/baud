//! A running client: an [`Engine`] on real connections.
//!
//! One thread owns the engine, terminals included (they can't move between
//! threads), and runs what the shell posts to it. A connection has a thread
//! reading its frames and one writing them, and each dial has its own, so
//! nothing the network does keeps the engine from answering the shell.
//!
//! What the shell posts goes ahead of frames from the server: a key isn't
//! encoded after a backlog of output is parsed. Frames wait in a queue of
//! bounded size. When it is full the reader stops reading, acks stop with
//! it, and the server sends less and then a snapshot, as its flow control
//! means it to.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use baud_proto::frame::Frame;
use baud_proto::methods::Method;
use baud_proto::methods::session::CellSize;
use baud_vt::{KeyEvent, MouseEvent, SelectBy, ViewPoint};

use crate::connection::DialError;
use crate::engine::{CallError, Engine, EngineConfig, Event, Input};
use crate::ids::BlockId;
use crate::link::{Dial, FrameSink, FrameSource, Link};
use crate::status::NotifyPolicy;

/// How many bytes of frames may wait for the engine.
const MAX_WAITING: usize = 1 << 20;

/// How long dropping a client waits for the server to say it has the keys
/// typed and the calls made just before, and for the last frames to go out.
const LAST_WRITE: Duration = Duration::from_millis(500);

type Command = Box<dyn FnOnce(&mut Engine) + Send>;

/// A client of one server. It connects by itself, and again whenever the
/// connection is lost, until dropped.
pub struct Client {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    /// Starts a client that connects with `dialer`. Every event goes to
    /// `events`, on the client's own thread: pass it on (to the app's main
    /// loop) and return, and don't wait for anything there.
    pub fn start(
        dialer: impl Dial + 'static,
        config: EngineConfig,
        events: impl FnMut(Event) + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let runner = Runner {
            shared: Arc::clone(&shared),
            dialer: Arc::new(dialer),
            events: Box::new(events),
            online: None,
        };
        let thread = spawn("baud-client", move || {
            runner.run(Engine::new(config));
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Runs `f` with the engine, on the client's thread, after what was
    /// posted before.
    pub fn post(&self, f: impl FnOnce(&mut Engine) + Send + 'static) {
        self.shared.lock().commands.push_back(Box::new(f));
        self.shared.work.notify_one();
    }

    /// Runs `f` with the engine and waits for what it returns: to read a
    /// pane's terminal, say. The wait is for one frame to be parsed at
    /// most. Don't call it from the event callback, which runs on the
    /// thread it would wait for.
    pub fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Engine) -> R + Send + 'static) -> R {
        assert_ne!(
            Some(thread::current().id()),
            self.thread_id(),
            "Client::with waits for the client's thread, so it can't run on it"
        );
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |e| {
            let _ = tx.send(f(e));
        });
        rx.recv().expect("the client's thread runs until dropped")
    }

    /// [`Engine::attach`].
    pub fn attach(&self, session: impl Into<String>) {
        let session = session.into();
        self.post(move |e| e.attach(session));
    }

    /// [`Engine::detach`].
    pub fn detach(&self) {
        self.post(Engine::detach);
    }

    /// [`Engine::watch`].
    pub fn watch(&self, block: BlockId) {
        self.post(move |e| e.watch(block));
    }

    /// [`Engine::unwatch`].
    pub fn unwatch(&self, block: BlockId) {
        self.post(move |e| e.unwatch(&block));
    }

    /// [`Engine::set_viewport`].
    pub fn set_viewport(&self, size: Option<CellSize>, user: bool) {
        self.post(move |e| e.set_viewport(size, user));
    }

    /// Types a key into a pane. If it is refused,
    /// [`Event::InputRefused`] says so.
    pub fn key(&self, block: BlockId, key: KeyEvent) {
        self.input(block, Input::Key(key));
    }

    /// Pastes into a pane, or [`Event::InputRefused`].
    pub fn paste(&self, block: BlockId, text: impl Into<String>) {
        self.input(block, Input::Paste(text.into()));
    }

    /// [`Engine::input`], or [`Event::InputRefused`]: not for a key let go,
    /// a modifier by itself or a step of a composition, which type nothing.
    pub fn input(&self, block: BlockId, input: Input) {
        self.post(move |e| {
            let typing = input.is_typing();
            if let Err(why) = e.input(&block, input)
                && typing
            {
                e.report_refused(block, why);
            }
        });
    }

    /// [`Engine::mouse`], for a shell that already knows who gets the
    /// event (from the pane's [`modes`](crate::engine::PaneView::modes)).
    pub fn mouse(&self, block: BlockId, event: MouseEvent) {
        self.post(move |e| {
            e.mouse(&block, &event);
        });
    }

    /// [`Engine::select`].
    pub fn select(&self, block: BlockId, at: ViewPoint, by: SelectBy, rectangular: bool) {
        self.post(move |e| e.select(&block, at, by, rectangular));
    }

    /// [`Engine::extend_selection`].
    pub fn extend_selection(&self, block: BlockId, to: ViewPoint) {
        self.post(move |e| e.extend_selection(&block, to));
    }

    /// [`Engine::extend_or_select`].
    pub fn extend_or_select(&self, block: BlockId, at: ViewPoint, rectangular: bool) {
        self.post(move |e| e.extend_or_select(&block, at, rectangular));
    }

    /// [`Engine::focus`].
    pub fn focus(&self, block: BlockId, focused: bool) {
        self.post(move |e| e.focus(&block, focused));
    }

    /// [`Engine::set_notify`].
    pub fn set_notify(&self, policy: Option<NotifyPolicy>) {
        self.post(move |e| e.set_notify(policy));
    }

    /// [`Engine::set_viewing`].
    pub fn set_viewing(&self, block: Option<BlockId>) {
        self.post(move |e| e.set_viewing(block));
    }

    /// [`Engine::retry_now`].
    pub fn retry_now(&self) {
        self.post(Engine::retry_now);
    }

    /// [`Engine::call`]. `answer` runs on the client's thread, under the
    /// same rules as the event callback.
    pub fn call<M: Method>(
        &self,
        params: M::Params,
        answer: impl FnOnce(Result<M::Result, CallError>) + Send + 'static,
    ) where
        M::Params: Send + 'static,
    {
        self.post(move |e| e.call::<M>(&params, answer));
    }

    fn thread_id(&self) -> Option<ThreadId> {
        self.thread.as_ref().map(|t| t.thread().id())
    }
}

impl Drop for Client {
    /// Ends the connection, once the server has what was typed and called
    /// before, or after half a second if it doesn't say so by then. No
    /// events come meanwhile.
    fn drop(&mut self) {
        self.shared.lock().closing = true;
        self.shared.work.notify_one();
        let own = self.thread_id() == Some(thread::current().id());
        if let Some(t) = self.thread.take()
            && !own
        {
            let _ = t.join();
        }
    }
}

/// What the threads share.
#[derive(Default)]
struct Shared {
    inbox: Mutex<Inbox>,
    /// The engine's thread waits here for work.
    work: Condvar,
    /// A connection's reader waits here for room.
    room: Condvar,
}

#[derive(Default)]
struct Inbox {
    commands: VecDeque<Command>,
    dialed: Option<Result<Link, DialError>>,
    /// Which connection `frames` and `ended` are about. A thread of an
    /// earlier one has nothing more to say.
    connection: u64,
    frames: VecDeque<Frame>,
    /// The bytes in `frames`.
    waiting: usize,
    /// Why the connection ended. Handled after its last frames.
    ended: Option<String>,
    /// The client was dropped: the engine's thread finishes up.
    closing: bool,
    /// The engine's thread is done, and takes nothing more.
    closed: bool,
}

/// Something for the engine's thread to do.
enum Work {
    Command(Command),
    Dialed(Result<Link, DialError>),
    Frame(Frame),
    Ended(String),
    /// A deadline passed.
    Tick,
    Close,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next thing to do, waiting for it until `deadline`. Once the
    /// client is dropped and its last commands are done, that is
    /// [`Work::Close`], or, with `finishing`, whatever else comes.
    fn next(&self, deadline: Option<Instant>, finishing: bool) -> Work {
        let mut inbox = self.lock();
        loop {
            if let Some(c) = inbox.commands.pop_front() {
                return Work::Command(c);
            }
            if inbox.closing && !finishing {
                return Work::Close;
            }
            if let Some(d) = inbox.dialed.take() {
                return Work::Dialed(d);
            }
            // A flood of output mustn't hold up the clock.
            let now = Instant::now();
            if deadline.is_some_and(|d| d <= now) {
                return Work::Tick;
            }
            if let Some(f) = inbox.frames.pop_front() {
                inbox.waiting -= f.wire_len();
                self.room.notify_all();
                return Work::Frame(f);
            }
            if let Some(why) = inbox.ended.take() {
                return Work::Ended(why);
            }
            inbox = match deadline {
                Some(d) => {
                    self.work
                        .wait_timeout(inbox, d - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.work.wait(inbox).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// Starts taking frames from a new connection, and none from the one
    /// before. Returns its number.
    fn turn_over(&self) -> u64 {
        let mut inbox = self.lock();
        inbox.connection += 1;
        inbox.frames.clear();
        inbox.waiting = 0;
        inbox.ended = None;
        self.room.notify_all();
        inbox.connection
    }

    /// Hands over a frame, waiting for room. False once connection `n` is
    /// over.
    fn frame(&self, n: u64, frame: Frame) -> bool {
        let mut inbox = self.lock();
        while inbox.connection == n && !inbox.closed && inbox.waiting >= MAX_WAITING {
            inbox = self.room.wait(inbox).unwrap_or_else(|e| e.into_inner());
        }
        if inbox.connection != n || inbox.closed {
            return false;
        }
        inbox.waiting += frame.wire_len();
        inbox.frames.push_back(frame);
        self.work.notify_one();
        true
    }

    fn ended(&self, n: u64, why: String) {
        let mut inbox = self.lock();
        if inbox.connection == n && inbox.ended.is_none() {
            inbox.ended = Some(why);
            self.work.notify_one();
        }
    }
}

/// A connection's threads.
struct Online {
    frames: Sender<Vec<Frame>>,
    stop: Arc<dyn Fn() + Send + Sync>,
    /// Closes when the writer is done.
    written: Receiver<()>,
}

/// The engine's thread.
struct Runner {
    shared: Arc<Shared>,
    dialer: Arc<dyn Dial>,
    events: Box<dyn FnMut(Event) + Send>,
    online: Option<Online>,
}

impl Runner {
    fn run(mut self, mut engine: Engine) {
        let start = Instant::now();
        loop {
            engine.advance(start.elapsed());
            if engine.should_dial() {
                self.dial();
            }
            self.pass_on(&mut engine);
            let deadline = engine.deadline().map(|d| start + d);
            let work = self.shared.next(deadline, false);
            engine.advance(start.elapsed());
            if let Work::Close = work {
                break;
            }
            self.work(&mut engine, work);
        }
        // Ending the connection may throw away what is still on its way
        // (killing ssh does), so the server's acks for the last input, and
        // its answers to the last calls, come first. They come among its
        // other frames, so those are taken as before.
        let give_up = Instant::now() + LAST_WRITE;
        while engine.under_way() && Instant::now() < give_up {
            let work = self.shared.next(Some(give_up), true);
            engine.advance(start.elapsed());
            self.work(&mut engine, work);
            self.send(&mut engine);
            // The shell is waiting for this thread, so it isn't handed
            // anything it may have to make room for.
            engine.take_events();
        }
        if let Some(Online {
            frames,
            stop,
            written,
        }) = self.online.take()
        {
            // Without the sender, the writer ends once it has sent the
            // rest.
            drop(frames);
            let left = give_up.saturating_duration_since(Instant::now());
            let _ = written.recv_timeout(left);
            stop();
        }
    }

    fn work(&mut self, engine: &mut Engine, work: Work) {
        match work {
            Work::Command(f) => f(engine),
            Work::Dialed(Ok(link)) => {
                let hello = link.hello.clone();
                self.go_online(link);
                engine.connected(hello);
            }
            Work::Dialed(Err(e)) => engine.dial_failed(e),
            Work::Frame(f) => {
                if let Err(e) = engine.frame(f) {
                    self.go_offline();
                    engine.disconnected(e.0);
                }
            }
            Work::Ended(why) => {
                self.go_offline();
                engine.disconnected(why);
            }
            Work::Tick | Work::Close => {}
        }
    }

    /// Frames to the connection, events to the shell.
    fn pass_on(&mut self, engine: &mut Engine) {
        self.send(engine);
        for event in engine.take_events() {
            (self.events)(event);
        }
    }

    fn send(&self, engine: &mut Engine) {
        let frames = engine.take_frames();
        if !frames.is_empty()
            && let Some(o) = &self.online
        {
            // Fails if the writer ended; it said why.
            let _ = o.frames.send(frames);
        }
    }

    fn dial(&self) {
        let (shared, dialer) = (Arc::clone(&self.shared), Arc::clone(&self.dialer));
        spawn("baud-dial", move || {
            let result = dialer.dial();
            let mut inbox = shared.lock();
            if inbox.closed {
                drop(inbox);
                if let Ok(link) = result {
                    (link.stop)();
                }
                return;
            }
            inbox.dialed = Some(result);
            shared.work.notify_one();
        });
    }

    fn go_online(&mut self, link: Link) {
        let Link {
            source, sink, stop, ..
        } = link;
        let n = self.shared.turn_over();
        let stop: Arc<dyn Fn() + Send + Sync> = Arc::from(stop);
        let (frames, rx) = mpsc::channel();
        let (done, written) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        spawn("baud-read", move || read(&shared, n, source));
        let shared = Arc::clone(&self.shared);
        spawn("baud-write", move || {
            write(&shared, n, sink, &rx);
            drop(done);
        });
        self.online = Some(Online {
            frames,
            stop,
            written,
        });
    }

    fn go_offline(&mut self) {
        self.shared.turn_over();
        if let Some(o) = self.online.take() {
            (o.stop)();
        }
    }
}

impl Drop for Runner {
    /// However the thread ends, the readers and a dial still running don't
    /// wait for it.
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.room.notify_all();
    }
}

fn read(shared: &Shared, n: u64, mut source: Box<dyn FrameSource>) {
    let why = loop {
        match source.read() {
            Ok(Some(f)) => {
                if !shared.frame(n, f) {
                    return;
                }
            }
            Ok(None) => break "the server closed the connection".to_owned(),
            Err(e) => break format!("the connection to the server broke: {e}"),
        }
    };
    shared.ended(n, why);
}

fn write(shared: &Shared, n: u64, mut sink: Box<dyn FrameSink>, rx: &Receiver<Vec<Frame>>) {
    while let Ok(mut frames) = rx.recv() {
        // Whatever else is waiting goes in the same write.
        frames.extend(rx.try_iter().flatten());
        if let Err(e) = sink.write(&frames) {
            shared.ended(n, format!("cannot send to the server: {e}"));
            return;
        }
    }
    sink.finish();
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .expect("the system can start a thread")
}
