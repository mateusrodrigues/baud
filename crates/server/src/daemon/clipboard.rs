//! Relaying OSC 52 clipboard writes to the person's active client.
//!
//! A program in any pane may write the clipboard with OSC 52. The pane
//! thread parses the sequence and sends a write to the main loop, which
//! knows the block; the main loop hands it to one connection, the *active
//! client*: the one that most recently carried the person's input (an input
//! frame for any pane), among the connections that may receive it. That
//! connection gets a `client.set_clipboard` notification in a control frame.
//! Nobody gets it when no such connection has carried input yet.
//!
//! Who may receive it: the local socket and devices with scope `full`. A
//! narrower scope may not, for now (#55 decides what each scope may do;
//! until then this fails closed like [`Authority::check`]). A `read-only`
//! device can't type, so it is never active anyway; a per-session grant
//! must not see what programs in other sessions copied.
//!
//! OSC 52 reads are never relayed or answered: no program reads a client's
//! clipboard. The write's data never goes on the event bus or into a log.
//!
//! A connection that falls behind holds at most one write: a newer one
//! replaces a write it hasn't sent yet ([`Outbox::set_clipboard`]), so a
//! program that copies in a loop can't grow its queue.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use baud_auth::Scope;
use baud_osc::clipboard::{self, Selections};
use baud_proto::Notification;
use baud_proto::frame::Frame;
use baud_proto::methods::client::{Selection, SetClipboard, SetClipboardParams};

use super::data::Outbox;
use crate::model::{BlockId, ClientId};
use crate::network::Authority;

/// Orders input across connections: each input frame takes the next tick.
static CLOCK: AtomicU64 = AtomicU64::new(0);

/// When a connection last carried the person's input, as a tick of
/// [`CLOCK`]: 0 if it never has. The connection thread touches it; the main
/// loop reads it.
#[derive(Clone, Debug, Default)]
pub(super) struct Activity(Arc<AtomicU64>);

impl Activity {
    /// Records input just now.
    pub(super) fn touch(&self) {
        let tick = CLOCK.fetch_add(1, Ordering::Relaxed) + 1;
        self.0.store(tick, Ordering::Relaxed);
    }

    fn last(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A frames connection that may be handed clipboard writes.
pub(super) struct Recipient {
    pub(super) outbox: Arc<Outbox>,
    pub(super) activity: Activity,
}

/// Whether a connection with `authority` may receive clipboard writes.
pub(super) fn may_receive(authority: &Authority) -> bool {
    match authority {
        Authority::Local => true,
        Authority::Device(d) => d.scope == Scope::Full,
    }
}

/// The active client: the recipient that carried input last, if any has.
pub(super) fn active(recipients: &HashMap<ClientId, Recipient>) -> Option<&Recipient> {
    recipients
        .values()
        .filter(|r| r.activity.last() > 0 && !r.outbox.is_closing())
        .max_by_key(|r| r.activity.last())
}

/// The `client.set_clipboard` control frame for a write by `block`'s
/// program, encoded. `None` if it doesn't fit in a frame (an OSC is
/// capped well below that, so it always does).
pub(super) fn notification(block: BlockId, selections: Selections, data: &[u8]) -> Option<Vec<u8>> {
    let mut list = Vec::new();
    if selections.clipboard {
        list.push(Selection::Clipboard);
    }
    if selections.primary {
        list.push(Selection::Primary);
    }
    let params = SetClipboardParams {
        block: block.to_string(),
        selections: list,
        data: clipboard::encode(data),
    };
    let text = serde_json::to_string(&Notification::server::<SetClipboard>(&params)).ok()?;
    Frame::Control(text).to_bytes().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_input_wins_and_closed_outboxes_drop_out() {
        let (a, b, c) = (ClientId::new(), ClientId::new(), ClientId::new());
        let mut recipients = HashMap::new();
        for id in [a, b, c] {
            let r = Recipient {
                outbox: Outbox::new(),
                activity: Activity::default(),
            };
            recipients.insert(id, r);
        }
        let pick = |rs: &HashMap<ClientId, Recipient>| {
            let r = active(rs)?;
            rs.iter()
                .find(|(_, x)| Arc::ptr_eq(&x.outbox, &r.outbox))
                .map(|(&id, _)| id)
        };
        // Nobody has typed: nobody is active.
        assert_eq!(pick(&recipients), None);
        recipients[&b].activity.touch();
        recipients[&a].activity.touch();
        assert_eq!(pick(&recipients), Some(a));
        recipients[&b].activity.touch();
        assert_eq!(pick(&recipients), Some(b));
        recipients[&b].outbox.close();
        assert_eq!(pick(&recipients), Some(a));
        // A connection sending its last error before closing takes no more.
        recipients[&c].activity.touch();
        recipients[&c].outbox.drain();
        assert_eq!(pick(&recipients), Some(a));
    }

    #[test]
    fn the_notification_names_the_block_and_carries_base64() {
        let block = BlockId::new();
        let both = Selections {
            clipboard: true,
            primary: true,
        };
        let frame = notification(block, both, b"hi").unwrap();
        let Ok(Some(Frame::Control(text))) = baud_proto::frame::read_frame(&mut &frame[..]) else {
            panic!("not a control frame");
        };
        let n: Notification = serde_json::from_str(&text).unwrap();
        let p = n.server_params::<SetClipboard>().unwrap();
        assert_eq!(p.block, block.to_string());
        assert_eq!(p.selections, [Selection::Clipboard, Selection::Primary]);
        assert_eq!(p.data, "aGk=");
    }
}
