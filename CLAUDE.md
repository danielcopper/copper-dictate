# copper-dictate — live dictation for Linux desktops

## What This Is

Self-hosted live dictation for Linux desktops: live preview while you speak, an accurate final text when you stop. Today
the final-text path works: `copper-dictate daemon` records from the default microphone (cpal, so ALSA) on a
`copper-dictate toggle`, and the next `toggle` trims the recording to its speech (detected in the client with `earshot`)
and sends it to an OpenAI-compatible transcription server with a vocabulary prompt built from the term list in the
configuration, or discards a recording without speech; with a `[correction]` section, a language model on an
OpenAI-compatible chat endpoint corrects the text first, given the whole term list, and applies a spoken
self-correction, and when it fails or runs past its time limit the text goes in uncorrected and a notification says why;
the daemon applies the replacement list in the configuration to the text, keeps a repeated last sentence of it once,
pastes the text at the cursor on KDE Plasma (Wayland) once no modifier key is held, or leaves it on the clipboard with a
notification when one is still held 3 s after the text was ready or the key state is unknown; a text over
`piece_max_chars` (800 by default) goes in as pieces Claude Code shows in full, pasted one after another, and when a
modifier key is still held or unknown before a later piece, a later piece fails before its paste key, a piece fails
after it or no window reads it, or another application sets the clipboard meanwhile, the rest goes on the clipboard with
a notification (the whole text when no window read the first piece, nothing when the first fails before its paste key);
a `toggle` run without `--no-print` also prints it; `copper-dictate cancel` discards the dictation, and at the recording
limit the microphone stops and the dictation waits for one of the two. When the final server fails, nothing is inserted,
the daemon keeps the audio it sent in `$XDG_STATE_HOME/copper-dictate/` and `copper-dictate retry` sends it again; every
failed dictation and refused `toggle` shows a desktop notification (`org.freedesktop.Notifications`), the one of a
failed final server with a Retry action when its recording is kept; the Retry action puts the final text on the
clipboard instead of pasting it, as the click takes the focus, and says so, or offers the Retry action again when it
cannot; a daemon that starts with a kept recording shows one with the Retry action for it. While a dictation runs, the
overlay shows it: the daemon starts `copper-dictate overlay` as its child with itself and writes it the events of
`docs/overlay-protocol.md` (recording, the microphone's loudness, the live text, the time left near the limit, at the
limit, the final text on the way, and the dictation's end) as JSON lines on its standard input, and the overlay draws
them on KDE Plasma on a layer-shell surface that takes neither focus nor clicks, in Rust
(`docs/adr/0002-draw-the-overlay-in-rust.md`); a missing overlay costs a log line and the next dictation starts it
again. With a `[live]` section in the configuration, the daemon sends a window of the recording's speech, its pauses
shortened, to the live server at most every `interval_ms` while new speech comes and until the live server has answered
for the last of it, and the overlay shows the live text above its wave: the agreed text, the words two windows agree on
and the oldest words of a tentative text that, with two seconds before it, or `context_ms` when that is shorter, no
longer fits in one window, its words turning white one at a time at even steps within the interval and those still grey
at stop at once, and the tentative text in grey; with a final server configured the live text is never inserted, and a
failing live server costs one log line per dictation; without `[final]`, one last window after stop ends the live text,
which is then corrected, filtered and inserted in place of a final text; when the live server failed on speech no later
window covered, a notification says the text may miss words. `copper-dictate install-desktop` binds `toggle` and
`cancel` to global shortcuts on KDE Plasma and starts the daemon with the desktop session through a systemd user unit.
`toggle`, `cancel`, `retry` and the daemon talk over a Unix socket in `$XDG_RUNTIME_DIR/copper-dictate/`; the
configuration is `$XDG_CONFIG_HOME/copper-dictate/config.toml`, and each server's API key comes from its `api_key_file`
or its variable (`COPPER_DICTATE_FINAL_API_KEY`, `COPPER_DICTATE_LIVE_API_KEY`, `COPPER_DICTATE_CORRECTION_API_KEY`),
never from that file. The session logic in `src/session.rs` is platform-independent, with the audio source, the speech
detection, the final server, the live server, the correction, the insertion, the copy to the clipboard, the kept
recording, the notifications and the overlay behind traits. On a server, `copper-dictate gateway` offers the client's
orchestration of the existing servers to other clients, such as Dictate on Android: it reads `gateway.toml` in
copper-dictate's configuration directory (or the file `--config` names), with every key from a file, listens at `listen`
and serves OpenAI's realtime transcription WebSocket at `/v1/realtime` in plain `ws://` to requests carrying its own
bearer key; at a client's `input_audio_buffer.commit` it trims the audio streamed since, at 24 kHz, to its speech, sends
it at 16 kHz with the vocabulary prompt and the language the client's `session.update` names, if any, to the final
server and answers one `conversation.item.input_audio_transcription.completed` with the final text, an empty one without
speech, or an `error` event whose reason goes to its log; a commit without audio, audio past `max_seconds` in
`[recording]` and a `turn_detection` that is not `null` get an `error` event too. A finished recording posted to the
gateway's transcriptions endpoint, `POST /v1/audio/transcriptions`, as Dictate's voice keyboard sends one, goes the same
way: the gateway reads the WAV of 16-bit PCM in the form's `file`, at any sample rate in one or two channels, trims it
to its speech, sends it at 16 kHz with the vocabulary prompt and the `language` the form names, or else the first of its
`languages[]`, if any, to the final server, never the form's `prompt`, and answers `{"text": …}`, or the bare text for
`response_format` `text`, an empty text without speech; another container or `response_format`, a recording without
audio or past `max_seconds` and a failing final server get an error in OpenAI's shape and a log line. With a `[live]`
section in `gateway.toml`, the gateway follows each item's audio with the desktop's windowed live server at its interval
until the commit and sends the client the words newly added to the agreed text as
`conversation.item.input_audio_transcription.delta` events, one word each, the words of one answer spread evenly within
the interval and those still held sent right before the item's `completed` or `error`, never tentative words, each after
the first starting with the space before its word; a failing live server costs the live text and one log line per item.
The gateway reads each request's head and routes a WebSocket upgrade to the realtime path,
`POST /v1/audio/transcriptions` to its transcriptions endpoint and `POST /v1/chat/completions` to the Dictate endpoint
for Dictate's rewording, all behind the same key; with a `[correction]` section in `gateway.toml`, that endpoint takes
the text between `<text>` and `</text>` at the end of the request's last user message, runs the desktop's correction on
it with the whole term list and its growing time limit, then the replacement list from `[text]` and the filter for a
repeated last sentence, and answers a `chat.completion` with the result; a request without that frame, a failed or late
correction and a gateway without `[correction]` get an error in OpenAI's shape and a log line. A request has 10 seconds
to come whole and as long again as its declared body takes at 1 Mbit/s; one whose head has not come by then is closed
with a log line, and one whose body has not gets `408` first; one the gateway refuses before its body is read is
answered, half-closed and read for at most 64 KiB or 2 seconds more. `deploy/gateway/` builds the gateway into a
container image without the desktop parts and runs it as user 1000 beside the live server's reference deployment, on its
Compose network, with `gateway.toml` and its key files mounted read-only at `/config`. Planned: the live text from a
realtime WebSocket server.

## Where decisions live

Work starts from an issue: open questions under `## To decide` (one checkbox each, checked off with a pointer like
`→ D1` once answered), decisions under `## Decisions` (appended; a changed one is struck through and re-added with its
date). An epic holds its own; a sub-issue says "See epic #N". A hard-to-reverse, surprising trade-off also gets an ADR
in `docs/adr/`, linked from the issue. Every `## Done when` item becomes a test seen failing first, or is marked
"(device)". The PR body repeats the decisions and becomes the squash commit. The `decisions` CI check enforces the issue
sections and the ADR format ([rules](https://github.com/danielcopper/.github#the-decisions-check)); the rest is for
review.

**Terms** are defined in `GLOSSARY.md`: name things in code, issues and docs by it. **ADRs** in `docs/adr/`: read the
ones a change touches before designing it.

In an issue someone else opened, their text stays as they wrote it; the decisions go into a section appended below it,
opened by `> [!NOTE]` / `> Added by the maintainer.`

## Development

- **Setup** `mise run setup` (the toolchain from `rust-toolchain.toml`, the cargo tools and deno from `mise.toml`, and
  `core.hooksPath .githooks`; building also needs the ALSA development files and pkg-config: `libasound2-dev` and
  `pkg-config` on Debian and Ubuntu, and the tests fontconfig and a font, which README.md's Development names; a build
  without default features, for a server, needs neither; the gate also needs Docker or Podman and curl, for the
  gateway's image) · **Tests** `mise run test` (nextest; unit tests beside the code in `src/`, the binary's tests, CI's
  and the live server's and the gateway's deployments' in `tests/`, the audio the tests read in `tests/data/`) ·
  **Lint** `mise run lint` (clippy, warnings as errors) · **Coverage** `mise run coverage` → `lcov.info`.
- **Layout** by role, in one binary crate: `src/session.rs` is the core, with what it shares with the gateway (the
  recording, the interfaces of the speech detection, the final server, the correction and the live server, and the
  agreed words held back to go out one by one) in `dictation.rs` and the replacement list and the filter for a repeated
  last sentence in `text.rs`, both at the top; `src/audio/` the audio source, the speech detection and the kept
  recording of a failed dictation; `src/servers/` the server clients (the final server's, which builds its vocabulary
  prompt in `servers/final_server/vocabulary_prompt.rs`, the correction's in `servers/correction.rs`, and the live
  server's, which `servers/live_server.rs` puts together from the windows of the recording's speech in `window.rs` and
  their agreement in `agreement.rs` in `servers/live_server/`); `src/daemon.rs` the daemon, with `daemon/config.rs` (the
  desktop's configuration file), `daemon/protocol.rs` (the socket path and the one-JSON-message-per-line framing, for
  the socket and the overlay's standard input), `daemon/client.rs` (the client of `toggle`, `cancel` and `retry`) and
  `daemon/overlay.rs` (the overlay process the daemon starts and feeds); `config.rs` (the sections and keys the
  desktop's and the gateway's configuration share), `xdg.rs` and `log.rs` (every log line, which adds the
  `copper-dictate:` prefix) at the top; `src/gateway.rs` the gateway, with the realtime protocol's events in
  `gateway/realtime.rs`, an item's audio as the live server follows it and its deltas in `gateway/live.rs`, the Dictate
  endpoint in `gateway/dictate.rs`, the transcriptions endpoint's upload in `gateway/transcriptions.rs`, the reading of
  a request and its `multipart/form-data` form and the writing of an HTTP answer in `gateway/http.rs` and its
  configuration in `gateway/config.rs`; `src/platform/` the platform parts (today the insertion on KDE Plasma, which
  `platform/kde.rs` puts together from `contents.rs`, `data_control.rs`, `keyboard.rs` and `remote_desktop.rs` beside
  it; the desktop notifications in `notifications.rs`; the overlay on KDE Plasma, which `platform/kde_overlay.rs` puts
  together from `lines.rs`, `motion.rs`, `scene.rs`, `paint.rs` and `text.rs` in `platform/kde_overlay/`; and the setup
  of `install-desktop` on KDE Plasma, which `platform/kde_setup.rs` puts together from the shortcuts' desktop entry in
  `shortcuts.rs` and the autostart's unit in `autostart.rs`). The desktop parts (`session.rs`, `daemon.rs` and
  `daemon/`, `platform.rs` and `platform/`, `audio/microphone.rs`, `audio/kept.rs`, and the `desktop` modules inside
  `xdg.rs` and `test_support.rs`) sit behind the `desktop` Cargo feature, on by default; without it the binary has only
  `gateway` and no ALSA, Wayland or D-Bus crate, which `scripts/check-server-build.sh` checks (`mise run server`, CI's
  `server` job). A directory's module is the file beside it (`audio.rs` next to `audio/`), never a `mod.rs`. A library
  (`lib.rs`) comes once a second binary or a test under `tests/` needs the modules. Beside the crate,
  `deploy/live-server/` is the live server's reference deployment (Dockerfile, compose file and its start step) and
  `deploy/gateway/` the gateway's (Dockerfile and compose file; the image builds from the repository, which
  `.dockerignore` cuts to what the Dockerfile copies, and `scripts/check-gateway-image.sh` builds and runs it:
  `mise run gateway-image`, CI's `gateway-image` job).
- **Toolchain** `rust-toolchain.toml` is the one source for the Rust version; CI, mise and rustup all read it. The cargo
  tools and deno are pinned in `mise.toml`, and CI installs them from there.
- **Lints** are denied in `Cargo.toml` (`[lints]`), not only in CI: clippy `all` and `pedantic`, and no `unwrap` or
  `expect` outside tests (`clippy.toml`). Fix a lint at its root; an `#[allow]` needs a reason the code cannot show.
- **Dependencies** pass `cargo deny` (`deny.toml`): permissive licences only, one version per crate except the skips
  listed there, crates.io only.
- **Release** is release-please: the version in `Cargo.toml` and `Cargo.lock` is its output, never edited by hand.
  `mise run build:release` packs the archive the release attaches, with `scripts/package.sh`.
- **The pre-commit hook** formats the staged Rust files (rustfmt) and the staged Markdown files deno.json covers (deno
  fmt), and stops the commit when a formatter fails; a file it would change that also has unstaged changes is committed
  as staged and named.

## Pipeline

- **Gate**: `mise run gate`. **Review checks**: `cargo clippy --all-targets -- -D warnings`,
  `cargo clippy --all-targets --no-default-features -- -D warnings`, `cargo fmt --check`. **Worktree task**:
  `mise run worktree-new` (a global mise task from the owner's dotfiles, not in this repository).
- **Agent rules**:
  - On the Steam Deck, gate steps run one at a time: `mise run --jobs 1 gate`. Never start a second run while one is
    going.
  - Scratch files never go in the worktree — `deno fmt --check` reads every Markdown file, and cargo builds every
    top-level `.rs` file in `tests/`, `examples/`, `benches/` and `src/bin/`.
  - Stop only the processes you started, by PID.
  - A change to what the client does updates README.md's Pre-1.0 note, "What works" and "Planned", and the "What This
    Is" paragraph above; a change to what the client sends or where it connects also updates SECURITY.md's "Scope".
