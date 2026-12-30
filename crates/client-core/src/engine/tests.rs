//! The engine against a scripted server: each test plays the server's side
//! by hand, so what goes out, and when, is checked frame by frame.

use super::*;
use baud_proto::frame::{FrameType, SnapshotHeader};
use baud_proto::methods::Software;
use baud_proto::methods::client::PairingOutcome;
use baud_vt::KeyAction;
use proptest::prelude::*;
use serde_json::json;

struct Rig {
    engine: Engine,
    now: Duration,
}

fn hello(instance: &str, scope: &str) -> HelloResult {
    HelloResult {
        protocol: 0,
        server: Software {
            name: "baud-server".into(),
            version: "0".into(),
        },
        scope: scope.into(),
        instance: (!instance.is_empty()).then(|| instance.into()),
    }
}

fn key(c: char) -> Input {
    Input::Key(KeyEvent::text(c.to_string()))
}

fn b(n: u32) -> BlockId {
    BlockId::new(format!("block:{n}"))
}

fn pane(n: u32) -> PaneHandle {
    PaneHandle::new(n).unwrap()
}

/// A call the engine made.
#[derive(Clone, Debug)]
struct Call {
    id: Id,
    method: String,
    params: Value,
}

impl Rig {
    fn new() -> Self {
        Self {
            engine: Engine::new(EngineConfig::default()),
            now: Duration::ZERO,
        }
    }

    /// One that watches block 1, live with `text` on screen, on a server
    /// run named "a".
    fn live(text: &str) -> Self {
        let mut r = Self::new();
        r.engine.watch(b(1));
        r.connect("a");
        let sub = r.call_to("block.subscribe");
        r.answer_subscribe(&sub, 1, 0, true);
        r.snapshot(1, 100, text);
        r.engine.take_frames();
        r.engine.take_events();
        r
    }

    fn wait(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        self.engine.advance(self.now);
    }

    fn connect(&mut self, instance: &str) {
        if let Some(at) = self.engine.deadline() {
            self.now = self.now.max(at);
        }
        self.wait(0);
        assert!(self.engine.should_dial(), "it wants to dial");
        self.engine.connected(hello(instance, "full"));
    }

    /// Everything sent since the last look.
    fn sent(&mut self) -> Vec<Frame> {
        self.engine.take_frames()
    }

    fn calls(&mut self) -> Vec<Call> {
        self.sent().iter().filter_map(as_call).collect()
    }

    /// The one call to `method` among the frames sent.
    #[track_caller]
    fn call_to(&mut self, method: &str) -> Call {
        let calls = self.calls();
        let mut to = calls.iter().filter(|c| c.method == method);
        let call = to.next().unwrap_or_else(|| panic!("{method} in {calls:?}"));
        assert!(to.next().is_none(), "one {method}");
        call.clone()
    }

    fn answer(&mut self, call: &Call, result: Value) {
        self.control(&json!({"jsonrpc": "2.0", "id": call.id, "result": result}));
    }

    fn refuse(&mut self, call: &Call, code: ErrorCode) {
        let e = json!({"code": code.code(), "message": "no"});
        self.control(&json!({"jsonrpc": "2.0", "id": call.id, "error": e}));
    }

    fn control(&mut self, v: &Value) {
        self.frame(Frame::Control(v.to_string()));
    }

    fn event(&mut self, event: Value) {
        self.event_at(1, event);
    }

    fn event_at(&mut self, seq: u64, event: Value) {
        self.control(&json!({
            "jsonrpc": "2.0",
            "method": "events.event",
            "params": {"subscription": 1, "seq": seq, "event": event},
        }));
    }

    fn frame(&mut self, f: Frame) {
        self.engine.frame(f).unwrap();
    }

    fn answer_subscribe(&mut self, call: &Call, handle: u32, offset: u64, snapshot: bool) {
        self.answer_subscribe_input(call, handle, offset, snapshot, 0);
    }

    /// With the input offset the server has for the watch's input stream.
    fn answer_subscribe_input(
        &mut self,
        call: &Call,
        handle: u32,
        offset: u64,
        snapshot: bool,
        input: u64,
    ) {
        let block = call.params["block"].clone();
        self.answer(
            call,
            json!({"block": block, "pane": handle, "offset": offset, "snapshot": snapshot,
                   "input_offset": input}),
        );
    }

    fn snapshot(&mut self, handle: u32, offset: u64, vt: &str) {
        self.frame(Frame::Snapshot {
            pane: pane(handle),
            offset,
            more: false,
            data: snapshot_bytes(vt),
        });
    }

    fn output(&mut self, handle: u32, offset: u64, data: &str) {
        self.frame(Frame::Output {
            pane: pane(handle),
            offset,
            data: data.into(),
        });
    }

    fn screen(&mut self, block: &BlockId) -> String {
        let view = self.engine.pane(block).unwrap();
        view.terminal.unwrap().snapshot().rows[0].text()
    }

    fn state(&mut self, block: &BlockId) -> PaneState {
        self.engine.pane(block).unwrap().state.clone()
    }

    /// The input sent, joined, after checking its offsets run on.
    fn typed(&mut self) -> String {
        let mut bytes = Vec::new();
        let mut next = None;
        for f in self.sent() {
            if let Frame::Input { offset, data, .. } = f {
                assert!(next.is_none_or(|n| n == offset));
                next = Some(offset + data.len() as u64);
                bytes.extend(data);
            }
        }
        String::from_utf8(bytes).unwrap()
    }
}

fn as_call(f: &Frame) -> Option<Call> {
    let Frame::Control(text) = f else {
        return None;
    };
    let Ok(Message::Request(r)) = Message::parse(text) else {
        return None;
    };
    let mut params = r.params.unwrap_or_default();
    // Every subscribe names the watch's input stream, which is random:
    // checked here, and left out of what tests compare.
    if r.method == "block.subscribe" {
        let stream = params
            .as_object_mut()
            .and_then(|p| p.remove("input_stream"));
        let stream = stream.as_ref().and_then(Value::as_str).unwrap_or_default();
        assert!(
            baud_proto::methods::block::input_stream_ok(stream),
            "{stream:?}"
        );
    }
    Some(Call {
        id: r.id,
        method: r.method,
        params,
    })
}

fn snapshot_bytes(vt: &str) -> Vec<u8> {
    let mut data = SnapshotHeader {
        cols: 80,
        rows: 24,
        lines: 0,
        scrollback: 7,
    }
    .to_bytes()
    .to_vec();
    data.extend_from_slice(vt.as_bytes());
    data
}

fn sessions(blocks: &[(&str, bool)]) -> Value {
    let size = json!({"cols": 80, "rows": 24});
    let blocks: Vec<Value> = blocks
        .iter()
        .map(|(id, running)| {
            json!({"id": id, "running": running,
                   "area": {"col": 0, "row": 0, "cols": 80, "rows": 24}})
        })
        .collect();
    json!({"sessions": [{
        "id": "session:1", "label": "work", "active_window": "window:1",
        "windows": [{"id": "window:1", "size": size, "effective_size": size,
                     "focused": "block:1", "blocks": blocks}],
    }], "event_seq": 0})
}

