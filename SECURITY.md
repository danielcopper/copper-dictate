# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| Latest  | Yes       |
| Older   | No        |

Only the latest release receives security fixes.

## Reporting a Vulnerability

If you discover a security vulnerability in copper-dictate, please report it responsibly:

1. **Do NOT open a public GitHub issue.**
2. Use [GitHub Security Advisories](https://github.com/danielcopper/copper-dictate/security/advisories/new) to report
   privately.
3. Include:
   - Description of the vulnerability
   - Steps to reproduce
   - Potential impact
   - Suggested fix (if any)

You should receive a response within 7 days.

## Scope

copper-dictate runs as a daemon under your user and records from the default microphone only between two `toggle` calls.
On a server, `copper-dictate gateway` serves other clients; the last item below covers it.

- **Audio** stays in memory for the current dictation and is written to disk only when the final server fails. With a
  `[final]` section, when the recording stops, it is trimmed to its speech and sent, as 16 kHz mono WAV, to the final
  endpoint in your configuration, and dropped once its text is back; a recording without speech is not sent. When the
  request fails (the server cannot be reached, answers with an error, does not answer in time or without a text), the
  audio sent is kept as `$XDG_STATE_HOME/copper-dictate/failed-recording.wav` (`~/.local/state/copper-dictate/` when the
  variable is unset), a file and directory only your user can open, so that `retry` can send it again, also after a
  restart. It lies there until a retry succeeds (one from the notification's Retry action only once its final text is on
  the clipboard or has come back blank) or the next failure of the final server replaces it; it has no expiry, and
  deleting the file discards it. A write of it that fails leaves no audio behind; when the older recording cannot be
  deleted either, that one stays, and the daemon says so. The request also carries the vocabulary prompt built from
  `terms` in `[text]`, when the configuration lists any. A recording that reaches `max_seconds` stops the microphone and
  waits in memory until the next `toggle` sends it or a `cancel` drops it.
- **Live preview**, only with a `[live]` section that is not `enabled = false`: while the microphone records, the daemon
  sends windows of the recording's speech, its pauses shortened, up to `window_ms` (15 seconds by default) of 16 kHz
  mono WAV each, at most once every `interval_ms`, one at a time, while new speech comes and until the live server has
  answered for the last of it, to the live endpoint in your configuration, with its `model` and no term list. The live
  server's answers stay in the daemon's memory for the dictation and, with a final server configured, are never
  inserted; the end of them goes to the overlay (see below). Without `[final]`, the whole recording stays in memory
  until the microphone stops, one last window over the speech the live server has not answered for goes to it then, and
  the live text is the text inserted at the cursor, as the final text is otherwise; nothing is written to disk for a
  retry. Without the section, or with it turned off, no connection to a live server is opened.
- **Correction**, only with a `[correction]` section that is not `enabled = false`: the text a dictation or a retry
  inserts or copies, the final text or, without `[final]`, the live text at stop, goes before its insertion to the
  correction endpoint in your configuration as a chat completions request in JSON, with its `model`, `temperature` 0,
  instructions to correct what the recognizer misheard and apply a spoken self-correction, and the whole term list from
  `[text]`; no audio goes there. The text between `<text>` and `</text>` in the answer stays in the daemon's memory and
  takes the place of the text inserted; the rest of the answer, such as the model's check of each cue word, is dropped.
  Without the section, or with it turned off, no text goes to a language model.
- **Network connections** go to the final endpoint, with the live preview on the live endpoint, and with the correction
  on the correction endpoint only: proxy variables are ignored, redirects are not followed, and there is no telemetry.
  With an `http://` endpoint, the audio, the vocabulary prompt, the text sent for correction, the term list and the key
  travel unencrypted.
- **The API keys** are read from the file `api_key_file` names in their section, or from `COPPER_DICTATE_FINAL_API_KEY`
  for the final server, `COPPER_DICTATE_LIVE_API_KEY` for the live server and `COPPER_DICTATE_CORRECTION_API_KEY` for
  the correction, never from `config.toml`, and each is sent only as the `Authorization` header of its own server's
  requests.
- **The socket** between `toggle`, `cancel`, `retry` and the daemon lies in `$XDG_RUNTIME_DIR/copper-dictate/`, a
  directory only your user can open. The final text, or the error that ended the dictation, goes to the `toggle` or
  `retry` that asked for it; when a `toggle` went away, the daemon keeps it only until the next `toggle` or a `retry`
  takes its place, and when a `retry` went away, the daemon keeps nothing of it.
- **The user journal** gets what the shortcuts' `toggle` and `cancel` report: status messages (a recording started, a
  dictation cancelled), warnings and errors. No dictated text reaches it through them, since the shortcuts run
  `toggle --no-print`; a final text that could not be inserted is then nowhere, while a dictation the final server
  failed is kept for `retry` as above. A `toggle` or `retry` you run yourself prints the final text on stdout.
