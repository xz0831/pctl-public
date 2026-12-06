# Terminals

The pctl app draws in your terminal and uses a few things the terminal may or may not do. This page says what each terminal does and what pctl does about it. It lists only what was tried.

## What is whose

| | The terminal | pctl |
|---|---|---|
| Drawing, colours, wide characters | yes | uses 24-bit colour |
| Copy to the clipboard | OSC 52, if it supports it | uses a local clipboard command first; sends OSC 52 only as a supported-terminal fallback |
| Desktop notifications | OSC 777, if it supports it | writes OSC 777, and also runs `notify-send` on a local Linux desktop |
| Selection by `Shift`+drag, `ctrl+shift+c` | yes (the terminal's own) | never takes `Shift`+mouse |
| Korean and other input methods | draws the composing text | keeps the real cursor on the agent's cursor, so the composing text appears there |
| Right button, some keys | may keep them | double-click and the `ctrl+b` prefix cover them |

## Copying

A drag in an app cell, or Copy in the document reader, uses the same routing:

1. On a local desktop it tries a clipboard command: macOS uses pbcopy; Linux uses wl-copy with WAYLAND_DISPLAY, or xclip/xsel with DISPLAY. The command gets two seconds. A successful command says Copied and no OSC 52 is also written.
2. Over SSH (SSH_CONNECTION, SSH_CLIENT or SSH_TTY), it never writes the server desktop clipboard.
3. If no command succeeded, it sends OSC 52 only when the terminal is in the existing support allowlist (Ghostty, WezTerm, kitty, Alacritty) and VTE_VERSION is absent. Unknown terminals and multiplexers alone are not evidence of support. No clipboard probe is sent.

An OSC write says Sent N characters to terminal clipboard (unconfirmed): terminal configuration and intermediary forwarding can still prevent copying. iTerm2 is not in the allowlist because permission may be required; local pbcopy can still work. VTE with no successful command gets the Shift+drag hint. Other unavailable routes say Clipboard unavailable and suggest Shift+drag with the terminal's own Copy action.

Selections whose UTF-8 encoding is 100,000 bytes or more are refused before either route. The allowlist is environment evidence, not end-to-end clipboard confirmation. Actual GUI/SSH results must be reported for the tested terminal/version/path.

## Notifications

When an agent that was working goes idle or waits for you, pctl writes an OSC 777 notification (and a bell when it waits). At most one per agent every 10 seconds, never for the agent on screen. On a local Linux desktop (not ssh, `DISPLAY` or `WAYLAND_DISPLAY` set) it also runs `notify-send -- pctl "<name>: done"` (or `needs you`), if `notify-send` is installed, so a terminal that ignores OSC 777 still shows a notice.

The Linux call applies to any terminal, so it also helps Alacritty, which ignores OSC 9 and OSC 777 (from its documentation, not tried). On macOS pctl does nothing beyond OSC 777. A macOS terminal that ignores OSC 777 (iTerm2 v3.6.11 does, from its source) would need a call to `osascript -e 'display notification …'` or `terminal-notifier`; this is not built.

## Pictures in a cell

- A picture shown beside an agent (`pctl show --open beside`) is a card ("Enter opens it in the browser"). Where the terminal can draw it, the app draws the picture in the cell instead, above the card's two text lines.
- **How pctl knows:** it asks. At start, on the alternate screen, it sends one kitty-graphics query and a device-attributes request, and waits up to 150 ms (a terminal that only answers the device attributes ends the wait at once). Ghostty, kitty and WezTerm answer `OK`. The screen is cleared right after, so a terminal that prints what it does not know leaves nothing. The terminal's name is never used. With `auto`, Linux also tries the X11 path below when Kitty is unavailable.
- **Pages:** an HTML file shown the same way (`pctl show page.html --open beside`) is drawn too, as the page rendered by a headless Chromium-family browser at the cell's width (`PCTL_BROWSER`, else `google-chrome`, `chromium`, `microsoft-edge`, `brave-browser` on `PATH`, else the app in `/Applications`). One render takes about two seconds, and a Claude Code Artifact page that loads scripts from a CDN renders with them. The wheel, Up/Down, PageUp/PageDown/Space and Home/End scroll the picture. Only a terminal that draws pictures can show it; without a browser, or when the render fails or takes over 30 s, the card stays with the reason. See CLI.md (`pctl show`) for what the page can reach.
- **PDFs:** a PDF of this computer opens as a card that draws its pages one at a time (`n`/`p`, Home/End, the wheel and Page Up/Down, `+`/`-` to zoom, arrows to pan; see CLI.md). The renderer is part of pctl (no browser or PDF tool needed) and runs in a child process. With Kitty or the verified X11 path, a page is a real picture. Without either path, pctl draws Braille cells with two truecolor colours each: headings, tables and figures are recognisable, and body text is readable only with effort at 140 columns or more (measured by simulation; zoom to read). Half blocks were not legible and are not used. `t` shows the text of the PDF instead of the page (read by the renderer itself where no converter exists), which is how to read body text on such a terminal; Enter or `o` opens the desktop's viewer (`xdg-open`) when no browser path is set up.
- **What is drawn:** a PNG of at most 4 MiB, 8192 pixels a side and 40 megapixels, from this computer's own documents (the same allowed set `pctl show` and the browser use). pctl checks that the file is a whole PNG (every chunk and its CRC, IEND last) and reads its size to keep the aspect ratio; Kitty decodes the PNG in the terminal. The X11 path decodes it on the CPU. A refused picture returns to its card with the reason. A picture is never enlarged past its own size. A picture of another computer, a JPEG, GIF, SVG or WebP, a file past those limits, and a cell smaller than 6 by 3 stay a card, with the reason on the card when there is one.
- **Override:** `[terminal] graphics = "auto" | "on" | "off"` in `config.toml`. `off` for a terminal that answers but draws badly (Ghostty without a GPU), `on` for one that draws but does not answer (for instance behind tmux with passthrough). A value that is none of the three is `auto` and the status line says so.
- **Leaving:** a picture is taken back when its cell closes, changes or goes off screen, and everything is freed when the app ends. A failed write turns pictures off for the rest of the run. A replaced file of the same size is drawn again (the cache follows the file's time to the nanosecond and a hash of its content).
- A terminal without Kitty or a verified X11 path keeps the card.

## Linux X11 pictures

With `graphics = "auto"`, Kitty remains the first choice. When Kitty is unavailable, pctl can draw opaque PNGs in child windows on a local 24-bit RGB X11 display. No GPU, Kitty, or Sixel support is required. `graphics = "off"` disables this path too.

The X11 path requires `DISPLAY`, `WINDOWID`, and the desktop accessibility bus. pctl verifies that the parent window belongs to an ancestor process. It matches one exact accessibility frame. A concealed random marker on its own tty identifies the terminal widget, including when terminal tabs already exist. The first app frame clears the marker. It then measures character size, padding, and visibility. Menubars, font zoom, and terminal tab visibility use those measurements. PCTL menus hide the child windows. A closed cell, hidden tab, renderer failure, or app exit removes the pictures.

Missing accessibility, an unmatched tty marker, ambiguous geometry, Wayland, unsupported visuals, and transparent PNGs keep cards. Two windows of the same terminal process with identical geometry are ambiguous, so pctl refuses that match. Startup identification has a two-second deadline. Temporary geometry loss hides images while retaining their page state; geometry that does not recover also returns to cards. X11 scaling currently uses nearest-neighbour sampling.

The native path was tried with MATE Terminal 1.26.1, VTE 0.64.2, and Chromium 156 on a private CPU-only Xvfb display, including pre-existing terminal tabs, rendered HTML, and Mermaid diagrams. Other VTE versions and a full desktop window manager were not tried. HTML still needs the existing Chromium-family browser on the computer that renders the page. Displaying its PNG does not establish interactive page support.

## Ghostty

- Honours OSC 52 and shows OSC 777 notifications, so nothing extra is needed. This is the terminal pctl is used in every day; it was not re-measured for this page.

## MATE Terminal (VTE 0.64.2)

Tried on Rocky Linux 9 with MATE Terminal 1.26.1, default settings, under an X display driven by `xdotool`. Other VTE versions were not tried.

| | What happens | What pctl does |
|---|---|---|
| Right-click | MATE's own menu opens; pctl never sees it | double-click an agent, or `ctrl+b m`, for the agent menu; for the cell menu (Split, New tab, Close) double-click an empty spot of a cell or the title, or click the `▾` in its title row |
| OSC 52 (copy) | ignored; the clipboard does not change | runs `xclip`, `xsel` or `wl-copy`; else tells you to use `Shift`+drag |
| OSC 777 and OSC 9 (notifications) | ignored | runs `notify-send` |
| Bell | no urgency hint on the window; the sound was not heard in the test | still sent when an agent waits |
| `Shift`+drag | the terminal's own selection; works over the agent pane and the sidebar; `ctrl+shift+c` then copies it | not taken |
| Wheel, click, double-click, sidebar drag | work | — |
| Paste (`ctrl+shift+v`) | works; a new line arrives as Enter, so a pasted line is submitted | — |
| Korean input (ibus-hangul) | works; the composing syllable is drawn at the terminal cursor, which pctl puts on the agent's cursor | — |

Keys MATE Terminal takes before pctl or the agent sees them:

- `ctrl+shift+c`, `ctrl+shift+v`: copy, paste.
- `F1` (help), `F10` (menu bar), `F11` (full screen).
- `alt+f`, `alt+e`, `alt+v`, `alt+s`, `alt+t`: menu bar mnemonics. `alt+f` is "forward one word" in many line editors, so it does not reach the agent. The setting `org.mate.terminal.global use-mnemonics` is `true` by default and is the likely fix; this was **not tested**.
- With two or more tabs: `alt+1`…`alt+9` and `ctrl+page up` / `ctrl+page down` switch tabs. With one tab they pass through.
- `ctrl+shift+t`, `ctrl+shift+n`, `ctrl+shift+f`, `ctrl+shift+page up/down`, and the zoom keys (`ctrl+minus`, `ctrl+shift+plus`, `ctrl+0`).

`ctrl+b`, the pctl prefix, reaches pctl; `ctrl+b ctrl+b` sends a literal `ctrl+b` to the agent.

## Other terminals: from docs, not measured

Everything in this table comes from the terminals' documentation and source at the versions named, collected for this project; none of it was tried with pctl. "Not tried" is not "does not work": an empty or conditional cell means check before relying on it. The multiplexer between the terminal and the app (tmux) must also let each feature through.

| Terminal (version read) | OSC 52 write | OSC 777 / OSC 9 notice | `Shift`+mouse selects locally | IME composing text | Things to know |
|---|---|---|---|---|---|
| Ghostty v1.3.1 | yes, on by default | both | yes (`mouse-shift-capture`) | drawn at the cursor | OSC 52 read asks first |
| iTerm2 v3.6.11 | only after you allow it (off by default) | 9 yes, **777 no** | **`Option`**, not `Shift` | drawn at the cursor | notifications need the OS allowed too |
| Apple Terminal (macOS Tahoe 26) | not documented | not documented | not documented; `View > Allow Mouse Reporting` off instead | not documented | truecolor announced for 26 |
| WezTerm 20240203 | yes | both | yes (`Shift`) | yes | OSC 52 read not supported |
| kitty v0.49.2 | yes, on by default | both | yes (`Shift`+left) | yes | OSC 52 read asks first |
| Alacritty v0.17.0 | yes, only while the window has focus | **neither** | yes (`Shift`) | yes | |
| GNOME Terminal (VTE 0.82.2 and 0.85.0) | **no** | **no** (a limited, off-by-default OSC 777 form exists, for "Command completed" only; OSC 9 only for progress) | yes | drawn at the cursor | same engine as MATE Terminal |
| MATE Terminal (VTE 0.82.2 and 0.85.0) | **no** | **no** (as above) | yes | drawn at the cursor | measured on VTE 0.64.2 above: same results |
| Konsole (26.11.70 development) | yes | 777 yes, 9 only progress | yes | yes | |
| Windows Terminal (development source) | yes | 777 only if switched on (`compatibility.allowOSC777`), 9 no | yes (`Shift`) | yes | only as the window an ssh session shows in |
| xterm #411 | possible, but blocked by default (`allowWindowOps`) | neither | yes (`shiftEscape`) | via XIM, build-dependent | |

The mouse reporting pctl needs (SGR 1006), bracketed paste and the wheel-to-arrow-keys fallback are listed as supported (some only under a setting or mode) for all of these except where Apple Terminal is "not documented". IME rows say a composing-text path exists in the source, not that a given Korean input method places its candidate window correctly.
