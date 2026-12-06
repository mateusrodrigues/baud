# Pane size policy and minimum block size

Covers issues #30 (pane size policy for multiple clients) and #123 (minimum
block size in cells). It records what is built in `crates/server/src/model/`
and what is still open.

## What is settled

A pane has one size, so a window has one size in cells, shared by every
client that shows it. The default policy: **the most recently active client
sets the size**. Clients of another size letterbox (or scale). The policy is
configurable. This matches #30 and the plan's wire protocol section. The plan
doesn't list it under Decisions yet, so it should be added there.

## What is built

- `Size { cols, rows }` in cells. `Window::size()` holds the size the policy
  last set. New sessions start at `DEFAULT_WINDOW_SIZE` (80x24, as tmux
  does), and new windows take their session's size.
- Clients report their viewport with `Model::set_client_size` (`None` while
  hidden). `Model::touch_client` marks activity, and `attach` counts as
  activity too. Under `SizePolicy::LatestActive`, the latest active client
  with a known size sets the size of all of its session's windows. If no
  attached client has a size, windows keep their last size.
  `Model::take_resized()` drains the windows whose size changed.
- `Layout::cells(size)` turns ratios into whole cells. Each split rounds its
  ratio, then moves the divider as little as needed for both sides to get
  their minimum. The server computes these rects, and they are the sizes for
  the blocks' PTYs.
- `MIN_BLOCK` (2x1) bounds every block:
  - `split` and `move_block` fail with `LayoutError::NoSpace { block,
    orientation, have, need }` and change nothing. The message reads, for
    example, "no space to split block:…: it has 3 columns and needs at
    least 4".
  - `resize` and `set_divider` clamp so that each side of the moved split
    keeps its subtree's minimum, however deep that subtree is.
- A window smaller than its layout's minimum is laid out at
  `effective_size = max(size, layout.min_size())`. Ratios are never
  rewritten, so the proportions come back when the window grows again.
- Focus moves (`Model::focus_direction`) use `Layout::cell_neighbor`, which
  finds the block across an edge in the cells as laid out. Rounding and the
  minimum can make cell adjacency differ from the ratios', so the
  ratio-based `Layout::neighbor` is kept as it was but no longer drives
  focus.
- `MIN_RATIO` (0.05) still applies.

## Open for #30

1. **What counts as activity.** Built: attach, plus whatever the runtime
   passes to `touch_client`. A size report alone is not activity.
   *Recommend:* keyboard, paste and mouse input, attach, and window resizes
   the user makes. Not automatic size reports, such as a backgrounded phone
   rotating.
2. **Which other policies to offer.** `SizePolicy` is `#[non_exhaustive]`
   with only `LatestActive`, and `policy_size` is one `match`, so adding one
   is a few lines.

   | Policy | Gain | Cost |
   |---|---|---|
   | Latest active (default) | The client you are using gets native size | Others letterbox; size flips when you switch devices |
   | Smallest | Every client shows the whole window | A phone shrinks the desktop for everyone |
   | Largest | Nothing is cropped on big screens | Small clients must scale or pan |
   | Fixed `Size` | Stable size for scripts and CI | Nobody gets native size |

   *Recommend:* latest active, smallest and fixed, set in server config.
3. **Where it's configured.** The plan's risks table mentions a per-session
   override. *Recommend:* a server-wide default plus a per-session override.
   Per-window doesn't make sense because all of a session's windows share a
   size. Today the policy lives on `Model` and isn't serialized.
4. **Letterbox or scale.** This is client side. *Recommend:* a client larger
   than the window letterboxes it, centered, on the theme background. A
   client smaller than the window scales down to a readable floor, then pans.
5. **Clients on different windows.** The model has one active window per
   session, so every client of a session shows the same window, and sizing
   all of a session's windows together is consistent with that. If clients
   later get independent views, the size would need to become per window.

## Open for #123

1. **The minimum, and whether it's configurable.** Built: the constant
   `MIN_BLOCK = 2x1`. *Recommend:* keep it fixed for 1.0. It only bounds
   geometry and isn't meant as a usable size.
2. **A window that shrinks below its layout's minimum.** Options:
   - (a) Clamp ratios: this rewrites the layout and loses the proportions.
   - (b) Lay out at the minimum and let the small client letterbox: built.
   - (c) Allow undersized blocks: this gives PTYs 0 or 1 columns and brings
     back the precision issue.

   *Recommend (b),* because it is the same letterboxing every other smaller
   client already gets. Dragging a divider while the window is undersized is
   clamped to what fits at the effective size. The choice is made in one
   place, `Layout::effective_size`.
3. **Snapshots with undersized blocks.** The window size is now persisted
   (snapshots without it get the default), and any layout with valid ratios
   lays out at its own minimum. So no snapshot is undersized in cells.
   *Recommend:* accept these snapshots with no repair. Focus moves work on
   whole cells, so tiny fractions in a hand-edited snapshot can't confuse
   them either. Layouts that would need more than `u16::MAX` cells in either
   direction are rejected (`LayoutError::TooLarge`) on load and on
   ratio-only splits, so the effective size can always give every block its
   minimum.
4. **Divider cells** (new). `DIVIDER_CELLS = 0`, because graphical clients
   draw dividers between cells. A text client that draws borders would want
   1, but that changes every PTY size for every client. *Recommend:* 0, and
   decide this with the text client. The cell math handles 1: with it, the
   randomized invariant test still passes. Only tests with hard-coded sizes
   would need new numbers.

## What the protocol will need (#10 / #24)

No messages are added here.

- Client to server: a viewport size report (`cols`, `rows`, or null when
  hidden), on the high-priority stream with input. Input implies activity.
- Server to client: each window's size and effective size, and per-block cell
  rects, in layout snapshots and updates. Clients should use the server's
  rects and not re-derive them with their own rounding. The event bus (#18)
  needs a "window resized" event, fed from `take_resized`.
- Errors: `NoSpace` maps to an application JSON-RPC error carrying `block`,
  `orientation`, `have` and `need`. The CLI prints the `Display` text and
  exits with an ordinary failure status, not 3, which means ambiguous.
- Later: a resize step in cells (like tmux `resize-pane -R 5`) next to the
  fractional `resize`.
- Config: the size policy, server-wide and per session.

## Compatibility notes for sibling work

- Persistence (#17): `Window` gains `size`, which defaults when missing, so
  older snapshots still load. `Client` gains an optional `size`, left out
  when `None`. Layout serialization is unchanged.
- `Layout::split`, `resize` and `set_divider` gain a `size: Option<Size>`
  argument (`None` checks ratios only). `LayoutError` gains `NoSpace`.
  `Model` method signatures are unchanged, but `attach` now counts as
  activity.
