//! `baud pair`: lets one new device enroll its key with the server, and
//! `baud pair join`: this machine as that new device.
//!
//! `baud pair` opens a pairing (`devices.pair`), shows its link as a QR
//! code and as text and its code as twelve words, and waits until a device
//! has used it or it has ended. The pairing belongs to this connection, so
//! stopping the command closes it.
//!
//! `baud pair join` reads the link, or the words for a server whose address
//! it was given, from the terminal or stdin, never from the command line,
//! which other users can see in the process list. With `--host` there is
//! nothing to type: it opens the pairing itself, through ssh (or over the
//! network, for a server this machine has paired with before), and joins
//! it.

use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal, Write as _};

use baud_client_core::pairing::{
    self, Address, Code, Invitation, JoinError, Joined, Link, PairError, WORDS,
};
use baud_client_core::servers::{Servers, is_valid_name};
use baud_client_core::status;
use baud_proto::methods::client::{PairingEnded, PairingEndedParams, PairingOutcome};
use baud_proto::methods::devices::{DevicesPair, DevicesPairParams, DevicesPairResult};
use baud_proto::methods::{Framing, ServerNotification};
use clap::{Args, Subcommand};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::Serialize;

use crate::cli::{Output, write_stdout};
use crate::client::{Client, Target};
use crate::failure::Failure;

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct PairArgs {
    #[command(flatten)]
    offer: OfferArgs,
    #[command(subcommand)]
    end: Option<PairCommand>,
}

#[derive(Args)]
struct OfferArgs {
    /// What the device may do: full, input, read-only,
    /// session:<uuid>:read-only or session:<uuid>:input
    #[arg(long, short, default_value = "full")]
    scope: String,
    /// A name for the device [default: what it calls itself]
    #[arg(long, short)]
    label: Option<String>,
    /// Where the device can reach this server: HOST[:PORT]. May be given up
    /// to 8 times [default: the listener's addresses]
    #[arg(long = "address", short, value_name = "ADDRESS")]
    addresses: Vec<String>,
}

#[derive(Subcommand)]
enum PairCommand {
    /// Pair this machine with a server, from the link or the words that
    /// `baud pair` shows there (read from the terminal or stdin). With
    /// --host, do both ends at once through ssh
    Join(JoinArgs),
}

#[derive(Args)]
pub struct JoinArgs {
    /// The server's address, HOST[:PORT], to pair with the 12 words. Leave
    /// it out to paste the link
    address: Option<String>,
    /// What to call the server here [default: what it calls itself]
    #[arg(long, short)]
    name: Option<String>,
    /// What the server should call this machine [default: its host name]
    #[arg(long, short)]
    label: Option<String>,
    /// With --host: what this machine may do there [default: full]
    #[arg(long, short)]
    scope: Option<String>,
}

impl PairArgs {
    /// The arguments of `pair join`, if that is what this is.
    pub fn join(&self) -> Option<&JoinArgs> {
        match &self.end {
            Some(PairCommand::Join(args)) => Some(args),
            None => None,
        }
    }
}

/// The verbs that need the server that pairs: `pair`, and `pair join` with
/// `--host`.
pub fn run(target: &Target, json: bool, args: PairArgs) -> Result<String, Failure> {
    match args.join() {
        Some(join) => join_through(target, json, join),
        None => offer(target, json, args.offer),
    }
}

// ---- The server's end ----

fn offer(target: &Target, json: bool, args: OfferArgs) -> Result<String, Failure> {
    let (mut client, _) = Client::connect(target, Framing::Frames)?;
    let offer = client.call::<DevicesPair>(&DevicesPairParams {
        scope: args.scope,
        label: args.label,
        addresses: args.addresses,
    })?;
    let out = Output { json };
    write_stdout(&out.typed(&offer, |o| instructions(o, terminal_width())))?;
    if !json && only_loopback(&offer.addresses) {
        let _ = writeln!(
            io::stderr().lock(),
            "baud: note: the server only listens on this machine, so no other device can reach \
             it; start it with --quic-listen 0.0.0.0, or name an address with --address"
        );
    }
    let ended = wait(&mut client)?;
    match (ended.outcome, &ended.device) {
        (PairingOutcome::Paired, Some(_)) => Ok(out.typed(&ended, paired)),
        _ => Err(Failure::Failed(why_ended(&ended))),
    }
}