#[test]
fn a_connection_starts_with_everything_the_shell_asked_for() {
    let mut r = Rig::new();
    let size = CellSize { cols: 90, rows: 30 };
    r.engine.set_viewport(Some(size), true);
    r.engine.attach("work");
    r.engine.watch(b(1));
    assert_eq!(r.sent(), []);
    r.connect("a");
    let sent = r.sent();
    // Only the person dragging the window counts as activity.
    assert_eq!(
        sent[0],
        Frame::Viewport {
            size: Some(size),
            user: false
        }
    );
    let calls: Vec<Call> = sent.iter().filter_map(as_call).collect();
    let methods: Vec<&str> = calls.iter().map(|c| c.method.as_str()).collect();
    assert_eq!(
        methods,
        [
            "events.subscribe",
            "session.list",
            "session.attach",
            "block.subscribe"
        ]
    );
    assert_eq!(calls[3].params, json!({"block": "block:1"}));

    let session = sessions(&[("block:1", true)])["sessions"][0].clone();
    r.answer(&calls[1], sessions(&[("block:1", true)]));
    r.answer(&calls[2], json!({"session": session, "event_seq": 0}));
    let id = SessionId::from("session:1");
    assert_eq!(r.engine.attached(), Some(&id));
    let events = r.engine.take_events();
    assert!(events.contains(&Event::Attached(Some(id))), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Sessions(s) if s.len() == 1))
    );
}

#[test]
fn frames_reach_the_terminal_and_are_acked() {
    let mut r = Rig::new();
    r.engine.watch(b(1));
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe(&sub, 3, 100, true);
    assert_eq!(r.state(&b(1)), PaneState::Opening);
    r.snapshot(3, 100, "hello");
    r.output(3, 100, " world");
    assert_eq!(r.screen(&b(1)), "hello world");
    let ack = |acked, seq| Frame::Ack {
        pane: pane(3),
        acked,
        seq,
    };
    assert_eq!(
        r.sent(),
        [ack(FrameType::Snapshot, 100), ack(FrameType::Output, 100)]
    );
    assert_eq!(r.engine.pane(&b(1)).unwrap().older_lines, 7);

    // One announcement until the shell looks.
    r.engine.take_events();
    r.output(3, 106, "!");
    r.output(3, 107, "!");
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
    r.engine.pane(&b(1));
    r.frame(Frame::Resized {
        pane: pane(3),
        offset: 108,
        size: CellSize { cols: 40, rows: 10 },
    });
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
    let size = r.engine.pane(&b(1)).unwrap().terminal.unwrap().size();
    assert_eq!(size, Size::new(40, 10));

    r.frame(Frame::Closed {
        pane: pane(3),
        offset: 108,
    });
    assert_eq!(r.state(&b(1)), PaneState::Closed);
    assert_eq!(r.screen(&b(1)), "hello world!!");
    assert_eq!(r.engine.input(&b(1), key('x')), Err(Refused::NoProgram));
}

#[test]
fn a_shell_copies_the_styled_screen_and_looks() {
    let mut r = Rig::new();
    let mut screen = StyledScreen::default();
    assert_eq!(r.engine.styled_screen(&b(1), 0, &mut screen), None);
    r.engine.watch(b(1));
    r.connect("a");
    // No terminal before the first screen.
    assert_eq!(r.engine.styled_screen(&b(1), 0, &mut screen), None);
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe(&sub, 3, 100, true);
    r.snapshot(3, 100, "hello");
    let modes = r.engine.styled_screen(&b(1), 0, &mut screen);
    assert_eq!(modes, Some(InputModes::default()));
    assert!(
        screen.rows[0].text.starts_with("hello"),
        "{:?}",
        screen.rows[0].text
    );

    // It counts as looking: the next change is announced.
    r.engine.take_events();
    r.output(3, 105, "!");
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
    r.engine.styled_screen(&b(1), 0, &mut screen);
    r.output(3, 106, "?");
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
}

#[test]
fn selecting_text_is_drawn_and_copied() {
    let mut r = Rig::live("one two");
    let mut screen = StyledScreen::default();
    r.engine.styled_screen(&b(1), 0, &mut screen).unwrap();
    assert_eq!(screen.selection, None);
    r.engine.take_events();
    let at = |col, right| ViewPoint {
        col,
        right,
        ..ViewPoint::default()
    };
    r.engine.select(&b(1), at(4, false), SelectBy::Cell, false);
    r.engine.extend_selection(&b(1), at(5, true));
    // Told once, until the shell looks.
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
    r.engine.styled_screen(&b(1), 0, &mut screen).unwrap();
    let s = screen.selection.unwrap();
    assert_eq!((s.start.col, s.end.col), (4, 5));
    assert_eq!(r.engine.selection_text(&b(1)).as_deref(), Some("tw"));
    r.engine.clear_selection(&b(1));
    assert_eq!(r.engine.take_events(), [Event::PaneChanged(b(1))]);
    assert_eq!(r.engine.selection_text(&b(1)), None);

    // Shift+click starts one if there is none, and grows one that has only
    // been started.
    r.engine.extend_or_select(&b(1), at(4, false), false);
    assert_eq!(r.engine.selection_text(&b(1)), None);
    r.engine.extend_or_select(&b(1), at(6, true), false);
    assert_eq!(r.engine.selection_text(&b(1)).as_deref(), Some("two"));
    r.engine.clear_selection(&b(1));
    r.engine.take_events();

    // Nothing to select in a pane that isn't there.
    r.engine.select(&b(9), at(0, false), SelectBy::Line, false);
    assert_eq!(r.engine.take_events(), []);
    assert_eq!(r.engine.selection_text(&b(9)), None);
}

#[test]
fn a_long_snapshot_on_lag_shows_as_catching_up() {
    let mut r = Rig::live("old");
    r.wait(1000);
    let bytes = snapshot_bytes("new");
    let part = |more, data: &[u8]| Frame::Snapshot {
        pane: pane(1),
        offset: 9000,
        more,
        data: data.to_vec(),
    };
    r.frame(part(true, &bytes[..10]));
    let since = r.now;
    assert_eq!(r.state(&b(1)), PaneState::CatchingUp { since });
    assert_eq!(r.screen(&b(1)), "old");
    // The program still takes keys.
    r.engine.input(&b(1), key('x')).unwrap();
    assert_eq!(r.typed(), "x");
    r.frame(part(false, &bytes[10..]));
    assert_eq!(r.state(&b(1)), PaneState::Live);
    assert_eq!(r.screen(&b(1)), "new");
}

