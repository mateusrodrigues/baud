//! The verbs for scripts and agents: `run`, `wait`, `capture`, `send` and
//! `events`.
//!
//! `wait`, `events` and `run --wait` subscribe to the server's events
//! (`events.subscribe`) on a frames connection and read them as they come.
//! `wait` subscribes to the block before it checks the block runs, and
//! `run --wait` before it makes the block, so a program that exits at once
//! is still seen.

use std::io::{self, Read, Write};

use baud_client_core::status::sanitize;
use baud_proto::methods::block::{Capture, CaptureParams, MAX_SEND, SendText, SendTextParams};
use baud_proto::methods::events::{
    EventKind, EventNotification, Lagged, Subscribe, SubscribeParams,
};
use baud_proto::methods::session::{
    NewSplit, NewSplitParams, NewWindow, NewWindowParams, SessionCreate, SessionCreateParams,
    SessionList,
};
use baud_proto::methods::{NoParams, ServerNotification};
use clap::Args;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::cli::{Done, Output, Side};
use crate::client::Client;
use crate::failure::Failure;
use crate::human;

// ---- run ----

#[derive(Args)]
pub struct RunArgs {
    /// A label for what it makes: the session, the window (--session) or
    /// the block (--split)
    #[arg(long, short)]
    label: Option<String>,
    /// Add a window to this session (ID, label, position or ID suffix)
    #[arg(long, short, conflicts_with_all = ["block", "split"])]
    session: Option<String>,
    /// Split this block (ID, label, position or ID suffix); needs --split
    #[arg(long, short, requires = "split")]
    block: Option<String>,
    /// Which side of --block the new block goes on
    #[arg(long, value_name = "SIDE", requires = "block")]
    split: Option<Side>,
    /// Wait for the program to exit, and exit with its status
    #[arg(long, short)]
    pub(crate) wait: bool,
    /// The program to run, after `--` [default: your login shell]
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// `run`: makes the block, prints what it made, and with `--wait` waits
/// for its program.
pub fn run(client: &mut Client, json: bool, args: RunArgs) -> Result<Done, Failure> {
    let subscription = if args.wait {
        Some(client.call::<Subscribe>(&exits(None))?.subscription)
    } else {
        None
    };
    let command = (!args.command.is_empty()).then(|| args.command.clone());
    let label = args.label.clone();
    let (made, ids, block) = if let (Some(block), Some(side)) = (args.block, args.split) {
        let r = client.call::<NewSplit>(&NewSplitParams {
            block,
            direction: side.into(),
            label,
            command,
        })?;
        (value(&r), vec![r.block.clone()], r.block)
    } else if let Some(session) = args.session {
        let r = client.call::<NewWindow>(&NewWindowParams {
            session,
            label,
            command,
        })?;
        (value(&r), vec![r.window.clone(), r.block.clone()], r.block)
    } else {
        let r = client.call::<SessionCreate>(&SessionCreateParams { label, command })?;
        (
            value(&r),
            vec![r.session.clone(), r.window.clone(), r.block.clone()],
            r.block,
        )
    };
    let human_ids = human::ids(ids.iter().map(String::as_str));
    let Some(subscription) = subscription else {
        let stdout = if json { line(&made) } else { human_ids };
        return Ok(stdout.into());
    };
    if !json {
        // Say what was made before waiting on it.
        crate::cli::write_stdout(&human_ids)?;
    }
    let exit = follow_exit(client, subscription, &block)?;
    let stdout = if json {
        let mut made = made;
        made["exit"] = exit.to_json();
        line(&made)
    } else {
        String::new()
    };
    Ok(Done {
        stdout,
        code: exit.status(),
    })
}

// ---- wait ----

/// `wait`: waits for `target`'s program to exit and exits with its status.
pub fn wait(client: &mut Client, json: bool, target: String) -> Result<Done, Failure> {
    let r = client.call::<Subscribe>(&exits(Some(target)))?;
    let block = r
        .block
        .ok_or_else(|| Failure::Failed("the server didn't say which block it found".into()))?;
    // A block restored without its program would never exit.
    let list = client.call::<SessionList>(&NoParams {})?;
    let running = list
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.blocks)
        .find(|b| b.id == block)
        .map(|b| b.running);
    match running {
        Some(true) => {}
        // Gone already: it exited between the subscribe and the list, or a
        // call closed it.
        None => {}
        Some(false) => {
            return Err(Failure::Failed(format!("{block} has no running program")));
        }
    }
    let exit = follow_exit(client, r.subscription, &block)?;
    let stdout = if json {
        let mut v = json!({"block": block});
        if let Value::Object(fields) = exit.to_json() {
            v.as_object_mut().expect("an object").extend(fields);
        }
        line(&v)
    } else {
        String::new()
    };
    Ok(Done {
        stdout,
        code: exit.status(),
    })
}