/// Waits for the pairing's end.
fn wait(client: &mut Client) -> Result<PairingEndedParams, Failure> {
    loop {
        let n = client.notification()?;
        if n.method == PairingEnded::NAME {
            return n
                .server_params::<PairingEnded>()
                .map_err(|e| Failure::Failed(e.message));
        }
    }
}

fn why_ended(ended: &PairingEndedParams) -> String {
    let why = match ended.outcome {
        PairingOutcome::Expired => "the pairing expired: no device used its code in time",
        PairingOutcome::TooManyFailures => {
            "the pairing was closed: too many tries with a wrong code"
        }
        PairingOutcome::Cancelled => "the pairing was closed",
        PairingOutcome::Failed | PairingOutcome::Paired => "pairing failed",
    };
    match &ended.message {
        Some(message) => format!("{why}: {}", clean(message)),
        None => why.to_owned(),
    }
}

/// What a person needs to pair a device, for a terminal `width` columns
/// wide (`None`: not a terminal, so no QR code).
fn instructions(offer: &DevicesPairResult, width: Option<usize>) -> String {
    let mut out = String::new();
    if let Some(width) = width {
        match qr(&offer.link, width) {
            Some(code) => {
                let _ = write!(out, "Scan this with Baud on the new device:\n\n{code}\n");
            }
            None => out.push_str("(This terminal is too narrow for the QR code.)\n\n"),
        }
        out.push_str("Or run `baud pair join` on it and paste this link:\n\n");
    } else {
        out.push_str("Run `baud pair join` on the new device and paste this link:\n\n");
    }
    let _ = writeln!(out, "  {}\n", offer.link);
    let address = offer.addresses.first().map_or("ADDRESS", String::as_str);
    let _ = writeln!(
        out,
        "Or run `baud pair join {address}` and type these words:\n"
    );
    let words: Vec<&str> = offer.words.split(' ').collect();
    for (row, chunk) in words.chunks(4).enumerate() {
        out.push(' ');
        for (i, word) in chunk.iter().enumerate() {
            let _ = write!(out, " {:>2} {word:<9}", row * 4 + i + 1);
        }
        out.truncate(out.trim_end().len());
        out.push('\n');
    }
    let minutes = offer.expires_in.div_ceil(60);
    let _ = writeln!(
        out,
        "\nThe device gets scope {}. This works once, for {minutes} minutes; Ctrl-C cancels it.",
        offer.scope
    );
    out
}

fn paired(ended: &PairingEndedParams) -> String {
    let Some(d) = &ended.device else {
        return String::new();
    };
    let mut out = format!(
        "\npaired {} ({}, scope {})\n",
        clean(&d.label),
        d.fingerprint,
        d.scope
    );
    if let Some(digits) = &ended.confirmation {
        let _ = writeln!(
            out,
            "The device shows {digits}. If yours shows something else, someone else got in: run \
             `baud devices revoke {}`",
            d.fingerprint
        );
    }
    out
}

fn only_loopback(addresses: &[String]) -> bool {
    addresses
        .iter()
        .all(|a| Address::parse(a, pairing::DEFAULT_PORT).is_ok_and(|a| a.is_loopback()))
}

/// The terminal's width, if stdout is one.
fn terminal_width() -> Option<usize> {
    let stdout = io::stdout();
    if !stdout.is_terminal() {
        return None;
    }
    let size = rustix::termios::tcgetwinsize(&stdout).ok()?;
    // Some terminals don't know their size.
    Some(if size.ws_col == 0 {
        80
    } else {
        usize::from(size.ws_col)
    })
}

