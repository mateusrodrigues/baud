# Linux

`baud-gtk`, Baud's Linux app: a GTK 4 and libadwaita shell over the shared
client core (`baud-client-core`) and renderer (`baud-render`). It is the
window of #43: a sidebar with the server's sessions, and the tabs and panes
of the one the window shows.

## What it does so far

- Connects to the Baud server on this computer (its local socket, as
  `baud` finds it) and opens a session: the one named on the command line,
  else the first there is, else a new one.
- Connects to every server this computer has paired with (`baud pair`),
  over the network and without ssh (below).
- Lists the servers' sessions in a sidebar, each with what it is doing, and
  switches between them (below).
- Finds sessions, tabs and actions in a search popover (below).
- Shows each window of the session as a tab, titled with its label or its
  program's title, and the window's panes where the server lays them out,
  drawn by the shared renderer.
- Opens and closes tabs and panes, splits a pane to the right or down, and
  moves dividers, dragged or from the keyboard. Which tab is active and
  which pane has focus are the server's: every client of the session goes
  along, and this one goes there at once rather than wait for the answer.
  Closing a tab with several panes asks first.
- Moves a tab, dragged along the bar or from the keyboard, and gives it a
  name; a right click on a tab has both. The order is the server's as well.
  A tab can't be dragged off the bar.
- Has a shortcut for all of that, with Ctrl+Shift as every app shortcut
  has; the main menu lists them, and a right click on a pane has the
  common ones.
- Sends typing to it: keys by scan code (so the kitty keyboard protocol
  sees the physical key on every layout) with the layout's text, through
  the input method (IBus, Fcitx, dead keys), whose text shows at the
  cursor while it is being composed (below).
- Lets screen readers read the screen, the cursor's line and new output
  (below).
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
- Shows how the connection is in the panes themselves, never as a dialog
  (below).
- Follows the desktop: its monospace font setting and text scaling, its
  dark style (Baud Night, else Baud Day), and the screen's scale factor.
- Puts what a program copies (OSC 52) on the clipboard.
- Has preferences (Ctrl+Shift+comma, or the main menu), which also pair
  devices (below).
- Shows on each tab what its programs report, and notifies when one is
  blocked (below).

Not yet: servers reached through ssh, scaling a window sized for another
client, and Flatpak packaging.

## Installing it

The `baud-gtk` package, a deb and an rpm, has the app with its launcher entry;
`baud` has the server it shows. [packaging/linux](../../packaging/linux) has
how to install and upgrade both from the latest build of `main`.

## Building it

