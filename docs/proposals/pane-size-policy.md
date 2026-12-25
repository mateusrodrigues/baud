# Pane size policy and minimum block size

Covers issues #30 (pane size policy for multiple clients) and #123 (minimum
block size in cells). The questions both issues left open have been decided
as below. The model in `crates/server/src/model/` implements the server side;
the client side is noted where it applies.

## Size policy (#30)

A pane has one size, so a window has one size in cells, shared by every
client that shows it. All of a session's windows share that size.

- **Policies.** `SizePolicy` has three variants:
  - `LatestActive`, the default: the most recently active client sets the
    size.
  - `Smallest`: each dimension's minimum across attached clients, so every
    client shows the whole window.
  - `Fixed(Size)`: always that size, whoever is attached, for scripts, CI
    and recordings.

  "Largest" isn't offered until clients scale well, and is a few lines to add
  later.
- **What counts as activity.** Attaching, and input the user sends:
  keystrokes, pastes, mouse clicks and scrolls in a pane. The runtime calls
  `Model::touch_client` for input. A size report counts only when the user
  caused it, such as by dragging a desktop window:
  `set_client_size(.., SizeCause::User)`. Automatic reports don't count
  (`SizeCause::Automatic`): rotation, an on-screen keyboard, a window
  getting focus. Focus alone isn't activity, so glancing at another device
  doesn't take the size from the one being typed on.
- **Configuration.** The server has a default, from its config
  (`Model::set_default_size_policy`). A session can override it
  (`Model::set_session_size_policy`). The override is saved with the session.
  The default isn't saved, because it comes from config. A fixed default
  applies to new sessions from the start. Per window doesn't fit, because a
  session's windows share a size. Per client doesn't either, because two
  clients' preferences could conflict.
- **No size yet.** If no attached client has a size (under `LatestActive`
  or `Smallest`), windows keep their last size. New sessions start at
  `DEFAULT_WINDOW_SIZE` (80x24), and new windows take their session's size.
  `Model::take_resized()` drains the windows whose size changed.
- **Ties.** Among clients with the same activity (as after a restore), the
  most recently connected one wins.
- **Letterbox or scale (client side).** A client larger than the window
  draws it at its real size, centered, on the theme background. A smaller
  client scales the font down to a readable floor (about 70%), then pans,
  following the cursor. On a phone, a one-tap "take over size" action counts
  as activity.

## Minimum block size (#123)

- **The minimum.** `MIN_BLOCK` is 2x1, fixed and not configurable. It only
  keeps layouts from collapsing into slivers; it isn't meant as a usable
  pane size.
- **Splits and moves.** `split` and `move_block` fail with
  `LayoutError::NoSpace { block, orientation, have, need }` and change
  nothing. The message reads, for example, "no space to split block:…: it has
  3 columns and needs at least 4".
- **Dividers.** `resize` and `set_divider` clamp so that each side of the
  moved split keeps its subtree's minimum, however deep that subtree is.
- **Cells.** `Layout::cells(size)` turns ratios into whole cells: each split
  rounds its ratio, then moves the divider as little as needed for both sides
  to get their minimum. The server computes these rects. They are the sizes
  for the blocks' PTYs, and focus moves (`Layout::cell_neighbor`) use them.
  The ratio-based `Layout::neighbor` is kept as it was.
- **A window smaller than its layout.** It is laid out at
  `effective_size = max(size, layout.min_size())`, and the small client
  letterboxes like any other small client. Ratios are never rewritten, so
  the proportions come back when the window grows. Dragging a divider while
  undersized stores a ratio that fits the small size.
- **Snapshots.** These are accepted with no repair: every valid layout can
  be drawn at its own minimum. Layouts that would need more than `u16::MAX`
  cells either way are rejected (`LayoutError::TooLarge`), on load and on
  ratio-only splits.
- **Divider cells.** `DIVIDER_CELLS = 0`: graphical clients draw dividers
  between cells. A terminal-based client should draw borders over the panes'
  edges rather than take a column, so PTY sizes match on every device.
  Revisit if such a client needs otherwise. The cell math handles 1.
- `MIN_RATIO` (0.05) still applies.

## What the protocol will need (#10 / #24)

No messages are added here. #195 added them: `session.attach` and
`session.detach`, the viewport frame, the resized frame, `effective_size`
in window listings, and `data` on `no_space` and the new `too_large`. See
`spec/data-plane.md` ("Pane size") and `spec/control-plane.md` ("Sizes
and attaching"). The list below is what this proposal asked for.

- **Client to server:** a viewport size report (`cols`, `rows`, or null when
  hidden) with a `user_initiated` flag (`SizeCause`), on the high-priority
  stream with input. Input implies activity.
- **Server to client:** each window's size and effective size, and per-block
  cell rects, in layout snapshots and updates. Clients use the server's rects
  rather than their own rounding.
- **Events:** the event bus (#18) needs a "window resized" event, fed from
  `take_resized`.
- **Settings:** a session setting for its size policy override (e.g.
  `baud session set size-policy smallest`), and the server default in
  config.
- **Errors:** `NoSpace` and `TooLarge` map to application JSON-RPC errors
  carrying their fields. The CLI prints the `Display` text and exits with an
  ordinary failure status, not 3, which means ambiguous.
- **Later:** a resize step in cells (like tmux `resize-pane -R 5`) next to
  the fractional `resize`.

## Compatibility notes for sibling work

- **Persistence (#17):**
  - `Window` gains `size`, which defaults when missing.
  - `Session` gains an optional `size_policy`, left out when `None`.
  - `Client` gains an optional `size`.

  Older snapshots still load, and layout serialization is unchanged.
  Connected clients probably shouldn't be persisted at all: they are live
  connections.
- **`Layout` API:**
  - `split`, `resize` and `set_divider` take a `size: Option<Size>`
    argument (`None` checks ratios only).
  - `LayoutError` gains `NoSpace` and `TooLarge`.
- **`Model` API:**
  - The existing method signatures are unchanged.
  - `attach` now counts as activity.
  - `set_client_size` takes a `SizeCause`.
