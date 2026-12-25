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
//! Who may receive it: a connection whose scope lets it read the block's
//! output (what a program copies is something it printed). So the local
//! socket and `full`, `input` and `read-only` devices may receive writes
//! from any block, and a per-session grant only from blocks in its own
//! session: it never sees what programs in other sessions copied. A
//! connection that can't send input (`read-only`, or a grant with base
//! scope `read-only`) is never active, so in practice it gets nothing.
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

use baud_osc::clipboard::{self, Selections};
use baud_proto::Notification;
use baud_proto::frame::Frame;
use baud_proto::methods::client::{Selection, SetClipboard, SetClipboardParams};
use baud_proto::methods::{Access, Target};

use super::data::Outbox;
use crate::model::{BlockId, ClientId};
use crate::network::scopes::decide;
use crate::network::{Authority, Reach};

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
    /// Whose blocks' writes it may receive: those whose output it may read.
    pub(super) reach: Reach,
}

/// Whether a connection with `authority` may receive clipboard writes.
/// Whose clipboard writes a connection with `authority` may receive: the
/// sessions whose output it may read, or `None` for none.
pub(super) fn reach(authority: &Authority) -> Option<Reach> {
    decide(authority.scope(), Access::Read(Target::BlockParam))
}

/// The active client for a write from a block whose session `reaches`
/// accepts: the recipient allowed it that carried input last, if any has.
pub(super) fn active(
    recipients: &HashMap<ClientId, Recipient>,
    reaches: impl Fn(Reach) -> bool,
) -> Option<&Recipient> {
    recipients
        .values()
        .filter(|r| r.activity.last() > 0 && !r.outbox.is_closing() && reaches(r.reach))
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
                reach: Reach::All,
            };
            recipients.insert(id, r);
        }
        let pick = |rs: &HashMap<ClientId, Recipient>| {
            let r = active(rs, |_| true)?;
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
    fn a_session_grant_only_gets_writes_from_its_own_session() {
        let own = baud_auth::scope::SessionUuid([7; 16]);
        let (all, grant) = (ClientId::new(), ClientId::new());
        let mut recipients = HashMap::new();
        for (id, reach) in [(all, Reach::All), (grant, Reach::Session(own))] {
            let r = Recipient {
                outbox: Outbox::new(),
                activity: Activity::default(),
                reach,
            };
            r.activity.touch();
            recipients.insert(id, r);
        }
        let is = |r: Option<&Recipient>, id: ClientId| {
            r.is_some_and(|r| Arc::ptr_eq(&r.outbox, &recipients[&id].outbox))
        };
        let in_session = |reach| matches!(reach, Reach::All) || reach == Reach::Session(own);
        // The grant typed last: it gets writes from its own session only.
        assert!(is(active(&recipients, in_session), grant));
        assert!(is(active(&recipients, |r| r == Reach::All), all));
    }

    #[test]
    fn scopes_that_read_output_may_receive_writes() {
        use crate::network::Device;
        use baud_auth::Scope;
        assert_eq!(reach(&Authority::Local), Some(Reach::All));
        let signer = baud_auth::SigningKey::generate(baud_auth::KeyAlgorithm::Ed25519).unwrap();
        let key = signer.public_key().clone();
        let device = |scope| {
            Authority::Device(Device {
                key: key.clone(),
                label: "phone".into(),
                scope,
            })
        };
        for scope in [Scope::Full, Scope::Input, Scope::ReadOnly] {
            assert_eq!(reach(&device(scope)), Some(Reach::All), "{scope}");
        }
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
