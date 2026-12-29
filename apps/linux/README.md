# Linux

`baud-gtk`, Baud's Linux app: a GTK 4 and libadwaita shell over the shared
client core (`baud-client-core`) and renderer (`baud-render`). It is the
start of #43: one window on one session, with its tabs and panes.

## What it does so far

- Connects to the Baud server on this computer (its local socket, as
  `baud` finds it) and opens a session: the one named on the command line,
  else the first there is, else a new one. The window closes when the
  session does.
- Shows each window of the session as a tab, titled with its label or its
  program's title, and the window's panes where the server lays them out,
  drawn by the shared renderer.
- Opens and closes tabs and panes, splits a pane to the right or down, and
  moves dividers, dragged or from the keyboard. Which tab is active and
  which pane has focus are the server's: every client of the session goes
  along, and this one goes there at once rather than wait for the answer.
  Closing a tab with several panes asks first.
- Has a shortcut for all of that, with Ctrl+Shift as every app shortcut
  has; the main menu lists them, and a right click on a pane has the
  common ones.
- Sends typing to it: keys by scan code (so the kitty keyboard protocol
  sees the physical key on every layout) with the layout's text, through
  the input method (IBus, Fcitx, dead keys).
- Selects text with the pointer: a drag by character, a double click by
  word, a triple click by line, with Ctrl a rectangle, and Shift+click
  selects from the last click or moves the end of the selection. Dragging
  past the top or bottom scrolls.
  The selection follows its text and goes when a program writes over it.
  Ctrl+Shift+C copies it and Ctrl+Shift+V pastes; a middle click pastes
  what was last selected, unless the desktop turns that off.
- Sends the mouse to programs that ask for it (Shift selects there
  instead); otherwise the wheel, Shift+Page Up and Shift+Page Down scroll
  back. New output doesn't move a view that is scrolled back.
- Resizing the window resizes the session's windows on the server. A tab
  opened or split by another client doesn't: the size stays with the client
  the server fits windows to.
- Shows a lost connection in place, never as a dialog: a banner while it
  reconnects (what is typed meanwhile is sent once it's back) or is
  offline, with Retry Now. Refused input shows as a toast.
- Follows the desktop: its monospace font setting and text scaling, its
  dark style (Baud Night, else Baud Day), and the screen's scale factor.
- Puts what a program copies (OSC 52) on the clipboard.

Not yet: the sidebar of sessions and hosts, moving tabs (the protocol has no
call for it, so they can't be dragged) and naming them, scaling a window
sized for another client, program status badges and notifications (below),
preferences, remote servers, the preedit shown in the pane, the screen
read to assistive technology, and Flatpak packaging.

## Running it

It needs the GTK 4 and libadwaita development files: GTK 4.14 and
libadwaita 1.5 (GNOME 46, as Ubuntu 24.04 has) or later.

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev   # Debian, Ubuntu
sudo dnf install gtk4-devel libadwaita-devel     # Fedora
cargo run -p baud-server &
cargo run -p baud-gtk                    # or: cargo run -p baud-gtk -- SESSION
```

`--server NAME` picks another local server, as `baud --server` does.
Feature `ghostty` runs the panes' terminals on libghostty-vt, as the app
will ship. On other platforms the crate builds to a stub, so the
workspace still builds there.

## Where the panes go

The server lays blocks out in whole cells with nothing between them. On
screen each pane has 4 pixels of padding around its text and there is a line
between two panes, so every column (or row) that has a divider moves what is
past it along by 9 pixels (`layout`). That room comes out of the viewport the
app reports: the tab with the most dividers decides, as every window of a
session has one size, and changing tabs must not resize programs.

A tab's panes are watched from the first time it is shown and stay watched,
so going back to it is instant and keeps where it was scrolled to.

## How a pane is drawn

GTK 4.14 gives a widget no surface of its own for wgpu, so the pane is
drawn offscreen with the shared renderer on any adapter wgpu finds (a
software one such as lavapipe included), read back, and handed to GTK as a
memory texture, which GTK composites with the window. Only frames with
something new are drawn. The panes of a window share one renderer, with its
fonts and glyph atlas (`canvas`). Handing GTK the GPU texture itself as a dmabuf
(which GTK 4.14 takes) would save the copy.

## Program status, for the shell

The logic is in `baud-client-core`'s `status` module; the shell only draws
it and calls the platform. When the shell exists (#67 left this part for
it), it should:

- Feed each status event to a `StatusModel` (one per server connection),
  and every `StatusUpdate` it returns to a `Notifier`. Feed block moves and
  closes, session and window labels and the host name too.
- Draw the design system's StatusIndicator from `block_summary`,
  `window_summary` (tab indicators on `AdwTabPage`) and `session_summary`
  (sidebar rows), with `Summary::accessible_label` as the accessible name.
- Tell the `Notifier` and a `ViewTracker` which pane is focused in a
  visible, active window (`None` when the window is hidden, unfocused or the
  screen locks), pass it every `StatusUpdate` too (`ViewTracker::on_update`),
  and arm a GLib timeout for `ViewTracker::deadline`.
- Carry out `NotifyAction`s with `GNotification`:
  `g_application_send_notification` with the `NotificationId` as the id,
  the headline as title and the origin as body, priority `HIGH` for
  `Urgency::Interrupt` and `LOW` for `Quiet`, a default action that focuses
  the pane, and `g_application_withdraw_notification` for `Withdraw`.
- Pass a monotonic time (`g_get_monotonic_time`, as a `Duration` since
  start-up) to every call that takes `now`.
