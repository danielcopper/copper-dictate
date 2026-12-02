---
status: accepted
decided: 2026-12-01
updated: 2026-12-01
---

# Draw the overlay in Rust on a layer-shell surface

Decided in [#14](https://github.com/danielcopper/copper-dictate/issues/14) (D2 and D3, changed 2026-12-01) and in the
PRD, [#4](https://github.com/danielcopper/copper-dictate/issues/4) (D9, changed 2026-12-01).

## Context

While a dictation runs, a small overlay shows it: that the microphone records, the time left near the recording limit,
and that the final text follows. It never takes the focus or a click from the window the text is meant for, so on KDE
Plasma (Wayland) it is a layer-shell surface with no keyboard interactivity and an empty input region. The overlay is a
process of its own that the daemon feeds over a documented protocol (#14, D1), so that a crashed overlay does not end a
dictation.

The first plan drew the overlay in QML, Plasma's own UI language. The development machine runs SteamOS, which has no Qt
development files, and the gate has to build there.

## Decision

The overlay is a subcommand of the client's binary, `copper-dictate overlay`, that draws itself in Rust on a layer-shell
surface through smithay-client-toolkit, without Qt or QML. It paints into a shared-memory buffer with code of its own:
the pill, its shadow, the sound wave and the transitions, and the label's text, shaped and rasterised by swash from the
font fontconfig picks for Plasma's UI font.

## Considered options

- **Rust on a layer-shell surface** (chosen). It builds with the rest of the client wherever Rust and the Wayland client
  libraries build, and the release stays one binary.
- **QML hosted by a Rust binary through cxx-qt.** Not adopted: it needs Qt's development files to build, which the
  development machine (SteamOS) lacks, so the gate could not build it there, and it adds a C++ toolchain to CI and the
  release.
- **QML run by `qml6` alone.** Not adopted: QML has no way to read a stream, neither standard input nor a Unix socket,
  only WebSockets over TCP, so it could not read the daemon's events without a server in between.

## Consequences

- Drawing, text layout and scaling are the client's own code and its own tests, on a pixel buffer; whatever needs a real
  compositor is checked on a real desktop.
- The overlay does not follow the Plasma theme by itself: its colours are Breeze dark's and the mockup's hint grey,
  fixed in the code, and only the font family is read from Plasma's settings (`kdeglobals`).
- Fractional scaling has no handling of its own: the overlay draws at the integer scale the compositor reports for its
  surface, and the compositor scales that to the screen.
- Another desktop gets an overlay of its own behind the same protocol; a layer-shell compositor other than KWin can run
  this one as it is.