#[test]
fn a_lost_connection_resumes_and_sends_what_was_held() {
    let mut r = Rig::live("$ ");
    r.output(1, 100, "ab");
    r.engine.input(&b(1), key('1')).unwrap();
    assert_eq!(r.typed(), "1");
    r.engine.disconnected("gone".into());
    let since = r.now;
    assert_eq!(r.state(&b(1)), PaneState::CatchingUp { since });
    assert!(matches!(
        r.engine.connection(),
        ConnectionState::Reconnecting { .. }
    ));
    for c in ['2', '3'] {
        r.engine.input(&b(1), key(c)).unwrap();
    }
    assert_eq!(r.sent(), []);

    r.wait(1000);
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    assert_eq!(sub.params, json!({"block": "block:1", "resume": 102}));
    // The server had the "1", though it never acked it: the input held
    // goes on from there.
    r.answer_subscribe_input(&sub, 9, 102, false, 1);
    assert_eq!(r.state(&b(1)), PaneState::Live);
    assert_eq!(
        r.sent(),
        [
            Frame::Input {
                pane: pane(9),
                offset: 1,
                data: b"2".to_vec()
            },
            Frame::Input {
                pane: pane(9),
                offset: 2,
                data: b"3".to_vec()
            },
        ]
    );
    r.output(9, 102, "cd");
    assert_eq!(r.screen(&b(1)), "$ abcd");
}

#[test]
fn a_client_too_far_behind_types_after_the_snapshot() {
    let mut r = Rig::live("");
    r.engine.disconnected("gone".into());
    r.engine
        .input(&b(1), Input::Key(KeyEvent::press(Key::ArrowUp, Mods::NONE)))
        .unwrap();
    r.wait(1000);
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe(&sub, 1, 90_000, true);
    assert_eq!(r.typed(), "");
    // Encoded for the mode the program is in by now.
    r.snapshot(1, 90_000, "\x1b[?1h");
    assert_eq!(r.typed(), "\x1bOA");
}

#[test]
fn a_restarted_server_gets_neither_offsets_nor_held_input() {
    // Also a server that doesn't say which run it is.
    for instance in ["b", ""] {
        let mut r = Rig::live("$ ");
        r.engine.disconnected("gone".into());
        r.engine.input(&b(1), key('y')).unwrap();
        r.engine.input(&b(1), key('y')).unwrap();
        r.engine.take_events();
        r.wait(1000);
        r.connect(instance);
        let discarded = Event::InputDiscarded {
            block: b(1),
            count: 2,
        };
        assert!(r.engine.take_events().contains(&discarded));
        let sub = r.call_to("block.subscribe");
        assert_eq!(sub.params, json!({"block": "block:1"}));
        r.answer_subscribe(&sub, 1, 0, true);
        r.snapshot(1, 0, "");
        assert_eq!(r.typed(), "");
    }
}

#[test]
fn input_typed_before_the_first_connection_is_kept() {
    let mut r = Rig::new();
    r.engine.watch(b(1));
    r.engine.input(&b(1), key('l')).unwrap();
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe(&sub, 1, 0, true);
    r.engine.input(&b(1), key('s')).unwrap();
    r.snapshot(1, 0, "");
    assert_eq!(r.typed(), "ls");
}

#[test]
fn offline_refuses_input_and_drops_what_was_held() {
    let mut r = Rig::live("");
    r.engine.disconnected("gone".into());
    r.engine.input(&b(1), key('x')).unwrap();
    r.engine.take_events();
    r.wait(29_999);
    assert_eq!(r.engine.take_events(), []);
    r.wait(1);
    let events = r.engine.take_events();
    assert!(
        matches!(&events[0], Event::Connection(ConnectionState::Offline { reason, .. }) if reason == "gone")
    );
    let discarded = Event::InputDiscarded {
        block: b(1),
        count: 1,
    };
    assert_eq!(events[1], discarded);
    assert_eq!(r.engine.input(&b(1), key('x')), Err(Refused::Offline));
    // It still comes back, with its screen where it was.
    r.connect("a");
    assert_eq!(r.call_to("block.subscribe").params["resume"], 100);
}

#[test]
fn only_what_was_typed_counts_as_lost() {
    let release = |k| {
        Input::Key(KeyEvent {
            action: KeyAction::Release,
            ..KeyEvent::press(k, Mods::NONE)
        })
    };
    let shift = || Input::Key(KeyEvent::press(Key::ShiftLeft, Mods::NONE));
    let dead = || {
        Input::Key(KeyEvent {
            composing: true,
            ..KeyEvent::press(Key::Quote, Mods::NONE)
        })
    };
    // The person let go of Enter after the connection broke, and types "X".
    for (typed, count) in [(vec![], None), (vec![key('X')], Some(1))] {
        let mut r = Rig::live("");
        r.engine.disconnected("gone".into());
        let held = [release(Key::Enter), dead(), shift()]
            .into_iter()
            .chain(typed);
        for input in held.chain([release(Key::X), release(Key::ShiftLeft)]) {
            r.engine.input(&b(1), input).unwrap();
        }
        r.wait(30_000);
        let lost = r.engine.take_events().into_iter().find_map(|e| match e {
            Event::InputDiscarded { count, .. } => Some(count),
            _ => None,
        });
        assert_eq!(lost, count);
    }
}

#[test]
fn held_input_has_a_limit() {
    let mut r = Rig::live("");
    r.engine.disconnected("gone".into());
    let paste = |n| Input::Paste("x".repeat(n));
    assert_eq!(
        r.engine.input(&b(1), paste(MAX_HELD_INPUT + 1)),
        Err(Refused::Full)
    );
    r.engine.input(&b(1), paste(MAX_HELD_INPUT)).unwrap();
    assert_eq!(r.engine.input(&b(1), key('x')), Err(Refused::Full));
}

#[test]
fn a_device_that_may_only_watch_does_not_type() {
    let mut r = Rig::new();
    r.engine.watch(b(1));
    // The client can't know yet.
    r.engine.input(&b(1), key('x')).unwrap();
    r.engine.focus(&b(1), true);
    assert!(r.engine.should_dial());
    r.engine.connected(hello("a", "session:1:read-only"));
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe(&sub, 1, 0, true);
    r.snapshot(1, 0, "\x1b[?1004h\x1b[?1000h");
    assert_eq!(r.typed(), "");
    let events = r.engine.take_events();
    let discarded = Event::InputDiscarded {
        block: b(1),
        count: 1,
    };
    assert!(events.contains(&discarded));
    assert_eq!(r.engine.input(&b(1), key('x')), Err(Refused::ReadOnly));
    r.engine.focus(&b(1), false);
    let click = click();
    assert!(!r.engine.mouse(&b(1), &click));
    assert_eq!(r.typed(), "");
}

#[test]
fn a_device_that_may_only_watch_sizes_no_window() {
    let mut r = Rig::new();
    let size = Some(CellSize { cols: 80, rows: 24 });
    r.engine.set_viewport(size, true);
    assert!(r.engine.should_dial());
    r.engine.connected(hello("a", "read-only"));
    r.engine.set_viewport(None, false);
    let sent = r.sent();
    assert!(!sent.iter().any(|f| matches!(f, Frame::Viewport { .. })));
}

fn click() -> MouseEvent {
    MouseEvent {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        mods: Mods::NONE,
        x: 15.0,
        y: 5.0,
        cell: (10, 20),
    }
}