/// Subscribes to exits and closes, of one block or of every block.
fn exits(block: Option<String>) -> SubscribeParams {
    SubscribeParams {
        session: None,
        block,
        kinds: Some(vec![EventKind::ProcessExited, EventKind::BlockClosed]),
    }
}

/// How a program ended.
struct Exit {
    code: Option<i64>,
    signal: Option<i64>,
}

impl Exit {
    /// The status a shell would give: the code, or 128 + the signal.
    fn status(&self) -> u8 {
        match (self.code, self.signal) {
            (Some(code), _) => (code & 0xff) as u8,
            (None, Some(signal)) => (128 + (signal & 0x7f)) as u8,
            (None, None) => 1,
        }
    }

    fn to_json(&self) -> Value {
        let mut v = Map::new();
        if let Some(code) = self.code {
            v.insert("code".into(), code.into());
        }
        if let Some(signal) = self.signal {
            v.insert("signal".into(), signal.into());
        }
        Value::Object(v)
    }
}

/// Reads events until `block`'s program exits.
fn follow_exit(client: &mut Client, subscription: u32, block: &str) -> Result<Exit, Failure> {
    loop {
        let n = client.notification()?;
        let params = n.params.unwrap_or(Value::Null);
        if params["subscription"] != json!(subscription) {
            continue;
        }
        if n.method == Lagged::NAME {
            return Err(Failure::Failed(format!(
                "fell behind the server's events and may have missed {block}'s exit"
            )));
        }
        if n.method != EventNotification::NAME {
            continue;
        }
        let event = &params["event"];
        if event["block"] != json!(block) {
            continue;
        }
        match event["kind"].as_str() {
            Some("process_exited") => {
                return Ok(Exit {
                    code: event["code"].as_i64(),
                    signal: event["signal"].as_i64(),
                });
            }
            Some("block_closed") => {
                return Err(Failure::Failed(format!(
                    "{block} was closed before its program exited"
                )));
            }
            _ => {}
        }
    }
}

// ---- capture ----

#[derive(Args)]
pub struct CaptureArgs {
    /// The block: ID, label, position or ID suffix
    block: String,
    /// Also print up to this many lines of scrollback above the screen, or
    /// `all`
    #[arg(long, short, value_name = "LINES", value_parser = scrollback_lines)]
    scrollback: Option<u32>,
}

fn scrollback_lines(s: &str) -> Result<u32, String> {
    if s == "all" {
        return Ok(u32::MAX);
    }
    s.parse::<u32>()
        .map_err(|_| "must be a number of lines or `all`".into())
}

/// `capture`: the block's text.
pub fn capture(client: &mut Client, json: bool, args: CaptureArgs) -> Result<String, Failure> {
    let r = client.call::<Capture>(&CaptureParams {
        block: args.block,
        scrollback: args.scrollback,
    })?;
    Ok(Output { json }.typed(&r, |r| r.text.clone()))
}

// ---- send ----

#[derive(Args)]
pub struct SendArgs {
    /// The block: ID, label, position or ID suffix
    block: String,
    /// What to type, or - to read it from stdin. It reaches the program as
    /// it is: use --enter to press Enter after it
    #[arg(value_name = "TEXT", allow_hyphen_values = true)]
    text: String,
    /// Press Enter after the text (sends a carriage return)
    #[arg(long, short)]
    enter: bool,
}

impl SendArgs {
    /// The text to type, read from stdin for `-`.
    pub fn text(&self) -> Result<String, Failure> {
        let mut text = if self.text == "-" {
            let mut bytes = Vec::new();
            io::stdin()
                .read_to_end(&mut bytes)
                .map_err(|e| Failure::Usage(format!("cannot read the text from stdin: {e}")))?;
            String::from_utf8(bytes)
                .map_err(|_| Failure::Usage("the text on stdin is not UTF-8".into()))?
        } else {
            self.text.clone()
        };
        if self.enter {
            text.push('\r');
        }
        Ok(text)
    }
}

/// `send`: types `text` into the block, in calls of at most
/// [`MAX_SEND`] bytes. Prints nothing (the result with `--json`).
pub fn send(
    client: &mut Client,
    json: bool,
    args: SendArgs,
    text: &str,
) -> Result<String, Failure> {
    // The first call resolves the target; the rest go to the block it
    // named, even if a position or label would now name another.
    let mut block = args.block;
    let mut rest = text;
    loop {
        let mut cut = rest.len().min(MAX_SEND);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (part, tail) = rest.split_at(cut);
        let r = client.call::<SendText>(&SendTextParams {
            block,
            text: part.to_owned(),
        })?;
        rest = tail;
        if rest.is_empty() {
            return Ok(Output { json }.typed(&r, |_| String::new()));
        }
        block = r.block;
    }
}

// ---- events ----

