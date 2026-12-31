//! Event subscriptions on a connection (`events.subscribe`): the thread
//! that forwards a subscription's events to the connection, and the wire
//! form of events.
//!
//! The main loop makes the bus [`Subscription`] while it resolves the
//! call's targets, so no event can fall between the two: the subscription
//! sees every event published after the targets were found. The
//! connection then starts a forwarder for it, once the call's response is
//! queued, so the client learns the subscription's number before its first
//! notification.
//!
//! The forwarder reads the subscription and queues each event as an
//! `events.event` notification ([`Outbox::push_event`]), or an
//! `events.lagged` one after the bus dropped its backlog. The outbox holds
//! few event notifications and the forwarder waits for room, so a client
//! that doesn't read makes the subscription lag on the bus: it costs the
//! server at most the subscription's queue, never a growing outbox.
//!
//! A per-session grant only gets events about its own session, and none of
//! the server-wide ones ([`reaches`]): the bus filter already asks for
//! events that name the session, and the forwarder also drops client
//! events and events that name another session as well.

use std::io;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use baud_proto::Notification;
use baud_proto::frame::Frame;
use baud_proto::methods::events as wire;

use super::core::{cell_area, cell_size};
use super::data::Outbox;
use super::log;
use crate::events::{Delivery, Event, Subscription, TryRecvError};
use crate::model::{ObjectId, SessionId};

/// How often a forwarder with nothing to send checks whether its
/// subscription ended.
const POLL: Duration = Duration::from_millis(200);

/// Starts forwarding `subscription` to `outbox` as subscription `id`, which
/// must already be added to the outbox ([`Outbox::add_event_sub`]). The
/// thread ends once the subscription is removed from the outbox, the
/// outbox closes or the bus goes away. With `grant`, only events
/// [`reaches`] allows for that session go out.
pub(super) fn start(
    outbox: Arc<Outbox>,
    id: u32,
    subscription: Subscription,
    grant: Option<SessionId>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("baud-events".into())
        .spawn(move || forward(&outbox, id, &subscription, grant))
}

fn forward(outbox: &Outbox, id: u32, subscription: &Subscription, grant: Option<SessionId>) {
    loop {
        let frame = match subscription.recv_timeout(POLL) {
            Ok(Delivery::Event(envelope)) => {
                if grant.is_some_and(|session| !reaches(&envelope.event, session)) {
                    continue;
                }
                let params = wire::EventParams {
                    subscription: id,
                    seq: envelope.seq,
                    event: to_wire(&envelope.event),
                };
                encode(&Notification::server::<wire::EventNotification>(&params))
            }
            Ok(Delivery::Lagged { missed }) => {
                let params = wire::LaggedParams {
                    subscription: id,
                    missed,
                };
                encode(&Notification::server::<wire::Lagged>(&params))
            }
            Err(TryRecvError::Empty) => {
                if outbox.has_event_sub(id) {
                    continue;
                }
                return;
            }
            Err(TryRecvError::Closed) => return,
        };
        let Some(frame) = frame else { continue };
        if !outbox.push_event(id, frame) {
            return;
        }
    }
}

fn encode(notification: &Notification) -> Option<Vec<u8>> {
    let text = match serde_json::to_string(notification) {
        Ok(text) => text,
        Err(e) => {
            log(format_args!("cannot encode an event: {e}"));
            return None;
        }
    };
    match Frame::Control(text).to_bytes() {
        Ok(frame) => Some(frame),
        // An event is far smaller than a frame; a title or status message
        // is capped well below that.
        Err(e) => {
            log(format_args!("cannot send an event: {e}"));
            None
        }
    }
}

/// Whether a per-session grant on `session` may see `event`: it is about
/// that session only. Client events are server-wide (who else is
/// connected), and an event that also names another session (a block
/// moving between sessions) would show something outside the grant.
pub(super) fn reaches(event: &Event, session: SessionId) -> bool {
    if matches!(
        event,
        Event::ClientConnected { .. }
            | Event::ClientDisconnected { .. }
            | Event::ClientAttached { .. }
            | Event::ClientDetached { .. }
    ) {
        return false;
    }
    let mut names_it = false;
    for object in event.objects() {
        if let ObjectId::SessionId(s) = object {
            if s != session {
                return false;
            }
            names_it = true;
        }
    }
    names_it
}

