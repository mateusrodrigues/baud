//! What the session picker lists for what the person typed: which
//! sessions, tabs and actions match, in which groups and order. The widget
//! that shows it is in `picker`.

use baud_client_core::session::Session;
use baud_client_core::status::{StatusState, Summary, state_label};
use baud_client_core::{BlockId, WindowId};

use crate::host::ServerId;
use crate::names;
use crate::sidebar::Place;

/// The most tabs listed at once: a word that is in every title says
/// nothing about which one is meant.
const MAX_TABS: usize = 20;

/// A server, by the name the person knows it by, and its sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub sessions: Vec<SessionEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionEntry {
    place: Place,
    name: String,
    /// The window that asks shows it already.
    current: bool,
    status: Option<Summary>,
    /// The title of the tab on screen.
    shows: String,
    tabs: Vec<TabEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabEntry {
    id: WindowId,
    name: String,
    status: Option<Summary>,
}

/// The program status in a session, and in each of its tabs.
#[derive(Clone, Debug, Default)]
pub struct SessionStatus {
    pub session: Option<Summary>,
    pub tabs: Vec<Option<Summary>>,
}

impl Server {
    /// `current` is the session on screen where the person searches.
    pub fn new(
        server: &ServerId,
        name: String,
        sessions: &[Session],
        status: Vec<SessionStatus>,
        current: Option<&Place>,
    ) -> Self {
        let status = status
            .into_iter()
            .chain(std::iter::repeat_with(SessionStatus::default));
        let sessions = sessions
            .iter()
            .enumerate()
            .zip(status)
            .map(|((at, s), status)| {
                let place = Place {
                    server: server.clone(),
                    session: s.id.clone(),
                };
                let shown = s.windows.iter().find(|w| w.id == s.active_window);
                let tab_status = status.tabs.into_iter().chain(std::iter::repeat(None));
                SessionEntry {
                    name: names::session(s, at),
                    current: current == Some(&place),
                    place,
                    status: status.session,
                    shows: shown.map(names::window).unwrap_or_default(),
                    tabs: s
                        .windows
                        .iter()
                        .zip(tab_status)
                        .map(|(w, status)| TabEntry {
                            id: w.id.clone(),
                            name: names::window(w),
                            status,
                        })
                        .collect(),
                }
            })
            .collect();
        Self { name, sessions }
    }
}

/// An action the picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionEntry {
    /// With its group: "win.new-tab".
    pub name: String,
    pub title: String,
    pub icon: &'static str,
    /// Its shortcut, as GTK writes it for people.
    pub shortcut: String,
    /// Listed before anything is typed.
    pub common: bool,
}

/// What choosing a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Go to a session, and to the pane in it that needs the person.
    Session(Place, Option<BlockId>),
    Tab(Place, WindowId),
    /// Do an action, by its name with its group.
    Action(String),
}

impl Target {
    /// Whether it is the same row as `other`, which may have been made
    /// before something changed.
    pub fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Session(a, _), Self::Session(b, _)) => a == b,
            _ => self == other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    NeedsYou,
    Sessions,
    Tabs,
    Actions,
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs You",
            Self::Sessions => "Sessions",
            Self::Tabs => "Tabs",
            Self::Actions => "Actions",
        }
    }
}

/// A row of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub group: Group,
    pub target: Target,
    pub name: String,
    /// After the name: where it is and what it is doing.
    pub detail: String,
    /// Of what runs there. Actions have none.
    pub state: Option<StatusState>,
    /// An action's.
    pub icon: Option<&'static str>,
    pub shortcut: String,
    /// It is where the person is.
    pub current: bool,
}