/// `text` as a QR code of half blocks, two modules a character: black on
/// white whatever the terminal's colors are, since many scanners don't read
/// an inverted code. `None` if it is wider than `width`.
fn qr(text: &str, width: usize) -> Option<String> {
    /// The quiet zone the standard asks for around the code.
    const QUIET: i32 = 4;
    const BLACK_ON_WHITE: &str = "\x1b[38;5;16;48;5;231m";
    let code = QrCode::encode_text(text, QrCodeEcc::Low).ok()?;
    let (from, to) = (-QUIET, code.size() + QUIET);
    if usize::try_from(to - from).ok()? > width {
        return None;
    }
    let mut out = String::new();
    for y in (from..to).step_by(2) {
        out.push_str(BLACK_ON_WHITE);
        for x in from..to {
            // Outside the code every module is white.
            out.push(match (code.get_module(x, y), code.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    Some(out)
}

// ---- The new device's end ----

/// What `pair join` prints with `--json`.
#[derive(Serialize)]
struct JoinedJson {
    /// What the server is called here.
    name: String,
    /// The server's host key, and its fingerprint.
    key: String,
    fingerprint: String,
    addresses: Vec<String>,
    /// This machine as the server knows it.
    device: String,
    label: String,
    scope: String,
    confirmation: String,
}

/// `pair join` with a link or words.
pub fn join(args: &JoinArgs, json: bool) -> Result<String, Failure> {
    if args.scope.is_some() {
        return Err(Failure::Usage(
            "--scope is chosen on the server, by `baud pair`; it goes here only with --host".into(),
        ));
    }
    check_name(args)?;
    let address = match &args.address {
        Some(text) if Link::looks_like(text) => {
            return Err(Failure::Usage(
                "don't put the link on the command line, where other users can see it: run \
                 `baud pair join` alone and paste it"
                    .into(),
            ));
        }
        Some(text) => Some(
            Address::parse(text, pairing::DEFAULT_PORT)
                .map_err(|e| Failure::Usage(format!("{text:?}: {e}")))?,
        ),
        None => None,
    };
    let stdin = io::stdin();
    let prompt = stdin.is_terminal();
    let invitation = read_invitation(address, &mut stdin.lock(), |text| {
        if prompt {
            let _ = write!(io::stderr().lock(), "{text}");
        }
    })?;
    finish(&invitation, args, json)
}

/// `pair join` with `--host`: opens the pairing there, and joins it.
fn join_through(target: &Target, json: bool, args: &JoinArgs) -> Result<String, Failure> {
    if args.address.is_some() {
        return Err(Failure::Usage(
            "with --host the server tells its own addresses; leave ADDRESS out".into(),
        ));
    }
    check_name(args)?;
    // Kept until the end: the pairing lasts as long as it does.
    let (mut client, _) = Client::connect(target, Framing::Frames)?;
    let offer = client.call::<DevicesPair>(&DevicesPairParams {
        scope: args.scope.clone().unwrap_or_else(|| "full".into()),
        label: None,
        addresses: Vec::new(),
    })?;
    let link: Link = offer
        .link
        .parse()
        .map_err(|e| Failure::Failed(format!("the server gave a bad link: {e}")))?;
    finish(&link.into(), args, json).map_err(|f| match f {
        Failure::Unreachable(e) if only_loopback(&offer.addresses) => Failure::Unreachable(format!(
            "{e} (the server only listens on its own machine; start it with --quic-listen 0.0.0.0)"
        )),
        f => f,
    })
}

fn check_name(args: &JoinArgs) -> Result<(), Failure> {
    match &args.name {
        Some(name) if !is_valid_name(name) => Err(Failure::Usage(format!(
            "invalid server name {name:?}: use 1 to 64 letters, digits, '-', '_' and '.', \
             not starting with '.'"
        ))),
        _ => Ok(()),
    }
}

/// Reads the link, or the words if there is an `address` to use them with.
fn read_invitation(
    address: Option<Address>,
    input: &mut impl BufRead,
    prompt: impl Fn(&str),
) -> Result<Invitation, Failure> {
    prompt(match address {
        None => "Paste the link from `baud pair`: ",
        Some(_) => "Type the 12 words from `baud pair`: ",
    });
    let mut text = String::new();
    loop {
        // Far more than a link or twelve words, so that a file sent here by
        // mistake isn't read whole.
        if text.len() > 2 * baud_proto::pairing::MAX_LINE {
            return Err(Failure::Usage("that is too long for a pairing link".into()));
        }
        let n = io::Read::take(&mut *input, 4096)
            .read_line(&mut text)
            .map_err(|e| Failure::Usage(format!("cannot read from stdin: {e}")))?;
        let words = pairing::count_words(&text);
        // The words may come on several lines.
        if n == 0 || Link::looks_like(&text) || (address.is_none() && words > 0) || words >= WORDS {
            break;
        }
    }
    if Link::looks_like(&text) {
        let link: Link = text.parse().map_err(|e| Failure::Usage(format!("{e}")))?;
        let mut invitation = Invitation::from(link);
        if let Some(address) = address
            && !invitation.addresses.contains(&address)
        {
            invitation.addresses.insert(0, address);
        }
        return Ok(invitation);
    }
    let Some(address) = address else {
        return Err(Failure::Usage(
            "that isn't a pairing link (it starts with baud://pair?). To use the 12 words, give \
             the server's address: baud pair join ADDRESS"
                .into(),
        ));
    };
    Ok(Invitation {
        addresses: vec![address],
        host: None,
        code: Code::from_words(&text).map_err(|e| Failure::Usage(format!("{e}")))?,
    })
}

fn finish(invitation: &Invitation, args: &JoinArgs, json: bool) -> Result<String, Failure> {
    let servers = Servers::of_this_user().map_err(|e| Failure::Failed(e.to_string()))?;
    let label = args.label.clone().unwrap_or_else(pairing::this_device);
    let joined =
        pairing::join(&servers, invitation, &label, args.name.as_deref()).map_err(|e| match e {
            JoinError::Pair(PairError::Connect(_)) => Failure::Unreachable(e.to_string()),
            JoinError::Label(_) => Failure::Usage(e.to_string()),
            e => Failure::Failed(e.to_string()),
        })?;
    let Joined {
        server,
        paired,
        device,
    } = joined;
    let result = JoinedJson {
        name: server.name,
        key: paired.host.to_openssh(),
        fingerprint: paired.host.fingerprint().to_string(),
        addresses: server.addresses.iter().map(ToString::to_string).collect(),
        device: device.to_string(),
        label: paired.label.as_str().to_owned(),
        scope: paired.scope.to_string(),
        confirmation: paired.confirmation.to_string(),
    };
    Ok(Output { json }.typed(&result, |r| {
        format!(
            "paired with {} ({}) at {}\n\
             This machine is {} there, with scope {}. Its number is {}: `baud pair` shows the \
             same one.\n\
             Use it with --host: baud --host {} session list\n",
            r.name, r.fingerprint, r.addresses[0], r.label, r.scope, r.confirmation, r.name
        )
    }))
}

/// Text from the server or the new device, fit for a terminal.
fn clean(text: &str) -> String {
    status::sanitize(text, 300)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "baud://pair?v=1&a=192.168.1.5:19200\
                        &k=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&c=AAAAAAAAAAAAAAAAAAAAAA";
    const TWELVE: &str = "legal winner thank year wave sausage worth useful legal winner thank \
                          yellow";

    fn read(address: Option<&str>, text: &str) -> Result<Invitation, Failure> {
        let address = address.map(|a| Address::parse(a, pairing::DEFAULT_PORT).unwrap());
        read_invitation(address, &mut text.as_bytes(), |_| {})
    }

    #[test]
    fn reads_a_link_or_words() {
        let i = read(None, &format!("\n{LINK}\nmore")).unwrap();
        assert!(i.host.is_some());
        assert_eq!(i.addresses[0].to_string(), "192.168.1.5:19200");
        let i = read(Some("desk"), LINK).unwrap();
        assert_eq!(i.addresses[0].to_string(), "desk:19200");
        assert_eq!(i.addresses.len(), 2);
        // On one line, or one word a line. It stops at the twelfth, which
        // on a terminal is all that comes.
        for words in [
            TWELVE.to_owned(),
            TWELVE.replace(' ', "\n"),
            format!("{TWELVE}\nmore"),
            format!("{}\nmore", TWELVE.replace(' ', "-")),
            format!("{}\nmore", TWELVE.replace(' ', ", ")),
        ] {
            let i = read(Some("desk"), &words).unwrap();
            assert!(i.host.is_none());
            assert_eq!(i.code.to_words().as_str(), TWELVE);
        }
        for (address, text) in [
            (None, ""),
            (None, TWELVE),
            (None, &LINK[..60]),
            (Some("desk"), ""),
            (Some("desk"), "legal winner"),
            (Some("desk"), &TWELVE.replace("yellow", "zoo")),
        ] {
            let Err(Failure::Usage(e)) = read(address, text) else {
                panic!("{text:?} was read")
            };
            // The code isn't repeated.
            assert!(!e.contains("AAAA") && !e.contains("legal"), "{e}");
        }
        let long = "x".repeat(100_000);
        assert!(read(Some("desk"), &long).is_err());
    }

    fn offer() -> DevicesPairResult {
        DevicesPairResult {
            link: LINK.into(),
            words: TWELVE.into(),
            addresses: vec!["192.168.1.5:19200".into()],
            fingerprint: "SHA256:x".into(),
            scope: "full".into(),
            expires_in: 300,
        }
    }

    #[test]
    fn instructions_show_every_way_in() {
        let text = instructions(&offer(), None);
        assert!(text.contains(LINK) && !text.contains('▀'), "{text}");
        assert!(text.contains("baud pair join 192.168.1.5:19200"), "{text}");
        assert!(
            text.contains(" 1 legal") && text.contains("12 yellow"),
            "{text}"
        );
        assert!(text.contains("for 5 minutes"), "{text}");
        assert!(instructions(&offer(), Some(80)).contains('▀'));
        assert!(instructions(&offer(), Some(20)).contains("too narrow"));
    }

    /// Every line of the code has the same width, the quiet zone is white,
    /// and the first finder pattern is where it should be.
    #[test]
    fn the_qr_code_is_drawn_whole() {
        let code = qr(LINK, 80).unwrap();
        let rows: Vec<Vec<char>> = code
            .lines()
            .map(|l| {
                let l = l.strip_prefix("\x1b[38;5;16;48;5;231m").unwrap();
                l.strip_suffix("\x1b[0m").unwrap().chars().collect()
            })
            .collect();
        let width = rows[0].len();
        assert_eq!(rows.len(), width.div_ceil(2));
        assert!(rows.iter().all(|r| r.len() == width));
        assert!(rows[..2].iter().flatten().all(|&c| c == ' '));
        assert!(rows.iter().all(|r| r[..4].iter().all(|&c| c == ' ')));
        let finder = |row: usize| rows[row][4..11].iter().collect::<String>();
        assert_eq!(finder(2), "█▀▀▀▀▀█");
        assert_eq!(finder(3), "█ ███ █");
        assert_eq!(finder(4), "█ ▀▀▀ █");
        assert_eq!(finder(5), "▀▀▀▀▀▀▀");
    }
}