#[test]
fn the_mouse_goes_to_programs_that_take_it() {
    let mut r = Rig::live("");
    let wheel = MouseEvent {
        button: Some(MouseButton::WheelUp),
        ..click()
    };
    assert!(!r.engine.mouse(&b(1), &click()));
    assert!(!r.engine.mouse(&b(1), &wheel));
    // On the alternate screen the wheel is arrow keys.
    r.output(1, 100, "\x1b[?1049h");
    assert!(!r.engine.mouse(&b(1), &click()));
    assert!(r.engine.mouse(&b(1), &wheel));
    assert_eq!(r.typed(), "\x1b[A");
    r.output(1, 108, "\x1b[?1000h\x1b[?1006h");
    assert!(r.engine.mouse(&b(1), &click()));
    assert!(r.engine.mouse(&b(1), &wheel));
    assert_eq!(r.typed(), "\x1b[<0;2;1M\x1b[<64;2;1M");
}

#[test]
fn focus_is_told_once_and_again_after_a_change() {
    let mut r = Rig::live("\x1b[?1004h");
    r.engine.focus(&b(1), true);
    r.engine.focus(&b(1), true);
    assert_eq!(r.typed(), "\x1b[I");
    r.engine.disconnected("gone".into());
    r.engine.focus(&b(1), false);
    r.wait(100);
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    // The server never got the "focus in": it goes again first.
    r.answer_subscribe(&sub, 1, 100, false);
    assert_eq!(r.typed(), "\x1b[I\x1b[O");
}

#[test]
fn acked_input_is_not_sent_again() {
    let mut r = Rig::live("$ ");
    r.engine.input(&b(1), key('a')).unwrap();
    r.engine.input(&b(1), key('b')).unwrap();
    assert_eq!(r.typed(), "ab");
    r.frame(Frame::InputAck {
        pane: pane(1),
        offset: 1,
        outcome: baud_proto::frame::InputOutcome::Taken,
    });
    // An ack changes nothing on screen.
    assert_eq!(r.state(&b(1)), PaneState::Live);
    r.engine.disconnected("gone".into());
    r.wait(100);
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    // A server that forgot the stream gets nothing twice, and the shell
    // hears that the "b" may be lost.
    r.answer_subscribe_input(&sub, 2, 100, false, 0);
    assert_eq!(r.typed(), "");
    assert!(
        r.engine
            .take_events()
            .iter()
            .any(|e| matches!(e, Event::InputDiscarded { count: 1, .. }))
    );
}

#[test]
fn a_block_without_a_program_goes_live_when_it_gets_one() {
    let mut r = Rig::live("$ ");
    r.engine.disconnected("gone".into());
    r.connect("b");
    let calls = r.calls();
    let to = |m: &str| calls.iter().find(|c| c.method == m).unwrap().clone();
    r.refuse(&to("block.subscribe"), ErrorCode::InvalidParams);
    assert_eq!(r.state(&b(1)), PaneState::NotRunning);
    assert_eq!(r.screen(&b(1)), "$");
    r.answer(&to("session.list"), sessions(&[("block:1", false)]));
    assert!(r.calls().is_empty());

    r.event(json!({"kind": "block_restarted", "session": "session:1",
                   "window": "window:1", "block": "block:1", "resumed": true}));
    let calls = r.calls();
    let sub = calls.iter().find(|c| c.method == "block.subscribe");
    r.answer_subscribe(sub.unwrap(), 1, 0, true);
    r.snapshot(1, 0, "back");
    assert_eq!(r.state(&b(1)), PaneState::Live);
    assert_eq!(r.screen(&b(1)), "back");
}

#[test]
fn a_program_that_starts_during_the_subscribe_is_not_missed() {
    let mut r = Rig::new();
    r.engine.watch(b(1));
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    r.event(json!({"kind": "block_restarted", "session": "session:1",
                   "window": "window:1", "block": "block:1", "resumed": false}));
    r.refuse(&sub, ErrorCode::InvalidParams);
    let again = r.call_to("block.subscribe");
    r.refuse(&again, ErrorCode::InvalidParams);
    assert!(r.calls().is_empty(), "only once");
    assert_eq!(r.state(&b(1)), PaneState::NotRunning);
}

#[test]
fn a_refused_resume_takes_a_snapshot() {
    let mut r = Rig::live("");
    r.engine.disconnected("gone".into());
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    r.refuse(&sub, ErrorCode::InvalidParams);
    let again = r.call_to("block.subscribe");
    assert_eq!(again.params, json!({"block": "block:1"}));
    // Other refusals are the pane's state.
    r.refuse(&again, ErrorCode::PermissionDenied);
    assert_eq!(r.state(&b(1)), PaneState::Failed("no".into()));
}

#[test]
fn a_hole_in_the_output_is_not_resumed_from() {
    let mut r = Rig::live("");
    r.output(1, 150, "after a hole");
    r.output(1, 162, "x");
    r.engine.disconnected("gone".into());
    r.connect("a");
    let sub = r.call_to("block.subscribe");
    assert_eq!(sub.params, json!({"block": "block:1"}));
}

#[test]
fn unwatching_ends_the_stream_even_while_it_starts() {
    let mut r = Rig::live("");
    r.engine.unwatch(&b(1));
    assert_eq!(r.call_to("block.unsubscribe").params, json!({"pane": 1}));
    // What was on its way is dropped.
    r.output(1, 100, "x");
    assert_eq!(r.sent(), []);
    assert!(r.engine.pane(&b(1)).is_none());

    r.engine.watch(b(2));
    let first = r.call_to("block.subscribe");
    r.engine.unwatch(&b(2));
    r.engine.watch(b(2));
    let second = r.call_to("block.subscribe");
    r.answer_subscribe(&first, 5, 0, true);
    assert_eq!(r.call_to("block.unsubscribe").params, json!({"pane": 5}));
    r.answer_subscribe(&second, 6, 0, true);
    r.snapshot(5, 0, "old watch");
    assert_eq!(r.state(&b(2)), PaneState::Opening);
    r.snapshot(6, 0, "new watch");
    assert_eq!(r.screen(&b(2)), "new watch");
}

#[test]
fn layout_events_list_the_sessions_again_once() {
    let mut r = Rig::new();
    r.connect("a");
    let list = r.call_to("session.list");
    let created = json!({"kind": "block_created", "session": "session:1",
                         "window": "window:1", "block": "block:2"});
    r.event(created.clone());
    r.event(created);
    assert!(r.calls().is_empty(), "one at a time");
    r.answer(&list, sessions(&[("block:1", true)]));
    let list = r.call_to("session.list");
    let both = sessions(&[("block:1", true), ("block:2", true)]);
    r.answer(&list, both);
    assert!(r.calls().is_empty());
    assert_eq!(r.engine.sessions().blocks().count(), 2);
    r.control(&json!({"jsonrpc": "2.0", "method": "events.lagged",
                      "params": {"subscription": 1, "missed": 3}}));
    r.call_to("session.list");
}