#[derive(Args)]
pub struct EventsArgs {
    /// Only events about this session: ID, label, position or ID suffix
    #[arg(long, short, conflicts_with = "block")]
    session: Option<String>,
    /// Only events about this block: ID, label, position or ID suffix
    #[arg(long, short)]
    block: Option<String>,
    /// Only events of this kind, such as block_closed (repeat for more)
    #[arg(long = "kind", short, value_name = "KIND", value_parser = event_kind)]
    kinds: Vec<EventKind>,
    /// Stop after this many events
    #[arg(long, short = 'n', value_name = "N")]
    count: Option<u64>,
}

fn event_kind(s: &str) -> Result<EventKind, String> {
    EventKind::from_name(s).ok_or_else(|| {
        let names: Vec<_> = EventKind::ALL.iter().map(|k| k.as_str()).collect();
        format!("unknown kind; one of: {}", names.join(", "))
    })
}

/// `events`: prints each event as it comes, until interrupted, `--count`
/// events, or the server closes the connection.
pub fn events(client: &mut Client, json: bool, args: EventsArgs) -> Result<Done, Failure> {
    let mut kinds = args.kinds;
    kinds.sort();
    kinds.dedup();
    let r = client.call::<Subscribe>(&SubscribeParams {
        session: args.session,
        block: args.block,
        kinds: (!kinds.is_empty()).then_some(kinds),
    })?;
    let mut seen = 0;
    let done = || Ok(String::new().into());
    if args.count == Some(0) {
        return done();
    }
    loop {
        let n = client.notification()?;
        let params = n.params.unwrap_or(Value::Null);
        if params["subscription"] != json!(r.subscription) {
            continue;
        }
        let text = if n.method == EventNotification::NAME {
            seen += 1;
            if json {
                line(&json!({"seq": params["seq"], "event": params["event"]}))
            } else {
                human_event(&params)
            }
        } else if n.method == Lagged::NAME {
            if json {
                line(&json!({"missed": params["missed"]}))
            } else {
                format!("missed {} events\n", params["missed"])
            }
        } else {
            continue;
        };
        let mut stdout = io::stdout().lock();
        match stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
        {
            // The reader stopped (`baud events | head -3`): done.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return done(),
            Err(e) => return Err(Failure::Failed(format!("cannot write the output: {e}"))),
            Ok(()) => {}
        }
        if args.count.is_some_and(|count| seen >= count) {
            return done();
        }
    }
}

/// `seq kind field=value ...`: strings as they are, anything else as JSON.
/// What a field holds is in the `events.event` schema. Titles, status
/// text and paths come from programs, so the line is sanitized: controls
/// and invisible formatting characters (a newline in a title included)
/// show as escapes such as `<U+001B>`, and can't drive the terminal or
/// reorder what it shows.
fn human_event(params: &Value) -> String {
    let event = &params["event"];
    let mut out = format!(
        "{} {}",
        params["seq"],
        event["kind"].as_str().unwrap_or("?")
    );
    // The objects first, outermost first, then the rest by name.
    const FIRST: [&str; 7] = [
        "client",
        "object",
        "from_session",
        "from_window",
        "session",
        "window",
        "block",
    ];
    if let Some(fields) = event.as_object() {
        let mut names: Vec<&String> = fields.keys().filter(|n| *n != "kind").collect();
        names.sort_by_key(|n| (FIRST.iter().position(|f| f == n).unwrap_or(FIRST.len()), *n));
        for name in names {
            match &fields[name] {
                Value::String(s) => out.push_str(&format!(" {name}={s}")),
                other => out.push_str(&format!(" {name}={other}")),
            }
        }
    }
    let mut out = sanitize(&out, usize::MAX);
    out.push('\n');
    out
}

fn value<T: Serialize>(r: &T) -> Value {
    serde_json::to_value(r).expect("results serialize to JSON")
}

fn line(v: &Value) -> String {
    let mut s = v.to_string();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::human_event;
    use serde_json::json;

    #[test]
    fn human_events_escape_what_programs_wrote() {
        let line = human_event(&json!({
            "subscription": 1,
            "seq": 7,
            "event": {
                "kind": "title_changed",
                "block": "b1",
                "title": "a\u{1b}]0;x\u{7}b\u{9b}2J\nc\u{202e}d",
            },
        }));
        assert_eq!(
            line,
            "7 title_changed block=b1 \
             title=a<U+001B>]0;x<U+0007>b<U+009B>2J<U+000A>c<U+202E>d\n"
        );
        // JSON values are escaped too: serde_json leaves DEL and C1 as
        // they are.
        let line = human_event(&json!({
            "seq": 8,
            "event": {"kind": "status_changed", "block": "b1", "changes": [{"msg": "x\u{7f}\u{85}"}]},
        }));
        assert!(
            !line.contains('\u{7f}') && !line.contains('\u{85}'),
            "{line:?}"
        );
        assert!(line.contains("<U+007F><U+0085>"), "{line:?}");
    }
}
