# baud-render

Baud's terminal renderer: it draws a pane's screen with
[wgpu](https://wgpu.rs) (Vulkan or GL on Linux, Metal on Apple platforms,
DX12 on Windows), the part inside the pane that looks the same on every
client. Shells embed it; it doesn't open windows.

## How a shell uses it

1. Make a `Renderer` on its wgpu device, for the texture format it draws
   into, with a `FontConfig` (families, size in logical pixels, the scale
   factor, ligatures) and a `Theme`.
2. Report the pane's size in cells: `Renderer::grid_size(width, height)`
   for its size in device pixels. `Renderer::metrics()` is the cell size.
3. Each frame, fill a `baud_vt::StyledScreen` from the pane's terminal
   (`Terminal::styled_screen`, with how far the person has scrolled back)
   and draw it: `Renderer::draw` into a texture view in a pass of its own,
   or `prepare` and then `render` into the shell's own render pass. A
   `View` says where the grid goes (`origin`: padding, a letterboxed grid
   centred, a panned one), whether the pane has focus, the cursor's blink
   phase, and the selection.

The frame covers the whole target, background included. Redraw when the
pane's output changes, the cursor blinks, focus or the selection changes;
rows whose text didn't change aren't shaped again.

On Linux the GTK shell (#43) passes the desktop's monospace font
(`org.gnome.desktop.interface monospace-font-name`) as the family and its
size converted to pixels.

## What's inside

- `font`: fonts found with [fontique](https://github.com/linebender/parley),
  which asks the platform: fontconfig on Linux and the BSDs (loaded at run
  time, so builds need no fontconfig headers), CoreText, DirectWrite,
  Android's system fonts. The families asked for, then the system's
  monospace font; bold and italic faces, synthesized (emboldened, slanted)
  when the family has none. A character the font lacks falls back to the
  fonts the platform suggests for its script; emoji to the emoji font. The
  cell size comes from the regular face: the widest printable ASCII
  advance, and ascent plus descent plus line gap.
- `shape`: each row is cut into runs of cells that share a font and face,
  shaped with [swash](https://github.com/dfrg/swash), so ligatures (`liga`,
  `calt`) work; each glyph lands on the cell its cluster starts in, and the
  cursor's cell is a run of its own. Shaped rows are cached by content for
  as long as consecutive frames show them.
- `raster` and `atlas`: glyphs rasterized with swash (hinted coverage
  masks; color outlines and bitmaps for emoji) into two atlas textures that
  double in size when a frame fills them. Curly, dotted and dashed
  underlines are drawn as one-cell sprites, so they join up.
- `renderer`: one pipeline of instanced quads (solid, mask, color) in one
  draw call: backgrounds (runs of one color merged), text, decorations,
  the cursor. Colors are resolved through the theme here, so a theme
  change needs no new screen. sRGB targets get the same colors as plain
  ones.
- `theme`: `Theme`, with Baud Night (the default) and Baud Day from the
  design system's `term-*` and `ansi-*` tokens. The theme file format and
  starter set are #40.
- `headless`: a device on any adapter, software ones included, and
  rendering into a texture read back as RGBA, for tests and the example.

## Not yet

- Procedural box drawing and block elements: they come from the font, so
  lines can show seams where a font's glyph doesn't fill the cell.
- Text blink (SGR 5) draws steady; hyperlink hover; images (sixel, kitty).
- The program's own palette changes (OSC 4, 10, 11, 12): replays don't
  carry them, and the theme wins.
- Subpixel (LCD) antialiasing; per-glyph subpixel positioning.
- One renderer draws one pane: panes don't share an atlas.
- IME preedit and accessibility, which belong to the shells (#47).

## Running it

```sh
# Tests: GPU ones skip without an adapter; set BAUD_REQUIRE_GPU=1 to fail
# instead. On Linux without a GPU, Mesa's lavapipe works
# (mesa-vulkan-drivers on Debian and Ubuntu).
cargo test -p baud-render

# Render a sample (colors, styles, ligatures, wide characters, emoji) or
# any captured output to a PNG; its options are at the top of
# examples/render_png.rs.
cargo run -p baud-render --example render_png -- out.png --font "JetBrains Mono"
script -q -c 'ls --color=always' /dev/null > ls.out
cargo run -p baud-render --example render_png -- out.png --input ls.out
```

`--features ghostty` runs the example's terminal on libghostty-vt (needs
Zig, see `crates/vt/README.md`).