#[test]
fn a_focus_change_shows_at_once_and_outlives_an_older_list() {
    let mut r = Rig::new();
    r.connect("a");
    let list = r.call_to("session.list");
    let both = sessions(&[("block:1", true), ("block:2", true)]);
    r.answer(&list, both.clone());
    let focused = |r: &Rig| {
        let s = &r.engine.sessions().sessions()[0];
        s.windows[0].focused.clone()
    };
    let focus = json!({"kind": "focus_changed", "session": "session:1",
                       "window": "window:1", "block": "block:2"});
    r.engine.take_events();
    r.event(focus.clone());
    assert_eq!(focused(&r), b(2));
    assert!(matches!(r.engine.take_events()[..], [Event::Sessions(_)]));
    assert!(r.calls().is_empty(), "nothing to ask");

    // A list made before the change, answered after it.
    r.control(&json!({"jsonrpc": "2.0", "method": "events.lagged",
                      "params": {"subscription": 1, "missed": 3}}));
    let list = r.call_to("session.list");
    r.event(focus);
    r.answer(&list, both.clone());
    let list = r.call_to("session.list");
    let mut now = both;
    now["sessions"][0]["windows"][0]["focused"] = json!("block:2");
    r.answer(&list, now);
    assert_eq!(focused(&r), b(2));
    assert!(r.calls().is_empty());
}

#[test]
fn a_resize_asks_for_nothing() {
    let mut r = Rig::new();
    r.connect("a");
    let list = r.call_to("session.list");
    r.answer(&list, sessions(&[("block:1", true)]));
    let size = json!({"cols": 100, "rows": 30});
    r.event(json!({"kind": "window_resized", "session": "session:1",
                   "window": "window:1", "size": size}));
    r.event(json!({"kind": "layout_changed", "session": "session:1",
                   "window": "window:1", "size": size, "effective_size": size,
                   "blocks": [{"block": "block:1",
                               "area": {"col": 0, "row": 0, "cols": 100, "rows": 30}}]}));
    assert!(r.calls().is_empty());
    let w = &r.engine.sessions().sessions()[0].windows[0];
    assert_eq!((w.size.cols, w.size.rows), (100, 30));
    let area = w.blocks[0].area;
    assert_eq!((area.cols, area.rows), (100, 30));
}

#[test]
fn the_end_of_the_attached_session_is_told() {
    let mut r = Rig::new();
    r.engine.attach("work");
    r.connect("a");
    let calls = r.calls();
    let session = sessions(&[("block:1", true)])["sessions"][0].clone();
    r.answer(&calls[1], sessions(&[("block:1", true)]));
    r.answer(&calls[2], json!({"session": session, "event_seq": 0}));
    // By ID from now on: a label may move to another session.
    r.engine.disconnected("gone".into());
    r.connect("a");
    let attach = r.call_to("session.attach");
    assert_eq!(attach.params, json!({"session": "session:1"}));
    r.engine.take_events();
    r.refuse(&attach, ErrorCode::NotFound);
    let events = r.engine.take_events();
    assert!(matches!(events[0], Event::AttachFailed(_)), "{events:?}");
    assert_eq!(events[1], Event::Attached(None));
    // And it isn't tried again.
    r.engine.disconnected("gone".into());
    r.wait(1000);
    r.connect("a");
    assert!(r.calls().iter().all(|c| c.method != "session.attach"));
}

/// A session closing while an attach to another one is on its way.
#[test]
fn an_attach_outlives_the_session_before_it() {
    let info =
        |id: &str| json!({"id": id, "label": null, "active_window": "window:1", "windows": []});
    for by_event in [true, false] {
        let mut r = Rig::new();
        r.engine.attach("one");
        r.connect("a");
        let calls = r.calls();
        let call = |m: &str| calls.iter().find(|c| c.method == m).unwrap().clone();
        r.answer(
            &call("session.attach"),
            json!({"session": info("session:1"), "event_seq": 0}),
        );
        assert_eq!(r.engine.attached(), Some(&"session:1".into()));
        r.engine.attach("two");
        let two = r.call_to("session.attach");
        r.engine.take_events();
        if by_event {
            r.event(json!({"kind": "session_closed", "session": "session:1"}));
        } else {
            r.answer(
                &call("session.list"),
                json!({"sessions": [], "event_seq": 0}),
            );
        }
        assert!(r.engine.take_events().contains(&Event::Attached(None)));
        r.answer(&two, json!({"session": info("session:2"), "event_seq": 0}));
        assert_eq!(r.engine.attached(), Some(&"session:2".into()));
    }
}

#[test]
fn a_failed_attach_leaves_no_session_attached() {
    let mut r = Rig::new();
    r.engine.attach("one");
    r.connect("a");
    let one = r.call_to("session.attach");
    let session =
        json!({"id": "session:1", "label": null, "active_window": "window:1", "windows": []});
    r.answer(&one, json!({"session": session, "event_seq": 0}));
    r.engine.attach("two");
    let two = r.call_to("session.attach");
    r.refuse(&two, ErrorCode::NotFound);
    assert_eq!(r.engine.attached(), None);
    // The server would have left it attached to the first.
    r.call_to("session.detach");
}

#[test]
fn two_panes_with_one_handle_end_the_connection() {
    let mut r = Rig::live("");
    r.engine.watch(b(2));
    let sub = r.call_to("block.subscribe");
    let answer = json!({
        "jsonrpc": "2.0",
        "id": sub.id,
        "result": {"block": "block:2", "pane": 1, "offset": 0, "snapshot": true},
    });
    assert!(r.engine.frame(Frame::Control(answer.to_string())).is_err());
}

#[test]
fn only_the_last_attach_counts() {
    let mut r = Rig::new();
    r.connect("a");
    r.sent();
    r.engine.attach("one");
    let one = r.call_to("session.attach");
    r.engine.attach("two");
    let two = r.call_to("session.attach");
    r.refuse(&one, ErrorCode::NotFound);
    assert!(
        !r.engine
            .take_events()
            .iter()
            .any(|e| matches!(e, Event::AttachFailed(_)))
    );
    r.engine.detach();
    r.call_to("session.detach");
    r.answer(
        &two,
        json!({"session": sessions(&[("block:1", true)])["sessions"][0], "event_seq": 0}),
    );
    assert_eq!(r.engine.attached(), None);
}

