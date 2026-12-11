# 2idraw

A small, stylish terminal painting app with a pico-8-inspired 16-color palette.

In a terminal with the [kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/)
(kitty, Ghostty) you paint on a **pixel canvas**: real screen pixels, a
pixel-precise pointer and round brushes from 1 to 64 px. Everywhere else — and
inside tmux/screen — each terminal cell holds two pixels (half-block
rendering). The mode is picked at startup by asking the terminal;
`2idraw --no-graphics` forces half-blocks.

```
cargo run --release
```

Or install the `2idraw` binary to `~/.cargo/bin`:

```
cargo install --path .
```

## Controls

**Mouse** — left click/drag paints, right click/drag erases, wheel changes
brush size (on the pixel canvas the brush outline follows the pointer). Click the sidebar to pick tools and colors. With the select tool,
drag to marquee a region; drag inside the selection to move its pixels.
Middle-drag pans the view.

The canvas never shrinks: if the terminal gets smaller, the drawing overflows
the visible area and you pan around it (the title shows the `@ x,y` offset).

**Keyboard**

| Key | Action |
|-----|--------|
| `b` `e` `f` `i` `m` | brush / eraser / fill / color picker / select (`Tab` cycles) |
| `1`–`8`, `[` `]` | select / cycle color |
| `+` `-` | brush size (1–4; 1–64 px on the pixel canvas) |
| arrows + `space` | move pixel cursor and apply tool (with a selection: nudge it). Pixel canvas: a step is one cell wide, `Ctrl`+arrows move 1 px |
| `y` / `p` | copy selection / paste at cursor |
| `d` / `Del` | delete selection contents |
| `Esc` | deselect (quits when nothing is selected) |
| `c` | color picker: edit the selected palette slot — HSV square + hue bar + RGBA sliders (`Tab` cycles focus, arrows adjust, mouse drags); alpha renders translucent and exports to PNG. Pixels drawn with that slot recolor live |
| `a` | ASCII-art export (one character per terminal cell): live preview overlay, `Enter` saves `paintings/ascii-NN.txt` |
| `u` / `r` | undo / redo |
| `x` | clear canvas |
| `Shift`+arrows | pan the view |
| `s` | save as `paintings/painting-NN.png` (8× scale; 1:1 on the pixel canvas; folder is gitignored) |
| `U` | self-update when new commits are on `origin` (pull + reinstall + restart) |
| `?` | help overlay |
| `q` / `Esc` | quit |