/// An event as the wire carries it.
pub(super) fn to_wire(event: &Event) -> wire::Event {
    use wire::Event as W;
    let s = |id: &dyn std::fmt::Display| id.to_string();
    match event {
        Event::SessionCreated { session } => W::SessionCreated {
            session: s(session),
        },
        Event::SessionClosed { session } => W::SessionClosed {
            session: s(session),
        },
        Event::WindowCreated { session, window } => W::WindowCreated {
            session: s(session),
            window: s(window),
        },
        Event::WindowClosed { session, window } => W::WindowClosed {
            session: s(session),
            window: s(window),
        },
        Event::WindowResized {
            session,
            window,
            size,
        } => W::WindowResized {
            session: s(session),
            window: s(window),
            size: cell_size(*size),
        },
        Event::LayoutChanged {
            session,
            window,
            size,
            effective_size,
            cells,
        } => W::LayoutChanged {
            session: s(session),
            window: s(window),
            size: cell_size(*size),
            effective_size: cell_size(*effective_size),
            blocks: cells
                .iter()
                .map(|(block, area)| wire::BlockArea {
                    block: s(block),
                    area: cell_area(*area),
                })
                .collect(),
        },
        Event::FocusChanged {
            session,
            window,
            block,
        } => W::FocusChanged {
            session: s(session),
            window: s(window),
            block: s(block),
        },
        Event::ActiveWindowChanged { session, window } => W::ActiveWindowChanged {
            session: s(session),
            window: s(window),
        },
        Event::WindowOrderChanged { session, windows } => W::WindowOrderChanged {
            session: s(session),
            windows: windows.iter().map(ToString::to_string).collect(),
        },
        Event::BlockCreated {
            session,
            window,
            block,
        } => W::BlockCreated {
            session: s(session),
            window: s(window),
            block: s(block),
        },
        Event::BlockClosed {
            session,
            window,
            block,
        } => W::BlockClosed {
            session: s(session),
            window: s(window),
            block: s(block),
        },
        Event::BlockMoved {
            block,
            from_session,
            from_window,
            session,
            window,
        } => W::BlockMoved {
            block: s(block),
            from_session: s(from_session),
            from_window: s(from_window),
            session: s(session),
            window: s(window),
        },
        Event::LabelChanged {
            session,
            object,
            label,
        } => W::LabelChanged {
            session: s(session),
            object: s(object),
            label: label.as_ref().map(|l| l.as_str().to_owned()),
        },
        Event::TitleChanged {
            session,
            window,
            block,
            title,
        } => W::TitleChanged {
            session: s(session),
            window: s(window),
            block: s(block),
            title: title.clone(),
        },
        Event::StatusChanged {
            session,
            window,
            block,
            changes,
            state,
        } => W::StatusChanged {
            session: s(session),
            window: s(window),
            block: s(block),
            changes: changes
                .iter()
                .map(|c| wire::StatusChange {
                    id: c.id.as_str().to_owned(),
                    record: c.record.as_ref().map(status_record),
                })
                .collect(),
            state: state.map(status_state),
        },
        Event::ResumeChanged {
            session,
            window,
            block,
            changes,
        } => W::ResumeChanged {
            session: s(session),
            window: s(window),
            block: s(block),
            changes: changes
                .iter()
                .map(|c| wire::ResumeChange {
                    pid: c.owner.pid,
                    start_time: c.owner.start_time,
                    set: c.set,
                })
                .collect(),
        },
        Event::CwdChanged {
            session,
            window,
            block,
            cwd,
        } => W::CwdChanged {
            session: s(session),
            window: s(window),
            block: s(block),
            cwd: cwd.to_string_lossy().into_owned(),
        },
        Event::BlockRestarted {
            session,
            window,
            block,
            resumed,
            reason,
        } => W::BlockRestarted {
            session: s(session),
            window: s(window),
            block: s(block),
            resumed: *resumed,
            reason: reason.map(str::to_owned),
        },
        Event::ProcessExited {
            session,
            window,
            block,
            exit,
        } => W::ProcessExited {
            session: s(session),
            window: s(window),
            block: s(block),
            code: exit.code,
            signal: exit.signal,
        },
        Event::ClientConnected { client } => W::ClientConnected { client: s(client) },
        Event::ClientDisconnected { client } => W::ClientDisconnected { client: s(client) },
        Event::ClientAttached { client, session } => W::ClientAttached {
            client: s(client),
            session: s(session),
        },
        Event::ClientDetached { client, session } => W::ClientDetached {
            client: s(client),
            session: s(session),
        },
    }
}

/// An OSC 7501 record as the wire has it.
pub(super) fn status_record(r: &baud_osc::status::StatusRecord) -> wire::StatusRecord {
    wire::StatusRecord {
        state: status_state(r.state),
        kind: r.kind.map(blocked_kind),
        progress: r.progress,
        app: r.app.as_ref().map(|a| a.as_str().to_owned()),
        title: r.title.clone(),
        msg: r.msg.clone(),
        seq: r.seq,
    }
}