#[test]
fn status_is_kept_while_connected() {
    let mut r = Rig::new();
    r.connect("a");
    let list = r.call_to("session.list");
    r.answer(&list, sessions(&[("block:1", true), ("block:2", true)]));
    r.engine.take_events();
    let status = |block: &str, id: &str| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
               "block": block, "state": "blocked",
               "changes": [{"id": id, "record": {"state": "blocked", "kind": "question",
                                                "app": "agent", "msg": "ok?", "seq": 1}}]})
    };
    r.event(status("block:1", "a/b"));
    // An id that isn't one changes nothing.
    r.event(status("block:2", "no spaces allowed"));
    let events = r.engine.take_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let model = r.engine.status();
    assert_eq!(model.block_state(&b(1)), Some(StatusState::Blocked));
    assert_eq!(model.blocked_sessions(), 1);
    // The server's record number, which a quick reply names.
    assert_eq!(model.blocked_prompts()[0].seq, 1);
    let origin = |r: &Rig| r.engine.status().blocked_prompts()[0].origin.clone();
    assert!(origin(&r).contains("work"), "{}", origin(&r));

    // A block that a list no longer has takes its status along, even if
    // the event that said so was lost.
    r.control(&json!({"jsonrpc": "2.0", "method": "events.lagged",
                      "params": {"subscription": 1, "missed": 3}}));
    let list = r.call_to("session.list");
    r.answer(&list, sessions(&[("block:2", true)]));
    assert_eq!(r.engine.status().block_state(&b(1)), None);

    r.event(status("block:2", ""));
    r.engine.take_events();
    // A lost connection keeps status as it was ...
    r.engine.disconnected("gone".into());
    assert_eq!(r.engine.status().blocked_sessions(), 1);
    assert!(
        !r.engine
            .take_events()
            .iter()
            .any(|e| matches!(e, Event::Status(_)))
    );
    // ... until the list when it is back says otherwise.
    r.connect("a");
    let list = r.call_to("session.list");
    r.answer(&list, sessions(&[("block:2", true)]));
    assert_eq!(r.engine.status().blocked_sessions(), 0);
    // Sessions that come back the same still name what is reported next.
    r.event(status("block:2", ""));
    assert!(origin(&r).contains("work"), "{}", origin(&r));
}

#[test]
fn lists_carry_status_and_titles() {
    let mut r = Rig::new();
    r.connect("a");
    let record = json!({"state": "blocked", "kind": "question", "msg": "ok?", "seq": 4});
    let mut list = sessions(&[("block:1", true), ("block:2", true)]);
    list["event_seq"] = json!(20);
    list["sessions"][0]["windows"][0]["blocks"][0]["title"] = json!("vim");
    list["sessions"][0]["windows"][0]["blocks"][0]["status"] =
        json!({"state": "blocked", "records": [{"id": "", "record": record}]});
    // An event from after the list was read, that came before it.
    let working = |block: &str, seq: u64| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
               "block": block, "state": "working",
               "changes": [{"id": "", "record": {"state": "working", "seq": seq}}]})
    };
    r.event_at(21, working("block:2", 9));
    let call = r.call_to("session.list");
    r.answer(&call, list);
    let status = r.engine.status();
    assert_eq!(status.block_state(&b(1)), Some(StatusState::Blocked));
    assert_eq!(status.blocked_prompts()[0].seq, 4);
    // The list didn't undo what came after it.
    assert_eq!(status.block_state(&b(2)), Some(StatusState::Working));
    let (_, _, block) = r.engine.sessions().block(&b(1)).unwrap();
    assert_eq!(block.title.as_deref(), Some("vim"));

    // Events the list already has change nothing ...
    r.engine.take_events();
    r.event_at(19, working("block:1", 3));
    assert_eq!(
        r.engine.status().block_state(&b(1)),
        Some(StatusState::Blocked)
    );
    assert!(r.engine.take_events().is_empty());
    // ... and newer ones apply.
    r.event_at(22, working("block:1", 5));
    assert_eq!(
        r.engine.status().block_state(&b(1)),
        Some(StatusState::Working)
    );
}

#[test]
fn a_blocked_program_notifies_until_its_pane_is_seen() {
    let mut r = Rig::live("");
    let status = |state: &str| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
            "block": "block:2", "changes": [{"id": "", "record": {"state": state,
            "app": "codex", "seq": 1}}]})
    };
    let notified = |r: &mut Rig| -> Vec<NotifyAction> {
        let events = r.engine.take_events().into_iter();
        events
            .filter_map(|e| match e {
                Event::Notify(a) => Some(a),
                _ => None,
            })
            .collect()
    };
    // Off until asked for.
    r.event(status("blocked"));
    r.event(status("working"));
    assert_eq!(notified(&mut r), []);

    r.engine.set_notify(Some(NotifyPolicy::default()));
    r.engine.set_viewing(Some(b(1)));
    r.event(status("blocked"));
    let shown = notified(&mut r);
    let [NotifyAction::Show(n)] = shown.as_slice() else {
        panic!("{shown:?}");
    };
    assert_eq!(n.headline, "codex needs you");
    assert_eq!(n.record.block, b(2));

    r.engine.set_viewing(Some(b(2)));
    assert_eq!(notified(&mut r), [NotifyAction::Withdraw(n.id.clone())]);

    // Off again takes down what is up.
    r.engine.set_viewing(None);
    r.event(status("working"));
    r.wait(120_000);
    r.event(status("blocked"));
    assert!(matches!(
        notified(&mut r).as_slice(),
        [NotifyAction::Show(_)]
    ));
    r.engine.set_notify(None);
    assert!(matches!(
        notified(&mut r).as_slice(),
        [NotifyAction::Withdraw(_)]
    ));
}

#[test]
fn a_viewed_pane_is_told_to_the_server_when_that_clears_something() {
    let mut r = Rig::live("");
    let status = |state: &str| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
            "block": "block:1", "changes": [{"id": "", "record": {"state": state, "seq": 1}}]})
    };
    let told = |r: &mut Rig| -> Vec<Value> {
        let calls = r.calls().into_iter();
        calls
            .filter(|c| c.method == "block.mark_viewed")
            .map(|c| c.params)
            .collect()
    };
    r.event(status("working"));
    r.engine.set_viewing(Some(b(1)));
    let due = r.now + crate::status::VIEWED_AFTER;
    assert_eq!(r.engine.deadline(), Some(due));
    r.wait(1000);
    assert_eq!(told(&mut r), [] as [Value; 0], "nothing to clear");

    // Done while the person watches: cleared a second later.
    r.event(status("done"));
    r.wait(999);
    assert_eq!(told(&mut r), [] as [Value; 0]);
    r.wait(1);
    assert_eq!(told(&mut r), [json!({"block": "block:1"})]);
    r.wait(5000);
    assert_eq!(told(&mut r), [] as [Value; 0]);

    // Seen while the connection is away: told once it's back.
    r.event(status("error"));
    let due = r.now + crate::status::VIEWED_AFTER;
    r.engine.disconnected("cut".into());
    r.sent();
    assert_ne!(r.engine.deadline(), Some(due), "it can't be told now");
    r.wait(2000);
    assert_eq!(told(&mut r), [] as [Value; 0]);
    r.connect("a");
    r.wait(0);
    assert_eq!(told(&mut r), [json!({"block": "block:1"})]);

    // Told, but the connection went before the server answered: again.
    r.engine.disconnected("cut".into());
    r.connect("a");
    r.wait(1000);
    let calls = r.calls();
    let again: Vec<_> = calls
        .iter()
        .filter(|c| c.method == "block.mark_viewed")
        .collect();
    let [again] = again.as_slice() else {
        panic!("{calls:?}");
    };
    // Once it has answered, that is that.
    r.answer(again, json!({}));
    r.engine.disconnected("cut".into());
    r.connect("a");
    r.wait(1000);
    assert_eq!(told(&mut r), [] as [Value; 0]);

    // Nor again once the person looks elsewhere.
    r.event(status("done"));
    r.wait(1000);
    assert_eq!(told(&mut r).len(), 1);
    r.engine.set_viewing(None);
    r.engine.disconnected("cut".into());
    r.connect("a");
    r.wait(1000);
    assert_eq!(told(&mut r), [] as [Value; 0]);
}