It needs the GTK 4 and libadwaita development files: GTK 4.14 and
libadwaita 1.5 (GNOME 46, as Ubuntu 24.04 has) or later.

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev   # Debian, Ubuntu
sudo dnf install gtk4-devel libadwaita-devel     # Fedora
cargo run -p baud-server &
cargo run -p baud-gtk                    # or: cargo run -p baud-gtk -- SESSION
```

`--server NAME` picks another local server, as `baud --server` does, and
`--host NAME` opens the window on a server this computer has paired with.
Launched while it is running, the app opens the window in the process that
is there: close its windows first to try a new build.
Feature `ghostty` runs the panes' terminals on libghostty-vt, as the app
will ship. On other platforms the crate builds to a stub, so the
workspace still builds there.

## The sidebar

A row for each session on the server, in the server's order: its label, or
else its number, over what it is doing, which is what its program says (OSC
7501) or else the title of its active tab. The icon is the design system's
StatusIndicator for the most urgent program in the session; at the end of
the row is "needs you", "error", the progress, or how many tabs it has.

- Clicking a row shows the session in this window. Ctrl+Shift+Alt+Page Down
  and Page Up go to the next and the previous one, and Ctrl+Shift+L puts
  the keyboard in the list: arrows and Enter, F2 to rename, Escape to go
  back.
- The menu of a row opens the session in a window of its own, renames it or
  closes it, asking first if it has several panes. Two windows can show the
  same session.
- Ctrl+Shift+N makes a new session and goes there.
- When the session a window shows closes, the window goes to a neighbour
  that no other window shows, and closes if there is none.
- Ctrl+Shift+B, or the button in the header bar, hides the sidebar and
  shows it. That is kept in `$XDG_CONFIG_HOME/baud/gtk.ini`. While it is
  hidden, the button has a mark if another session needs the person.
- In a narrow window the sidebar is hidden until asked for, and lies over
  the panes.

What it lists comes from a connection the app has to each server, attached
to no session (`host`), which notifications use as well. A window's own
connection is for the session it shows.

## Paired servers

`baud pair` on a server, then *Add Host* in the preferences or `baud pair
join` here, pair this computer with it. From then on the app connects to it
while it is open, directly over QUIC. The preferences and `baud hosts` list
those servers and forget one.

- Each server has a heading in the sidebar with its sessions under it: this
  computer first, then the paired ones in the order they were paired. The +
  next to a heading makes a session there; Ctrl+Shift+N makes one on the
  server the window shows.
- Clicking a session on another server moves the window there: what was
  typed before is still sent, and the window connects to the new server.
- The app follows the saved servers (`servers.json`), so one that is paired
  with or forgotten while it runs appears or goes by itself, and pairing
  again brings an offline one back. A window that shows a forgotten server
  keeps it until it goes elsewhere.
- A server that can't be reached says "reconnecting…" by its heading and is
  tried again. One that doesn't trust this computer any more, or has
  another host key, is "offline", and is not tried again by itself; the
  heading's tooltip and the window say why.
- A notification about a program on a paired server names the server, and
  clicking it goes there.

## The session picker

Ctrl+Shift+K, the search button over the sidebar or "Go to Session…" in the
main menu opens a search popover over the panes. With nothing typed it
lists the sessions a program is blocked in, then the others, then the
common actions. Typing narrows that down and also finds tabs, by their
title, and every other action of the app, with its shortcut.

- Every word typed has to be in the name or in what it belongs to: a tab's
  session, or the server once there are several. Names that start with a
  word come first, then those with a word that does.
- The keyboard stays in the search field: Up, Down, Page Up and Page Down
  move the selection, which screen readers are told, and Enter goes there.
  A session under "Needs You" opens on the pane that asks.
- Ctrl+Enter opens it in a window of its own.
- Escape, Ctrl+Shift+K or a click elsewhere closes it, and the keyboard is
  back in the pane.
- The list follows the server while it is open, and the selection stays on
  its row.

What matches, and in which order, is decided in `search`, without GTK;
`picker` is the popover. An action added to `menus` is in the picker too.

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

With a fractional scale factor (Wayland) the pane is drawn at the screen's
own pixels and placed on whole ones, so text stays sharp. GTK picks Wayland
or X11 by itself; `GDK_BACKEND=x11` or `=wayland` forces one.

## Input methods

Keys go to GTK's input method first, releases included, and only what it
leaves reaches the program: IBus answers a key late and then sends it
again, so a key counts as pressed only once it really goes to the program.
What is being composed (`compose`) is laid over the screen at the cursor by
the client core (`preedit`), with the input method's underlines and
colours; the program sees nothing until it is committed. Candidate windows
open at the cursor. A click, or the pane changing, commits or drops what was
being composed, as the input method decides.

A key's scan code names it, except where the desktop's layout made another
key of it (Caps Lock as Escape) or where the keyboard is virtual and its scan
codes mean nothing (on-screen keyboards): there the key symbol does.

IBus 1.5.29 (Ubuntu 24.04) loses the message that hides composed text in
GTK 4 apps. The app hides it itself once it is committed, but text dropped
with Escape can stay on screen until the next key; later versions of IBus
don't have the bug.

## Screen readers

A pane is a terminal to AT-SPI, named after its program's title, and gives
it the text on the screen with the cursor, the selection and the styles
(`reader`, through GTK's `GtkAccessibleText`). The model is the client
core's (`reading`): wrapped rows read as one line, and each change of the
screen becomes the smallest edits, so a screen reader hears the new output
of a screen that scrolled and not the screen again. What is being typed is
told at once, and output at most every 150 ms. Text above the screen is read
by scrolling to it.

GTK 4.14 has no way to say where on screen a character is, so a magnifier
can't follow the cursor; GTK 4.16 has. On GNOME 46 with Wayland, Orca isn't
told of key presses in GTK 4 apps, so it speaks what is typed and printed
but not the character that Backspace or an arrow key reaches; on X11 it does.

## The connection

A pane whose screen is old keeps showing it, dimmed, with a small chip in
its corner (`connection`, the design system's ConnectionState):

- "Catching up" once its screen has been on its way for a second.
- "Reconnecting to this computer · input queued" from when the connection is
  lost until the pane has its screen again. What is typed meanwhile is sent
  then, in order.
- "Offline · input paused" after 30 seconds of that. The app keeps trying;
  Retry Now, or Ctrl+Shift+R, does at once. Typing is refused, and the chip
  shakes to say so (without animations its border stands out). Why there is
  no connection is in the tooltip, or in the chip itself when trying again
  won't help until the person does something.

In a narrow pane the chip says less. A window that never got a connection
has no panes to show it in, and says so in its middle.

The core drops what was queued if the server restarted or once the client is
offline; a toast says that some typing was lost.

## Preferences

An Adwaita preferences dialog (`prefs`), after the LinuxPrefs design, open in
one window at a time. A choice holds at once, in every window, and is kept in
`$XDG_CONFIG_HOME/baud/gtk.ini` (`settings`), which has what the person can
choose here and whether they hid the sidebar:

- General: whether programs may copy to the clipboard, and whether closing a
  tab or a session with several panes asks first.
- Appearance: the terminal theme (Baud Night and Baud Day, following the
  desktop unless one is chosen), the font (the desktop's monospace font, or
  any monospace family at a size) and ligatures. The windows themselves
  always follow the desktop.
- Hosts & Devices (`hosts`): the servers this computer has paired with
  (`baud_client_core::servers`, shared with the CLI), which *Remove* forgets,
  and its key; the devices
  that may connect to the server here, which can be revoked. *Show QR Code*
  lets a new device in, as `baud pair` does, and *Add Host* makes this
  computer the new device, as `baud pair join` does (`pair`). Without the
  server's network listener there are no devices, and it says so.
- Notifications (below).

The page of hosts and devices has a connection of its own, for as long as the
dialog is open; a pairing code stops working when its page closes. It is
about the server on this computer, also when the window shows another one.

## Program status

What programs report about themselves (OSC 7501, or OSC 9;4 progress) shows
on the tab they run in: a spinner while one works, with its percentage after
the title, and an icon once it is blocked, has failed or is done. The most
urgent of a tab's panes speaks for it, and the tooltip says it in words.
The icons and their colours are the design system's StatusIndicator, as
symbolic icons and a stylesheet built into the program (`data`, `badge`);
the spinner is the platform's. An idle program shows nothing.

A blocked program also sends a desktop notification, unless its pane is the
one with the focus in the active window. Clicking it goes to the pane, in
the window that shows its session or else in the one used last. The notification goes when
the program has its answer, when the pane is seen, or when the app closes.
At most one per session comes in a minute, and three in all: past that, the
badge has to do. Programs that finish or fail notify, quietly, only if
the person turns that on in the preferences; notifications for blocked ones
can be turned off there.

The rules are the client core's (`status`), and it applies them: the shell
says which pane is looked at (`Client::set_viewing`), shows and withdraws
what `Event::Notify` says, and the core tells the server when a pane has
been seen, which clears "done" and "error" for every client. The app does
that on its one connection per server (`host`), so notifications come once however many windows are open, and
from sessions that no window shows.

GNOME shows notifications only from apps it knows, by their desktop entry.
The package has it. For a build from source without the package, install it
next to the program, and remove it before installing the package, which it
would hide:

```sh
cargo build --release -p baud-gtk
install -Dm755 target/release/baud-gtk ~/.local/bin/baud-gtk
install -Dm644 -t ~/.local/share/icons/hicolor/scalable/apps \
  apps/linux/data/icons/scalable/apps/io.github.mateusrodrigues.Baud.svg
mkdir -p ~/.local/share/applications
sed "s|^Exec=.*|Exec=$HOME/.local/bin/baud-gtk|" \
  apps/linux/data/io.github.mateusrodrigues.Baud.desktop \
  > ~/.local/share/applications/io.github.mateusrodrigues.Baud.desktop
```

Other desktops need nothing. A tab and a notification don't say which of
several panes is the blocked one; clicking the notification goes there.
Answering from the notification comes with quick replies (#68).