pub(super) fn status_state(state: crate::events::StatusState) -> wire::StatusState {
    use crate::events::StatusState as S;
    match state {
        S::Idle => wire::StatusState::Idle,
        S::Working => wire::StatusState::Working,
        S::Done => wire::StatusState::Done,
        S::Blocked => wire::StatusState::Blocked,
        S::Error => wire::StatusState::Error,
    }
}

fn blocked_kind(kind: baud_osc::status::Kind) -> wire::BlockedKind {
    use baud_osc::status::Kind as K;
    match kind {
        K::Permission => wire::BlockedKind::Permission,
        K::Question => wire::BlockedKind::Question,
        K::Auth => wire::BlockedKind::Auth,
    }
}

/// The bus's kind for a wire kind, for the subscription's filter.
pub(super) fn bus_kind(kind: wire::EventKind) -> crate::events::EventKind {
    use crate::events::EventKind as B;
    use wire::EventKind as K;
    match kind {
        K::SessionCreated => B::SessionCreated,
        K::SessionClosed => B::SessionClosed,
        K::WindowCreated => B::WindowCreated,
        K::WindowClosed => B::WindowClosed,
        K::WindowResized => B::WindowResized,
        K::LayoutChanged => B::LayoutChanged,
        K::FocusChanged => B::FocusChanged,
        K::ActiveWindowChanged => B::ActiveWindowChanged,
        K::WindowOrderChanged => B::WindowOrderChanged,
        K::BlockCreated => B::BlockCreated,
        K::BlockClosed => B::BlockClosed,
        K::BlockMoved => B::BlockMoved,
        K::BlockRestarted => B::BlockRestarted,
        K::LabelChanged => B::LabelChanged,
        K::TitleChanged => B::TitleChanged,
        K::StatusChanged => B::StatusChanged,
        K::ResumeChanged => B::ResumeChanged,
        K::CwdChanged => B::CwdChanged,
        K::ProcessExited => B::ProcessExited,
        K::ClientConnected => B::ClientConnected,
        K::ClientDisconnected => B::ClientDisconnected,
        K::ClientAttached => B::ClientAttached,
        K::ClientDetached => B::ClientDetached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::ExitInfo;
    use crate::model::{BlockId, ClientId, WindowId};

    #[test]
    fn every_kind_maps_to_the_same_kind() {
        for kind in wire::EventKind::ALL {
            assert_eq!(
                format!("{:?}", bus_kind(kind)),
                format!("{kind:?}"),
                "{}",
                kind.as_str()
            );
        }
    }

    #[test]
    fn wire_events_name_their_kind() {
        let (session, window, block) = (SessionId::new(), WindowId::new(), BlockId::new());
        let e = to_wire(&Event::ProcessExited {
            session,
            window,
            block,
            exit: ExitInfo {
                code: Some(3),
                signal: None,
            },
        });
        assert_eq!(e.kind(), wire::EventKind::ProcessExited);
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "process_exited");
        assert_eq!(v["block"], block.to_string());
        assert_eq!(v["code"], 3);
        assert!(v.get("signal").is_none());
    }

    #[test]
    fn a_grant_sees_only_its_own_session() {
        let (mine, other) = (SessionId::new(), SessionId::new());
        let (window, block, client) = (WindowId::new(), BlockId::new(), ClientId::new());
        let created = |session| Event::BlockCreated {
            session,
            window,
            block,
        };
        assert!(reaches(&created(mine), mine));
        assert!(!reaches(&created(other), mine));
        assert!(!reaches(&Event::ClientConnected { client }, mine));
        assert!(!reaches(
            &Event::ClientAttached {
                client,
                session: mine
            },
            mine
        ));
        let moved = |from, to| Event::BlockMoved {
            block,
            from_session: from,
            from_window: window,
            session: to,
            window,
        };
        assert!(reaches(&moved(mine, mine), mine));
        assert!(!reaches(&moved(mine, other), mine));
        assert!(!reaches(&moved(other, mine), mine));
        let label = |session, object: ObjectId| Event::LabelChanged {
            session,
            object,
            label: None,
        };
        assert!(reaches(&label(mine, mine.into()), mine));
        assert!(reaches(&label(mine, block.into()), mine));
        assert!(!reaches(&label(other, other.into()), mine));
        assert!(!reaches(&label(other, block.into()), mine));
    }
}