#[test]
fn what_was_there_before_notifications_were_on_is_not_news() {
    let mut r = Rig::live("");
    let status = |block: &str, state: &str, seq: u64| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
            "block": block, "changes": [{"id": "", "record": {"state": state,
            "app": "codex", "seq": seq}}]})
    };
    let notified = |r: &mut Rig| {
        let events = r.engine.take_events();
        events
            .iter()
            .filter(|e| matches!(e, Event::Notify(NotifyAction::Show(_))))
            .count()
    };
    r.event(status("block:1", "blocked", 1));
    r.event(status("block:2", "done", 1));
    r.engine.set_notify(Some(NotifyPolicy::default()));
    r.event(status("block:1", "blocked", 2));
    assert_eq!(notified(&mut r), 0, "blocked since before");

    // The same for what the person turns on later.
    r.engine.set_notify(Some(NotifyPolicy {
        done: true,
        ..NotifyPolicy::default()
    }));
    r.event(status("block:2", "done", 2));
    assert_eq!(notified(&mut r), 0, "done since before");

    r.event(status("block:1", "working", 3));
    r.event(status("block:1", "blocked", 4));
    r.event(status("block:2", "working", 3));
    r.event(status("block:2", "done", 4));
    assert_eq!(notified(&mut r), 2);

    // Blocked ones can be turned off, without the others.
    r.wait(60_000);
    r.engine.set_notify(Some(NotifyPolicy {
        blocked: false,
        done: true,
        ..NotifyPolicy::default()
    }));
    r.event(status("block:1", "working", 5));
    r.event(status("block:1", "blocked", 6));
    assert_eq!(notified(&mut r), 0);
    r.event(status("block:2", "working", 5));
    r.event(status("block:2", "done", 6));
    assert_eq!(notified(&mut r), 1);
}

#[test]
fn the_end_of_a_pairing_is_told() {
    let mut r = Rig::live("");
    r.engine.take_events();
    r.control(&json!({"jsonrpc": "2.0", "method": "client.pairing_ended",
        "params": {"outcome": "expired"}}));
    let events = r.engine.take_events();
    let [Event::PairingEnded(p)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(p.outcome, PairingOutcome::Expired);
}

#[test]
fn what_the_server_says_out_of_turn() {
    let mut r = Rig::live("");
    r.control(&json!({"jsonrpc": "2.0", "id": null,
                      "error": {"code": ErrorCode::PermissionDenied.code(), "message": "no"}}));
    assert!(matches!(
        r.engine.take_events()[..],
        [Event::ServerError(_)]
    ));
    // Newer kinds of event, notifications and calls are no reason to stop.
    r.event(json!({"kind": "from_the_future", "x": 1}));
    r.control(&json!({"jsonrpc": "2.0", "method": "client.dance", "params": {}}));
    assert_eq!(r.sent(), []);
    r.control(&json!({"jsonrpc": "2.0", "id": 5, "method": "client.dance"}));
    let sent = r.sent();
    assert!(matches!(&sent[..], [Frame::Control(t)] if t.contains("-32601")));

    r.control(&json!({"jsonrpc": "2.0", "method": "client.set_clipboard",
                      "params": {"block": "block:1", "selections": ["clipboard"],
                                 "data": "aGk="}}));
    assert!(matches!(
        &r.engine.take_events()[..],
        [Event::SetClipboard(p)] if p.data == "aGk="
    ));

    // These are.
    for bad in ["{", r#"{"jsonrpc": "2.0", "id": 999, "result": {}}"#] {
        assert!(r.engine.frame(Frame::Control(bad.into())).is_err());
    }
    let ours = Frame::Viewport {
        size: None,
        user: false,
    };
    assert!(r.engine.frame(ours).is_err());
}

#[test]
fn calls_get_one_answer_whatever_happens() {
    use std::cell::RefCell;
    use std::rc::Rc;
    let log = Rc::new(RefCell::new(Vec::new()));
    let ask = |r: &mut Rig| {
        let log = Rc::clone(&log);
        r.engine
            .call::<SessionList>(&NoParams {}, move |a| log.borrow_mut().push(a));
    };
    let mut r = Rig::new();
    ask(&mut r);
    assert_eq!(log.take(), [Err(CallError::Disconnected)]);
    r.connect("a");
    r.sent();
    ask(&mut r);
    let call = r.call_to("session.list");
    r.answer(&call, json!({"sessions": [], "event_seq": 0}));
    assert!(matches!(log.take()[..], [Ok(_)]));
    ask(&mut r);
    let call = r.call_to("session.list");
    r.answer(&call, json!({"sessions": 3}));
    assert!(matches!(log.take()[..], [Err(CallError::BadAnswer(_))]));
    ask(&mut r);
    let call = r.call_to("session.list");
    r.refuse(&call, ErrorCode::InternalError);
    assert!(matches!(log.take()[..], [Err(CallError::Server(_))]));
    ask(&mut r);
    r.engine.disconnected("gone".into());
    assert_eq!(log.take(), [Err(CallError::Disconnected)]);
}

fn any_frame() -> impl Strategy<Value = Frame> {
    let handle = (1..4u32).prop_map(pane);
    let offset = prop_oneof![Just(100), 0..200u64, Just(u64::MAX)];
    let bytes = prop_oneof![
        proptest::collection::vec(any::<u8>(), 1..40),
        "[a-z\x1b\\[?;0-9hl]{1,40}".prop_map(|s| s.into_bytes()),
        Just(snapshot_bytes("x")),
    ];
    let text = prop_oneof![
        "\\PC{1,40}",
        (0..12i64).prop_map(|id| json!({"jsonrpc": "2.0", "id": id, "result": {}}).to_string()),
        (0..12i64, 0..4u32).prop_map(|(id, pane)| json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"block": "block:1", "pane": pane, "offset": 100, "snapshot": pane == 2},
        })
        .to_string()),
    ];
    (
        0..6,
        handle,
        offset,
        any::<bool>(),
        bytes,
        text,
        0..3u16,
        0..3u16,
    )
        .prop_map(
            |(kind, pane, offset, more, data, text, cols, rows)| match kind {
                0 => Frame::Control(text),
                1 => Frame::Output { pane, offset, data },
                2 => Frame::Snapshot {
                    pane,
                    offset,
                    more,
                    data,
                },
                3 => Frame::Closed { pane, offset },
                4 => Frame::Resized {
                    pane,
                    offset,
                    size: CellSize { cols, rows },
                },
                _ => Frame::Ack {
                    pane,
                    acked: FrameType::Output,
                    seq: offset,
                },
            },
        )
}