impl Item {
    /// The row in words, for whoever can't see the icon.
    pub fn words(&self) -> String {
        // An idle program says no more than none.
        let state = self.state.filter(|s| *s != StatusState::Idle);
        [
            Some(self.name.as_str()),
            state.map(state_label),
            Some(self.detail.as_str()).filter(|d| !d.is_empty()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// The rows for `query`, in the order they are shown. With nothing typed
/// that is every session and the common actions.
pub fn search(query: &str, servers: &[Server], actions: &[ActionEntry]) -> Vec<Item> {
    let words = fold(query);
    let words: Vec<&str> = words.split_whitespace().collect();
    // One server isn't shown, so nor is it searched: there is nothing to
    // tell apart.
    let several = servers.len() > 1;

    let mut needs_you = Vec::new();
    let mut sessions = Vec::new();
    let mut tabs = Vec::new();
    for server in servers {
        let place = several.then_some(server.name.as_str());
        for s in &server.sessions {
            if let Some(rank) = rank(&words, &s.name, place.as_slice()) {
                let blocked = s
                    .status
                    .as_ref()
                    .filter(|x| x.state == StatusState::Blocked);
                let item = Item {
                    group: match blocked {
                        Some(_) => Group::NeedsYou,
                        None => Group::Sessions,
                    },
                    target: Target::Session(s.place.clone(), blocked.map(|x| x.block.clone())),
                    name: s.name.clone(),
                    detail: detail([place, None], s.status.as_ref(), &s.shows),
                    state: Some(s.status.as_ref().map_or(StatusState::Idle, |x| x.state)),
                    icon: None,
                    shortcut: String::new(),
                    current: s.current,
                };
                match blocked {
                    Some(_) => needs_you.push((rank, item)),
                    None => sessions.push((rank, item)),
                }
            }
            // Every session has tabs: they are there for who looks for one.
            let around: Vec<&str> = std::iter::once(s.name.as_str()).chain(place).collect();
            for t in s.tabs.iter().filter(|_| !words.is_empty()) {
                let Some(rank) = rank(&words, &t.name, &around) else {
                    continue;
                };
                // Words that name the session alone have found it.
                if rank == Rank::Elsewhere {
                    continue;
                }
                let item = Item {
                    group: Group::Tabs,
                    target: Target::Tab(s.place.clone(), t.id.clone()),
                    name: t.name.clone(),
                    detail: detail([Some(s.name.as_str()), place], t.status.as_ref(), ""),
                    state: Some(t.status.as_ref().map_or(StatusState::Idle, |x| x.state)),
                    icon: None,
                    shortcut: String::new(),
                    current: false,
                };
                tabs.push((rank, item));
            }
        }
    }
    let mut found = Vec::new();
    for a in actions {
        let rank = match words.is_empty() {
            true => a.common.then_some(Rank::Start),
            false => rank(&words, &a.title, &[]),
        };
        let Some(rank) = rank else { continue };
        let item = Item {
            group: Group::Actions,
            target: Target::Action(a.name.clone()),
            name: a.title.clone(),
            detail: String::new(),
            state: None,
            icon: Some(a.icon),
            shortcut: a.shortcut.clone(),
            current: false,
        };
        found.push((rank, item));
    }

    let mut all = Vec::new();
    for (group, most) in [
        (needs_you, usize::MAX),
        (sessions, usize::MAX),
        (tabs, MAX_TABS),
        (found, usize::MAX),
    ] {
        let mut group: Vec<(Rank, Item)> = group;
        // Stable: what matches as well keeps the order it has elsewhere.
        group.sort_by_key(|(rank, _)| *rank);
        all.extend(group.into_iter().take(most).map(|(_, item)| item));
    }
    all
}

/// The row to start on: the best match, or with nothing typed the first
/// that goes somewhere else.
pub fn first(query: &str, items: &[Item]) -> usize {
    if !query.trim().is_empty() {
        return 0;
    }
    items.iter().position(|i| !i.current).unwrap_or(0)
}

/// How well a name matches, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// The name starts with the first word typed.
    Start,
    /// A word in it does.
    Word,
    /// It is somewhere in the name.
    Inside,
    /// Only what is around it matches: its server, its session.
    Elsewhere,
}

/// Every word has to be somewhere, in the name or around it; the best of
/// the words found in the name says how well it matches.
fn rank(words: &[&str], name: &str, around: &[&str]) -> Option<Rank> {
    let name = fold(name);
    let around: Vec<String> = around.iter().map(|a| fold(a)).collect();
    if words.is_empty() {
        return Some(Rank::Start);
    }
    let mut best = Rank::Elsewhere;
    for word in words {
        let found = name
            .match_indices(word)
            .map(|(at, _)| match name[..at].chars().next_back() {
                None => Rank::Start,
                Some(c) if !c.is_alphanumeric() => Rank::Word,
                Some(_) => Rank::Inside,
            })
            .min();
        match found {
            Some(rank) => best = best.min(rank),
            None if around.iter().any(|a| a.contains(word)) => {}
            None => return None,
        }
    }
    Some(best)
}

/// Upper and lower case are the same to whoever searches.
fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// "devbox · tests · 62%": where it is, then what its program says, else
/// `otherwise`.
fn detail(places: [Option<&str>; 2], status: Option<&Summary>, otherwise: &str) -> String {
    let mut parts: Vec<String> = places.into_iter().flatten().map(str::to_owned).collect();
    if let Some(s) = status.filter(|s| s.state != StatusState::Idle) {
        let progress = s.progress.filter(|_| s.state == StatusState::Working);
        parts.push(match (&s.app, &s.caption) {
            (Some(app), Some(caption)) => format!("{app}: {caption}"),
            (None, Some(caption)) => caption.clone(),
            // How far it is says that it works.
            (Some(app), None) if progress.is_some() => app.clone(),
            (Some(app), None) => format!("{app} {}", says(s.state)),
            (None, None) => state_label(s.state).to_owned(),
        });
        if let Some(p) = progress {
            parts.push(format!("{p}%"));
        }
        if s.blocked_blocks > 1 {
            parts.push(format!("{} panes need you", s.blocked_blocks));
        }
    } else if !otherwise.is_empty() {
        parts.push(otherwise.to_owned());
    }
    parts.join(" · ")
}

/// A state after the program's name.
fn says(state: StatusState) -> &'static str {
    match state {
        StatusState::Blocked => "needs you",
        StatusState::Error => "failed",
        StatusState::Working => "is working",
        StatusState::Done => "is done",
        StatusState::Idle => "is idle",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::tests::a_session;
    use baud_client_core::status::IdPath;

    fn status(state: StatusState, app: Option<&str>, caption: Option<&str>) -> Option<Summary> {
        Some(Summary {
            state,
            block: "block:9".into(),
            id: IdPath::root(),
            app: app.map(str::to_owned),
            kind: None,
            progress: None,
            caption: caption.map(str::to_owned),
            blocked_blocks: usize::from(state == StatusState::Blocked),
        })
    }

    /// A server with these sessions: their label, their tabs' titles and
    /// their status.
    fn server(name: &str, sessions: &[(&str, &[&str], Option<Summary>)]) -> Server {
        let status = sessions
            .iter()
            .map(|(_, _, status)| SessionStatus {
                session: status.clone(),
                tabs: Vec::new(),
            })
            .collect();
        let sessions: Vec<Session> = sessions
            .iter()
            .map(|(label, tabs, _)| a_session(label, Some(label), tabs))
            .collect();
        let here = place(name, "here");
        Server::new(
            &here.server,
            name.to_owned(),
            &sessions,
            status,
            Some(&here),
        )
    }

    fn place(server: &str, session: &str) -> Place {
        Place {
            server: ServerId::Paired(server.to_owned()),
            session: session.into(),
        }
    }

    fn servers() -> Vec<Server> {
        let asks = status(
            StatusState::Blocked,
            Some("claude"),
            Some("Edit terraform/main.tf?"),
        );
        vec![
            server(
                "devbox",
                &[
                    ("api-server", &["server", "tests"], None),
                    ("infra-migration", &["claude"], asks),
                ],
            ),
            server(
                "This computer",
                &[
                    ("scratch", &["zsh"], None),
                    ("server-notes", &["vim"], None),
                ],
            ),
        ]
    }

    fn actions() -> Vec<ActionEntry> {
        let entry = |name: &str, title: &str, common| ActionEntry {
            name: name.to_owned(),
            title: title.to_owned(),
            icon: "",
            shortcut: String::new(),
            common,
        };
        vec![
            entry("win.new-tab", "New Tab", true),
            entry("win.close-tab", "Close Tab", false),
        ]
    }

    fn found(query: &str) -> Vec<(Group, String)> {
        search(query, &servers(), &actions())
            .into_iter()
            .map(|i| (i.group, i.name))
            .collect()
    }

    fn names(query: &str) -> Vec<String> {
        found(query).into_iter().map(|(_, n)| n).collect()
    }

    #[test]
    fn with_nothing_typed_every_session_is_there_and_what_needs_you_leads() {
        assert_eq!(
            found("  "),
            [
                (Group::NeedsYou, "infra-migration".to_owned()),
                (Group::Sessions, "api-server".to_owned()),
                (Group::Sessions, "scratch".to_owned()),
                (Group::Sessions, "server-notes".to_owned()),
                (Group::Actions, "New Tab".to_owned()),
            ]
        );
    }

    #[test]
    fn a_host_finds_its_sessions_but_not_all_their_tabs() {
        assert_eq!(names("DEV"), ["infra-migration", "api-server"]);
        assert_eq!(names("dev api"), ["api-server"]);
        assert!(names("dev scratch").is_empty());
    }

    #[test]
    fn a_tab_is_found_by_its_title_and_narrowed_by_its_session() {
        assert_eq!(names("tests"), ["tests"]);
        assert_eq!(names("api tests"), ["tests"]);
        assert!(names("scratch tests").is_empty());
        let items = search("tests", &servers(), &[]);
        assert_eq!(items[0].detail, "api-server · devbox");
        let Target::Tab(there, _) = &items[0].target else {
            panic!("{:?}", items[0].target);
        };
        assert_eq!(there, &place("devbox", "api-server"));
    }

    #[test]
    fn a_name_that_starts_with_it_comes_first() {
        assert_eq!(names("server"), ["server-notes", "api-server", "server"]);
        assert_eq!(names("close"), ["Close Tab"]);
        // Characters that take more bytes in lower case, and none at all.
        assert!(names("İ\u{301}").is_empty());
    }

    #[test]
    fn a_blocked_session_goes_to_the_pane_that_asks() {
        let items = search("infra", &servers(), &[]);
        assert_eq!(
            items[0].target,
            Target::Session(place("devbox", "infra-migration"), Some("block:9".into()))
        );
        assert_eq!(
            items[0].words(),
            "infra-migration, needs you, devbox · claude: Edit terraform/main.tf?"
        );
        // It is the same row once that pane has its answer.
        let after = Target::Session(place("devbox", "infra-migration"), None);
        assert!(after.is_same(&items[0].target));
        assert!(!after.is_same(&Target::Action("win.new-tab".to_owned())));
    }

    #[test]
    fn one_server_isnt_named() {
        let mut working = status(StatusState::Working, None, Some("tests"));
        if let Some(s) = &mut working {
            s.progress = Some(62);
        }
        let mut bundling = status(StatusState::Working, Some("vite"), None);
        if let Some(s) = &mut bundling {
            s.progress = Some(5);
        }
        let one = [server(
            "This computer",
            &[
                ("api", &["x"], working),
                (
                    "docs",
                    &["x"],
                    status(StatusState::Done, Some("make"), None),
                ),
                ("web", &["x"], bundling),
                (
                    "quiet",
                    &["notes"],
                    status(StatusState::Idle, Some("vim"), None),
                ),
            ],
        )];
        for word in ["this", "computer", "c"] {
            let found = search(word, &one, &[]);
            assert!(found.iter().all(|i| i.name.contains(word)), "{word}");
        }
        let details: Vec<String> = search("", &one, &[])
            .into_iter()
            .map(|i| i.detail)
            .collect();
        assert_eq!(
            details,
            ["tests · 62%", "make is done", "vite · 5%", "notes"]
        );
    }

    #[test]
    fn it_starts_on_a_session_the_person_isnt_in() {
        let one = [server(
            "This computer",
            &[("here", &["x"], None), ("there", &["x"], None)],
        )];
        assert_eq!(first("", &search("", &one, &[])), 1);
        assert_eq!(first("here", &search("here", &one, &[])), 0);
        assert_eq!(first("", &[]), 0);
    }

    #[test]
    fn a_word_in_every_title_lists_only_so_many_tabs() {
        let titles: Vec<String> = (0..50).map(|n| format!("zsh {n}")).collect();
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let one = [server("This computer", &[("a", &titles, None)])];
        assert_eq!(search("zsh", &one, &[]).len(), MAX_TABS);
    }
}
