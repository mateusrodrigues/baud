# Linux

`baud-gtk`, Baud's Linux app: a GTK 4 and libadwaita shell over the shared
client core (`baud-client-core`) and renderer (`baud-render`). It is the
start of #43: one window, one pane.

## What it does so far

- Connects to the Baud server on this computer (its local socket, as
  `baud` finds it) and opens a session: the one named on the command line,
  else the first there is, else a new one. The window closes when the
  session does.
- Shows the focused pane of the session's active window, drawn by the
  shared renderer, with the program's title as the window's.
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
- Resizing the window resizes the session's windows on the server.
- Shows a lost connection in place, never as a dialog: a banner while it
  reconnects (what is typed meanwhile is sent once it's back) or is
  offline, with Retry Now. Refused input shows as a toast.
- Follows the desktop: its monospace font setting and text scaling, its
  dark style (Baud Night, else Baud Day), and the screen's scale factor.
- Puts what a program copies (OSC 52) on the clipboard.

Not yet: tabs, the sidebar of sessions and hosts, splits (a window with
several panes shows the focused one), program status badges and
notifications (below), preferences, remote servers, the preedit shown in
the pane, the screen read to assistive technology, and Flatpak packaging.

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

## How a pane is drawn

GTK 4.14 gives a widget no surface of its own for wgpu, so the pane is
drawn offscreen with the shared renderer on any adapter wgpu finds (a
software one such as lavapipe included), read back, and handed to GTK as a
memory texture, which GTK composites with the window. Only frames with
something new are drawn. Handing GTK the GPU texture itself as a dmabuf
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