proptest! {
    /// Whatever a server sends, the engine goes on or asks for the
    /// connection to end; it never panics.
    #[test]
    fn no_frames_make_it_panic(frames in proptest::collection::vec(any_frame(), 0..40)) {
        let mut r = Rig::live("");
        let released = KeyEvent {
            action: KeyAction::Release,
            ..KeyEvent::press(Key::A, Mods::CTRL)
        };
        for f in frames {
            if r.engine.frame(f).is_err() {
                r.engine.disconnected("broken".into());
                r.wait(60_000);
                r.connect("a");
            }
            let _ = r.engine.input(&b(1), Input::Key(released.clone()));
            r.engine.mouse(&b(1), &click());
        }
    }
}

#[test]
fn a_list_keeps_newer_records_drops_old_ones_and_follows_moves() {
    let mut r = Rig::new();
    r.connect("a");
    let rec = |state: &str, seq: u64| json!({"state": state, "seq": seq});
    let mut list = sessions(&[("block:1", true)]);
    list["event_seq"] = json!(10);
    list["sessions"][0]["windows"][0]["blocks"][0]["status"] = json!({"state": "blocked",
        "records": [{"id": "a", "record": {"state": "blocked", "kind": "question",
                                           "msg": "ok?", "seq": 1}},
                    {"id": "b", "record": rec("working", 2)}]});
    let call = r.call_to("session.list");
    r.answer(&call, list);
    assert_eq!(r.engine.status().records(&b(1)).count(), 2);

    // A block only an event named, which no list has.
    let changed = |block: &str, id: &str, record: Value| {
        json!({"kind": "status_changed", "session": "session:1", "window": "window:1",
               "block": block, "state": "working",
               "changes": [{"id": id, "record": record}]})
    };
    r.event_at(11, changed("block:9", "", rec("working", 1)));
    assert_eq!(
        r.engine.status().block_state(&b(9)),
        Some(StatusState::Working)
    );

    // Events were lost; while the list is asked for, "b" finishes. The
    // list was read before that, after "a" was answered and the block
    // moved to another window.
    r.control(&json!({"jsonrpc": "2.0", "method": "events.lagged",
                      "params": {"subscription": 1, "missed": 3}}));
    let call = r.call_to("session.list");
    r.event_at(13, changed("block:1", "b", rec("done", 3)));
    let mut list = sessions(&[("block:1", true)]);
    list["event_seq"] = json!(12);
    list["sessions"][0]["active_window"] = json!("window:2");
    list["sessions"][0]["windows"][0]["id"] = json!("window:2");
    list["sessions"][0]["windows"][0]["blocks"][0]["status"] =
        json!({"state": "working", "records": [{"id": "b", "record": rec("working", 2)}]});
    r.answer(&call, list);
    let status = r.engine.status();
    let ids: Vec<String> = status
        .records(&b(1))
        .map(|(id, r)| format!("{}={:?}", id.as_str(), r.state))
        .collect();
    assert_eq!(ids, ["b=Done"]);
    assert_eq!(
        status.placement(&b(1)),
        Some((&SessionId::from("session:1"), &WindowId::from("window:2")))
    );
    assert_eq!(status.block_state(&b(9)), None);
}

#[test]
fn a_restarted_server_takes_the_old_status_along() {
    let mut r = Rig::new();
    r.connect("a");
    let mut list = sessions(&[("block:1", true)]);
    list["sessions"][0]["windows"][0]["blocks"][0]["status"] = json!({"state": "working",
        "records": [{"id": "", "record": {"state": "working", "seq": 1}}]});
    let call = r.call_to("session.list");
    r.answer(&call, list);
    assert_eq!(
        r.engine.status().block_state(&b(1)),
        Some(StatusState::Working)
    );
    r.engine.disconnected("gone".into());
    r.connect("b");
    assert_eq!(r.engine.status().block_state(&b(1)), None);
}

#[test]
fn input_the_server_dropped_is_told() {
    let mut r = Rig::live("$ ");
    r.engine.input(&b(1), key('a')).unwrap();
    r.frame(Frame::InputAck {
        pane: pane(1),
        offset: 1,
        outcome: baud_proto::frame::InputOutcome::Dropped,
    });
    let discarded = Event::InputDiscarded {
        block: b(1),
        count: 1,
    };
    assert_eq!(r.engine.take_events(), [discarded]);
}

#[test]
fn unacked_input_is_not_sent_again_by_a_device_that_may_only_watch() {
    let mut r = Rig::live("$ ");
    r.engine.input(&b(1), key('a')).unwrap();
    assert_eq!(r.typed(), "a");
    r.engine.disconnected("gone".into());
    r.wait(100);
    if let Some(at) = r.engine.deadline() {
        r.now = r.now.max(at);
    }
    r.wait(0);
    assert!(r.engine.should_dial());
    r.engine.connected(hello("a", "read-only"));
    let sub = r.call_to("block.subscribe");
    r.answer_subscribe_input(&sub, 2, 100, false, 0);
    assert_eq!(r.typed(), "");
    let discarded = Event::InputDiscarded {
        block: b(1),
        count: 1,
    };
    assert!(r.engine.take_events().contains(&discarded));
}

#[test]
fn input_and_calls_are_under_way_until_the_server_answers() {
    let mut r = Rig::new();
    r.engine.watch(b(1));
    assert!(!r.engine.under_way(), "not without a connection");
    r.connect("a");
    let calls = r.calls();
    for call in &calls {
        assert!(r.engine.under_way(), "{call:?}");
        match call.method.as_str() {
            "events.subscribe" => r.answer(call, json!({"subscription": 1})),
            "session.list" => r.answer(call, json!({"sessions": []})),
            "block.subscribe" => r.answer_subscribe(call, 1, 0, true),
            other => panic!("{other}"),
        }
    }
    assert!(!r.engine.under_way());

    // Held until the pane is ready, then sent, then acked.
    r.engine.input(&b(1), key('a')).unwrap();
    assert!(r.engine.under_way());
    r.snapshot(1, 100, "");
    assert_eq!(r.typed(), "a");
    assert!(r.engine.under_way());
    r.frame(Frame::InputAck {
        pane: pane(1),
        offset: 1,
        outcome: InputOutcome::Taken,
    });
    assert!(!r.engine.under_way());

    // A pane no longer watched acks nothing, but the call that says so
    // comes after its input.
    r.engine.input(&b(1), key('b')).unwrap();
    r.engine.unwatch(&b(1));
    let unsubscribe = r.call_to("block.unsubscribe");
    assert!(r.engine.under_way());
    r.answer(&unsubscribe, json!({}));
    assert!(!r.engine.under_way());

    r.engine.watch(b(2));
    assert!(r.engine.under_way());
    r.engine.disconnected("gone".into());
    assert!(!r.engine.under_way());
}
