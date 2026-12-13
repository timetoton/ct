# ct

A small, kitty-like terminal emulator written in Rust. Everything is drawn on
the CPU with `softbuffer`: glyphs are rasterized by `fontdue`, and the
scrollbar is just pixels like the rest of the window. No GPU, no
compositor-specific helpers, no large terminal-framework dependency.

It aims to be a comfortable daily terminal while staying well under 20 MB of
resident memory with a full scrollback.

## Features

- Truecolor (24-bit) and 256-color SGR, bold, dim, italic, underline,
  strikethrough, reverse video, and hidden text.
- Wide characters (CJK, emoji), combining marks, and click-through-safe
  wide-cell handling.
- Scrollback (2000 lines by default) with a CPU-drawn scrollbar.
- Primary/alternate screen, window title (`OSC 0/2`), bracketed paste,
  focus reporting, origin mode, insert mode, scroll regions.
- Mouse reporting (X10, button-motion, any-motion, SGR 1006), wheel
  scrolling, and Shift+mouse to bypass mouse reporting.
- Copy/paste through `xclip` or `xsel`, with an internal clipboard fallback
  when neither is installed. Selections auto-copy to PRIMARY on release,
  middle-click pastes PRIMARY.
- Shell integration: runs `$SHELL` as a login shell, or any command with
  `-e` / `ct command ...`.
- Automatic kitty theme import: colors are read from
  `~/.config/kitty/current-theme.conf` when present, then overridden by
  `~/.config/ct/ct.conf`.
- Font auto-detection (JetBrains Mono, then a monospace font reported by
  `fc-match`, then common system font paths).
- Ctrl+Shift font zoom, cursor blinking, window resize with scrollback
  preservation.

## Build

```sh
cargo build --release
```

The binary is `target/release/ct`. At runtime it needs an X11 display
(`DISPLAY`). Only X11 is enabled for `winit`/`softbuffer`.

## Usage

```sh
ct                     # login shell
ct -e htop             # run a command
ct -- vim file.txt     # same
ct --size 18 --scrollback 8000
```

Options:

| Option | Meaning |
| --- | --- |
| `-e, -- COMMAND...` | Run `COMMAND` instead of the login shell |
| `--config PATH` | Use `PATH` instead of `~/.config/ct/ct.conf` |
| `--font PATH` | Font file (TrueType/OpenType) |
| `--size PX` | Font size in pixels (default 14) |
| `--scrollback N` | Scrollback lines (default 2000, `0` disables) |
| `--padding PX` | Inner window padding (default 6) |
| `-h, --help` | Show help |
| `-V, --version` | Print version |

## Keys

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+C` | Copy selection to CLIPBOARD |
| `Ctrl+Shift+V`, `Shift+Insert` | Paste CLIPBOARD |
| Middle click | Paste PRIMARY |
| Drag | Select text (auto-copies to PRIMARY) |
| Double/triple click | Select word / line |
| `Shift+PgUp` / `Shift+PgDn` | Scroll one page |
| `Ctrl+Shift+Up/Down` | Scroll one line |
| `Ctrl+Shift+Home/End` | Scroll to top / bottom |
| Mouse wheel | Scroll (or arrow keys in full-screen apps) |
| `Ctrl+Shift+Plus` / `Minus` / `0` | Zoom in / out / reset |
| `Ctrl+Shift+Q` | Quit |

## Configuration

Create `~/.config/ct/ct.conf`. Both `key value` and `key = value` lines are
accepted; `#` starts a comment. Colors are `#rrggbb`.

```conf
# Font
font = /usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf
font_size = 14
padding = 6
scrollback = 2000

# Shell (space-separated; defaults to $SHELL as a login shell)
# shell = /bin/bash

# Colors
background = #f5f5f5
foreground = #1c1c1c
cursor = #1c1c1c
selection_background = #c8d0e0
selection_foreground = #1c1c1c
scrollbar_track = #e4e4e4
scrollbar_thumb = #a0a0a0
```

Any of kitty's `color0` … `color15` names are also understood when they
appear in `current-theme.conf`, so an existing kitty color scheme is picked
up automatically.

For fonts, `font_family` can be used instead of `font`; it is resolved with
`fc-match`, e.g. `font_family = JetBrains Mono`.

## Notes and limitations

- Rendering is CPU-only and synchronous. Glyphs are cached after first use;
  a full scrollback of wide text is still only a few megabytes because cells
  are packed into 12 bytes.
- Long lines are truncated (not reflowed) when the window becomes narrower.
  Shrinking the window moves rows above the cursor into scrollback so the
  prompt stays visible.
- Only X11 is supported. Clipboard access is delegated to `xclip`/`xsel`.
- No tabs, ligatures, sixel/kitty graphics, or hyperlinks yet.