- **Desktop notifications** go over the session bus to the desktop's notification service
  (`org.freedesktop.Notifications`), which may keep them in its history (KDE Plasma does once `install-desktop` has
  written the desktop entry `copper-dictate` they name): why a dictation failed or a `toggle` was refused, with the
  final endpoint's host and port, the error, and up to 200 characters of an HTTP error's answer, that a text went in
  uncorrected with the reason the correction gave (up to 200 characters of it, an error's answer included), that a text
  from the live server alone may miss words, with the live server's failure (up to 200 characters of it), that a text,
  or the rest of a text pasted in pieces, was not pasted and why (a modifier key still held, the key state unknown, a
  piece that failed or that no window read, or another application setting the clipboard between pieces), with the
  reason it could not go on the clipboard, and at the daemon's start that a recording is kept for a retry. The ones that
  offer a retry are marked resident and do not expire, so the service keeps them until the daemon closes them. They
  carry no dictated text. `enabled = false` in `[notifications]` turns them off.
- **Insertion at the cursor** (KDE Plasma on Wayland): the final text, without its control characters, is set as the
  clipboard and the primary selection through the compositor's `ext-data-control`, marked so Klipper keeps no copy. Any
  application on the desktop can read it there until the previous contents come back, at most `restore_timeout_ms` after
  the paste key; a text over `piece_max_chars` goes there piece by piece, each until the next piece replaces it: up to
  `restore_timeout_ms` after its paste key, and up to 3 seconds more while a modifier key is still held before the next
  piece; the previous contents come back after the last, and a primary selection another application sets between pieces
  is kept the same way and comes back in their place. Those previous contents (the types and the limit
  [the README](README.md#insertion-at-the-cursor) names) stay in the daemon's memory, offered again, until another
  application sets that selection; contents marked for password managers are neither kept nor offered again. When a
  modifier key is still held 3 seconds after the text was ready, or the daemon cannot tell whether one is, no key is
  sent: the text is set as the clipboard alone, without the Klipper mark, and stays there, as the Retry action's text
  does, until another application sets the clipboard; the rest of a text pasted in pieces does the same when the pieces
  stop early: a modifier key still held, or the key state unknown, 3 seconds into the wait for a later piece, a later
  piece that fails before its paste key, a piece that fails after it, a later piece no window reads (the last one
  included), or another application setting the clipboard between pieces; when no window reads the first piece, the
  whole text does the same, and a first piece that fails before its paste key leaves nothing there.
- **Overlay** (KDE Plasma on Wayland): the daemon runs `copper-dictate overlay` as its child and writes to its standard
  input, a pipe only the two share, which step a dictation is at and, about 30 times a second while the microphone
  records, its loudness, and with the live preview on, the end of the live text: up to the last 400 characters of its
  agreed text and of its tentative text. It gets no audio and never the final text. The overlay shows them on a surface
  of the compositor's overlay layer that takes no keyboard focus and no clicks. To draw its text it reads the font
  family from Plasma's `kdeglobals` and runs `fc-match` to find the font file.
- **Retry from a notification**: since the click takes the focus, the notification's Retry action does not paste. It
  sets the final text, without its control characters, as the clipboard alone and leaves it there: the daemon keeps it
  in memory and any application on the desktop can read it until another application sets the clipboard. It carries no
  Klipper mark, so Klipper's history keeps it as it keeps anything copied. A later insertion puts it back as the
  clipboard's previous contents.
- **Remote control**: the paste key goes through the desktop's RemoteDesktop portal, over the session bus, as a session
  that may emulate a keyboard while the daemon runs; the daemon sends Shift+Insert and no other key. Through that
  session KWin reports the state of the modifier keys on the whole seat (Shift, Ctrl, Alt, Meta, the locks) and which
  keyboard layout is active whenever it changes; the daemon keeps only which modifier keys are held, in memory, to wait
  with the paste key until none is, and never sees which other keys are pressed. A dictation that starts while no
  session is open opens one. Plasma shows no "End" for this session in its tray: the remote control ends when the daemon
  stops. Started by the systemd user unit `install-desktop` sets up, the daemon, and with it the remote control, lasts
  until the desktop session ends. With "Allow restoring on future sessions", the portal's token lies in the state
  directory [the README](README.md#insertion-at-the-cursor) names, a file and directory only your user can open; it lets
  a later start open a session without asking. Without the file, the next start asks again. After the portal ended the
  session itself (when it restarts, for one) or the permission was denied, the daemon deletes the file, so the next
  dictation asks again, after a restart as well; a deletion that fails is said on stderr, and the file left behind may
  let the daemon's next start restore the permission without asking.
- **Gateway** (`copper-dictate gateway`, a server process of its own): it listens on the address `listen` names in
  `gateway.toml`, on every network interface with `0.0.0.0`, and speaks plain `ws://` and `http://`, so the key, the
  audio, the final text, the text sent for correction and the corrected text cross the network unencrypted unless a
  reverse proxy in front of it ends TLS. It accepts a WebSocket at `/v1/realtime` only from a request whose
  `Authorization` header carries the key in the file `api_key_file` in `[gateway]` names, compared in a time that does
  not depend on how much of it matches; any other WebSocket request gets `401` or `404`, any other request but one to
  the Dictate endpoint or the gateway's transcriptions endpoint (below) gets an error answer, and the log names its
  address. It serves at most 64 connections at a time and closes one over that before reading it, one whose handshake
  has not ended within 10 seconds, and one whose request has not come whole within 10 seconds and as long again as its
  declared body takes at 1 Mbit/s, after a `408` answer when its head has come and only its body is late. After refusing
  a request before its body is read, it reads at most 64 KiB or 2 seconds more of the body and drops it. The audio a
  client streams stays in memory until its commit, up to `max_seconds` in `[recording]` (15 minutes by default) per
  commit; audio past that is dropped with the rest before the next commit and gets an `error` event. At the commit, the
  audio is trimmed to its speech and sent, as 16 kHz mono WAV with the vocabulary prompt from `terms` in `[text]` and
  the language the client's `session.update` names, if any, to the final endpoint in `gateway.toml` only, with the same
  rules as the client's final request (no proxy variables, no redirects), and dropped once its text is back or the
  request failed; nothing is written to disk, and a recording without speech is not sent. The final text goes back to
  that client alone. A recording a client posts to the transcriptions endpoint, `/v1/audio/transcriptions`, with the
  same key, checked before the body is read, in a body of at most `max_seconds` of 16-bit stereo at 48 kHz and 1 MiB
  more, stays in memory while its request runs, is refused when it is longer than `max_seconds`, and goes the same way:
  trimmed to its speech, as 16 kHz mono WAV with the vocabulary prompt and the `language` its form names, or else the
  first of its `languages[]`, if any, to the final endpoint only, and dropped once its text is back or the request
  failed; nothing of it is written to disk, a recording without speech is not sent, and the form's `prompt`, `model` and
  other fields are dropped. Its text goes back to that client alone. With a `[live]` section that is not
  `enabled = false`, while a client streams, windows of the speech of its audio since its last commit, its pauses
  shortened, up to `window_ms` of 16 kHz mono WAV each, go at most once every `interval_ms`, one at a time, to the live
  endpoint in `gateway.toml` only, with its `model` and no term list, under the same rules, while new speech comes and
  until the live server has answered for the last of it, never after the commit; the agreed words go back to that client
  alone as `delta` events. Without the section, or with it turned off, no connection to a live server is opened. With a
  `[correction]` section that is not `enabled = false`, the Dictate endpoint takes a `POST` to `/v1/chat/completions`
  with the same key, checked before the body is read, and a body of at most 1 MiB, and sends the text between `<text>`
  and `</text>` at the end of its last user message, with `temperature` 0, copper-dictate's instructions and the whole
  term list from `[text]`, to the correction endpoint in `gateway.toml` only, under the same rules, and drops the rest
  of the request; the text between `<text>` and `</text>` in the correction's answer, after the replacement list and the
  filter for a repeated last sentence, goes back to that client alone, and nothing of it is written to disk. Without the
  section, or with it turned off, no text goes to a language model. Every key comes from its file in `gateway.toml`'s
  `api_key_file`, never from the environment, and each server's key goes only into its own requests' `Authorization`
  header. The log on stderr holds the address it listens on, the addresses of refused or broken connections and
  requests, with the method and path of a request it does not serve, of a client whose commit held no audio and of one
  whose audio since its last commit ran past `max_seconds`, of a client whose upload was refused and why, why a final
  text failed, also when its client had left, with up to 1000 characters of the final server's error answer, and, once
  per item at its end, the address of a client whose item the live server failed on, the item's id and why, with up to
  1000 characters of its error answer, and the address of a client whose correction failed and why, with up to 1000
  characters of the correction server's error answer; no audio, no live text, no final text and no text sent for
  correction. A client whose final text failed gets an `error` event or an error answer without the reason, and one
  whose correction failed an error answer without it. The reference deployment in `deploy/gateway/` runs it in a
  container as user 1000, not as root, with `gateway.toml` and its key files mounted read-only from the directory
  `config/` beside its compose file, which Git ignores; the image holds no configuration and no key, and the container
  publishes the gateway's port on `127.0.0.1` only unless `GATEWAY_ADDRESS` names another address.
