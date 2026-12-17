<div align="center">

# copper-dictate

<h3>Self-hosted live dictation for Linux desktops</h3>

[![CI](https://github.com/danielcopper/copper-dictate/actions/workflows/ci.yml/badge.svg)](https://github.com/danielcopper/copper-dictate/actions/workflows/ci.yml)
[![Quality Gate](https://sonarcloud.io/api/project_badges/measure?project=danielcopper_copper-dictate&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=danielcopper_copper-dictate)
[![Coverage](https://img.shields.io/sonar/coverage/danielcopper_copper-dictate?server=https%3A%2F%2Fsonarcloud.io)](https://sonarcloud.io/summary/new_code?id=danielcopper_copper-dictate)
[![Maintainability](https://sonarcloud.io/api/project_badges/measure?project=danielcopper_copper-dictate&metric=sqale_rating)](https://sonarcloud.io/summary/new_code?id=danielcopper_copper-dictate)
[![Reliability](https://sonarcloud.io/api/project_badges/measure?project=danielcopper_copper-dictate&metric=reliability_rating)](https://sonarcloud.io/summary/new_code?id=danielcopper_copper-dictate)
[![Security](https://sonarcloud.io/api/project_badges/measure?project=danielcopper_copper-dictate&metric=security_rating)](https://sonarcloud.io/summary/new_code?id=danielcopper_copper-dictate)
[![License: MIT](https://img.shields.io/github/license/danielcopper/copper-dictate)](LICENSE)

</div>

Self-hosted live dictation for Linux desktops: live preview while you speak, an accurate final text when you stop.

> **Pre-1.0 (v0.x).** A daemon records from the default microphone when you press Meta+H (or run
> `copper-dictate toggle`), and the second press inserts the text your transcription server returned at the cursor (KDE
> Plasma on Wayland), or, with only a live server configured, the live text at stop; Meta+Shift+H cancels the dictation.
> Optionally a language model on a chat endpoint you configure corrects that text first, also dropping a slip you take
> back while speaking ("am Freitag, nee, ich meinte am Donnerstag"). Meanwhile an overlay at the bottom of the screen
> shows that the microphone records, the time left near the recording limit and that the final text follows, and, with a
> live server configured, the live text while you speak. A long text goes in as several pastes, so that Claude Code
> shows it in full instead of as "[Pasted text #N]". When the transcription server fails, a desktop notification says
> why and the recording is kept for a retry. On a server, `copper-dictate gateway` serves the same final text to other
> clients, such as Dictate on Android, over OpenAI's realtime transcription WebSocket and, for a finished recording such
> as Dictate's voice keyboard sends, its transcriptions endpoint, and, with a live server configured, the agreed live
> text while they speak; with a correction configured, Dictate's rewording gets the text corrected, with the term list
> and the replacement list; `deploy/gateway/` runs it in a container beside the live server. A realtime WebSocket live
> server is planned.

---

> [!NOTE]
> **How this is built.** The code is written by an AI coding agent working under my direction. The architecture, the
> design decisions and the review are mine, and changes are smoke-tested on real hardware before they ship.

## What works

- **A client daemon in Rust** on your desktop, recording from the default microphone (ALSA, so it needs `libasound` —
  every Linux desktop has it)
- **Accurate final text** — when you stop, the recording goes once to a self-hosted OpenAI-compatible transcription
  server (`/v1/audio/transcriptions`) as 16 kHz mono WAV, with automatic language detection unless the server has a
  default language of its own; the recording is trimmed to the speech first, so the model gets no long silence to invent
  text on, and a recording without speech is not sent at all; a vocabulary prompt from your term list helps names and
  technical terms come back spelled as you list them, a replacement list corrects the misrecognitions it cannot fix, and
  a last sentence the model repeats is kept once
- **Correction with context** — optionally, a language model on an OpenAI-compatible chat endpoint you configure
  (`/v1/chat/completions`) gets the final text and your whole term list and returns the text with misheard words, the
  spelling of your terms, punctuation and sentences a pause split repaired, filler sounds dropped, and a few words you
  take back with a cue while speaking replaced by the words after it; when it fails or takes longer than its time limit
  (3 seconds by default, longer for a text over 500 characters), the uncorrected text is inserted and a desktop
  notification and the daemon's log say why
- **Dictation with only a live server** — without a final server, the live server gets one last window after you stop
  and its live text is inserted, corrected first when the correction is on; when the live server failed on speech no
  later window covered, a desktop notification says the text may miss words
- **Insertion at the cursor on KDE Plasma (Wayland)** — the final text is pasted into the focused window through the
  clipboard, so umlauts and every keyboard layout work, and the clipboard gets its previous content back; the paste
  waits until you let go of the shortcut's Meta, and a text ready while a modifier key is still held 3 seconds later, or
  before the daemon can tell whether one is, stays on the clipboard and a desktop notification says so; a text over 800
  characters is pasted in pieces, so that Claude Code shows it in full instead of as "[Pasted text #N]"
- **A retry instead of a lost dictation** — when the transcription server cannot be reached or answers with an error,
  nothing is inserted, a desktop notification names the server and the reason, and the recording is kept until
  `copper-dictate retry` or the notification's Retry action sends it again (the Retry action puts the text on the
  clipboard, since clicking it takes the focus); other failures notify too
- **An overlay on KDE Plasma (Wayland)** — while you dictate, a small pill at the bottom of the screen shows a sound
  wave of your voice, counts down the last minute before the recording limit, says when the limit stopped the microphone
  and when the final text is on the way; it takes neither focus nor clicks, and a missing overlay never stops a
  dictation
- **Live preview** — with a self-hosted live server configured (Parakeet TDT v3 on NeMo-Speech.cpp, see
  [Live server](#live-server)), the client sends it a window of the recording's speech, its pauses shortened, at most
  every `interval_ms` while you speak and until it has answered for your last words, and the overlay shows the agreed
  text, the words two windows agree on and the oldest words of a tentative text that, with two seconds before it, or
  `context_ms` when that is shorter, no longer fits in one window, in white, the words each answer adds turning white
  one at a time, spread over `interval_ms`, and the tentative text, the newest words, in grey, up to three lines above
  the wave; with a final server configured, the live text is never inserted, and while the live server fails or cannot
  be reached, the overlay keeps the live text it shows, or shows the recording alone before the first words
- **A gateway for other clients** — `copper-dictate gateway` runs on a server and speaks OpenAI's realtime transcription
  WebSocket as Dictate on Android does: it takes the audio a client streams, and at its commit trims the recording to
  its speech, sends it with the vocabulary prompt to the final server and answers with the final text, or with an empty
  text when the recording holds no speech; it answers a finished WAV recording posted to the gateway's transcriptions
  endpoint, as Dictate's voice keyboard sends one, the same way, and passes the language a client names on to the final
  server; with a live server configured, it sends the client the words newly added to the agreed text while it streams,
  one at a time, spread over the live interval; with a correction configured, its Dictate endpoint, an OpenAI-compatible
  chat completions endpoint for Dictate's rewording, runs the correction, the replacement list and the filter for a
  repeated last sentence on the text Dictate sends; only clients with the gateway's own key get in (see
  [Gateway](#gateway)); `deploy/gateway/` builds it into a container image without the desktop parts and runs it beside
  the live server (see [In a container](#in-a-container))
- **Global shortcuts and autostart on KDE Plasma** — Meta+H starts and stops a dictation, Meta+Shift+H cancels it, both
  changeable in the desktop's shortcut settings, and the daemon starts with the desktop session as a systemd user unit
- **Nothing but the dictation and your term list leaves your machine** — no telemetry, no network connection but the
  configured endpoints, the correction's only when you configure one (proxy variables are ignored, redirects are not
  followed), and the recording is dropped once its text is back, or kept on disk for a retry when the server failed

## Planned

- **A realtime live server** — the live preview from a realtime WebSocket server that streams text, beside the windowed
  one that works today
- **Overlays for other desktops** — behind the same protocol as the KDE Plasma one

## Usage

Write the configuration to `$XDG_CONFIG_HOME/copper-dictate/config.toml` (`~/.config/copper-dictate/config.toml` when
the variable is unset):

```toml
[final] # the final text; without this section, [live] is required and its live text at stop is inserted
endpoint = "http://whisper.lan:8000/v1/audio/transcriptions"
model = "primeline/whisper-large-v3-turbo-german"
# api_key_file = "/home/me/.config/copper-dictate/final.key"
# answer_timeout_seconds = 30 # how long the server may take to answer, beyond the recording's length; 30 when left out

[text]
# terms = ["Claude Code", "copper-dictate"] # names and technical terms, spelled as they must appear in the text
# replacements = [{ from = "Cloud Code", to = "Claude Code" }] # recurring misrecognitions and what replaces them

[recording]
max_seconds = 900 # a recording stops by itself after this long; 15 minutes when left out

[insertion]
restore_timeout_ms = 1000 # how long a paste waits for the window to read it before the previous clipboard comes back or the next piece follows, and a piece never read stops the pieces; 1000 when left out
piece_max_chars = 800 # a longer text is pasted in pieces of at most this many characters (UTF-16 code units), as Claude Code shows a longer paste only as "[Pasted text #N]"; 0 pastes every text whole; 800 when left out

[notifications]
enabled = true # a notification per failed dictation, uncorrected text, text that may miss words or text not pasted in full; true when left out

# [live] # the live preview; without this section there is none
# kind = "transcription" # a server the client sends windows of the recording to
# endpoint = "http://127.0.0.1:8080/v1/audio/transcriptions"
# model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
# api_key_file = "/home/me/.config/copper-dictate/live.key"
# interval_ms = 300 # the least time between the starts of two windows; 300 when left out
# context_ms = 10000 # the shortened speech a window reaches back before the end of the agreed text; 10000 when left out
# window_ms = 15000 # the most shortened speech a window holds, more than context_ms; 15000 when left out
# settled_after_ms = 1000 # the recording after a last word before it is agreed on; 1000 when left out
# enabled = true # false turns the live preview off and keeps the section; true when left out

# [correction] # a language model that corrects the text before it is inserted; without this section there is none
# endpoint = "http://litellm.lan:4000/v1/chat/completions"
# model = "claude-haiku"
# api_key_file = "/home/me/.config/copper-dictate/correction.key"
# timeout_ms = 3000 # how long the correction may take before the text goes in uncorrected, plus 4 ms for every character of the text beyond the first 500; 3000 when left out
# enabled = true # false turns the correction off and keeps the section; true when left out
```

The endpoint is the full URL, `http` or `https`. The API key never goes into this file. It is read from the file
`api_key_file` names (a relative path counts from the configuration file's directory), or, without that line, from the
environment variable `COPPER_DICTATE_FINAL_API_KEY` (`COPPER_DICTATE_LIVE_API_KEY` for `[live]`,
`COPPER_DICTATE_CORRECTION_API_KEY` for `[correction]`); with neither, or with the variable empty, the request carries
no key. A key file that is empty, or a key with spaces, line breaks or characters outside visible ASCII, stops the
daemon at start.

`[live]` turns on the live preview. `kind`, `endpoint` and `model` are required. The one kind today is `transcription`:
an OpenAI-compatible transcriptions endpoint that answers with the times of its words (`response_format=verbose_json`
with `timestamp_granularities[]=word`), such as the one under [Live server](#live-server). The client sends it one
window of the recording at a time, each no sooner than `interval_ms` after the last one went out, so an answer that
takes longer delays the next window: the window holds only the speech the client detects, each pause in it shortened to
0.4 seconds of the recorded sound, reaches back `context_ms` before the end of the agreed text and holds at most
`window_ms`, both counted in this shortened speech; a `context_ms` of 0, or one not less than `window_ms`, stops the
daemon at start. When both do not fit, the context gives way, down to two seconds, or to `context_ms` when that is
shorter; only the tentative words that would leave it less are agreed on as they stand. A window goes out only while new
speech came since the last window the live server answered, and once more until an answered one has held the last speech
with `settled_after_ms` of the recording after it; then the client waits for new speech, so a pause costs no request
once the live server has answered. Without `[final]`, one last window goes out after the stop, as below. The last word
two windows in a row agree on is agreed on once `settled_after_ms` of the recording follows it. The defaults suit
Parakeet TDT v3, and the live server gets no term list. Its key comes from its own `api_key_file` or from
`COPPER_DICTATE_LIVE_API_KEY`, never from the final server's, and is not read while `enabled = false`. A live server
that fails or cannot be reached costs one line on stderr per dictation, and one more when the last window after the stop
fails; with a final server, the dictation and its final text go on as without it.

Either server alone works, and one of `[final]` and a `[live]` that is not turned off is required. Without `[final]`,
the live text is the dictation's text: once the microphone stops, the client sends the live server one last window over
the speech it has not answered for yet, waits for its answer, and inserts the whole live text, the agreed and the
tentative words, after the same correction, replacement list and filter as a final text. When that last window fails,
the live text as it stood at the stop is inserted. When a window fails and no later answer holds its speech, the last
window included, the text may miss words: it is inserted all the same, and a desktop notification says so, with the
reason. When there is no live text at all, nothing is inserted and a desktop notification says the live server gave no
text, with its failure when it failed. Nothing is kept for a retry, and `retry` says there is no final server to send a
kept recording to; a recording kept before is named with its path in the daemon's log at start, and can be sent once
`[final]` is configured again.

`[correction]` turns on the correction: `endpoint` and `model` are required, the endpoint being an OpenAI-compatible
chat completions URL (`/v1/chat/completions`), such as a LiteLLM proxy or Ollama. When the final text is back, the
client sends it with the whole term list, also the terms the vocabulary prompt leaves out, and the instructions to fix
only what was misheard, spell the terms as listed, fix punctuation and capitalisation, join sentences a pause split,
drop filler sounds, apply an explicit spoken self-correction and change nothing else, never translating. A spoken
self-correction is a few words, a cue that takes them back ("nee, ich meinte", "Moment", "no wait", "I mean" and the
like) and the words that replace them: "am Freitag, nee, ich meinte am Donnerstag" goes in as "am Donnerstag". A cue
that takes nothing back ("Nein, das geht nicht.", "im Moment"), a cancel without a replacement ("streich das", "scratch
that"), a sentence restarted without a cue and every unclear case stay as spoken; to throw a dictation away, cancel it.
The model first checks each cue word in one short line, then writes the corrected text between `<text>` and `</text>`.
The request carries the standard fields `model`, `temperature` (0) and `messages` only, so a model that thinks by
default needs an alias without thinking on the server's side. The text between the last `<text>` and `</text>` of the
answer is then inserted, and the rest of the answer is dropped. When the correction cannot be reached, answers with an
error, without a text, without one between `<text>` and `</text>`, with a stray `</text>` after it or with one it did
not finish (a `finish_reason` other than `stop`, such as `length`), or takes longer than its time limit, `timeout_ms`
plus 4 ms for every character of the text beyond the first 500 (so about 7 seconds by default for a dictation of about
100 seconds, some 1500 characters), the uncorrected text is inserted, and once it is in, a desktop notification says
why, so you can raise the limit or fix the endpoint; the daemon's log gives the reason too, also with the notifications
off; a `timeout_ms` of 0 stops the daemon at start. The correction runs on every text a dictation or a retry inserts or
copies, before the replacement list and the filter for a repeated last sentence.

`terms` in `[text]` is the term list. With it, every request to the final server carries a vocabulary prompt, the
sentence `This dictation may mention Claude Code and copper-dictate.` with the terms in their order, which helps them
come back spelled as you list them; without it, or with it empty, the request carries no prompt. Whisper keeps only the
last 223 tokens of a prompt, so a term list whose prompt is longer goes into it only with its first terms, as many as
fit, and the daemon says at start how many it leaves out; the length is estimated as the prompt's UTF-8 bytes divided by
two, which is more than Whisper counts for most text. An empty term also stops the daemon at start, and so does a
`terms` or `replacements` still in `[final]`, where it stood before, naming `[text]`. On a final server built on
faster-whisper, the text already transcribed follows the vocabulary prompt and only the last 223 tokens of both are
kept: from the second 30-second window of a dictation on, once the prompt and the text so far pass 223 tokens, the terms
drop out, the ones at the start of the list first. A final text that ends with its last sentence two or more times in a
row, a known side effect of the prompt, is inserted and printed with that sentence once; sentences end at `.`, `!`, `?`
or `…` before whitespace or the text's end (so `1.5` is no end), and are compared after normalising whitespace and case,
without the closing punctuation. This runs on every final text, with or without a term list.

`replacements` in `[text]` is the replacement list, for a misrecognition the vocabulary prompt does not fix: each `from`
phrase in the final text is replaced by its `to`, exactly as written. A phrase matches only as whole words, regardless
of case, and any run of whitespace in the text matches a space between its words; letters, umlauts included, and digits
are word characters, so `Code` leaves `Codes` and `Code2` alone but matches in `Code-Review`. There are no regular
expressions. The final text is read once from start to end: where several entries match at the same place, the earlier
one in the list wins, and the text a replacement puts in is not searched again. A replacement applies wherever its
phrase stands, so make `from` a phrase you never mean as it is, such as a longer, unambiguous one (`Cloud Code` rather
than `Cloud`). Replacements run before the filter for a repeated last sentence, so a repeat that only a replacement
makes equal is kept once too. A `from` that is empty or only whitespace stops the daemon at start, naming its entry.

```sh
copper-dictate install-desktop   # once: the shortcuts and the autostart, see below
copper-dictate daemon   # or by hand; it stops at once, naming the path and the field, if the configuration is incomplete
copper-dictate toggle   # start a recording (Meta+H)
copper-dictate toggle   # stop it; inserts the final text at the cursor and prints it (Meta+H, which only inserts)
copper-dictate cancel   # or discard the running dictation instead (Meta+Shift+H)
copper-dictate retry    # send the kept recording of a dictation the final server failed again; inserts and prints its text
```

`toggle`, `cancel` and `retry` talk to the daemon over `$XDG_RUNTIME_DIR/copper-dictate/daemon.sock`. A recording that
reaches `max_seconds` stops the microphone and waits: nothing is sent and nothing is inserted until the next `toggle`,
which transcribes and inserts it like a normal stop, so the text lands where you are when you stop; a `cancel` discards
it instead. The text, or the error, of a `toggle` that was interrupted before it arrived is printed by the next `toggle`
instead of starting a new recording; when that `toggle` runs with `--no-print`, as from a shortcut, the text is not
printed, and a `retry` before it takes its place, so that text, already inserted, is not printed at all. A `retry`
interrupted that way leaves nothing for the next `toggle`: its text is inserted all the same, and the daemon's log says
the retry went away, with the failure if there was one. A microphone glitch the audio stack recovers from (an overrun, a
device change) does not end the recording; the `toggle` that takes its text also warns on stderr how often the
microphone glitched, with or without `--no-print`. A refused real-time priority loses no audio and is only logged. Any
other microphone error fails the dictation. Before the request, the daemon finds the speech in the recording with
`earshot`, a small voice-activity model that runs on your machine, and keeps 300 ms before the first and after the last
speech; pauses between sentences stay. A recording in which it hears no speech is not sent, nothing is inserted, and
`toggle` says that no speech was heard and exits non-zero. The final server gets `answer_timeout_seconds` (30 by
default) plus the length of the trimmed audio to answer; a server that takes longer fails the dictation. The daemon
opens the microphone at 16 kHz where the device offers that with a 16-bit, 32-bit or float sample format, and resamples
the device's default configuration otherwise; it logs the configuration it opened at the start of each recording.

`cancel` discards the running dictation. During the recording the microphone stops and nothing is sent. During the
transcription the request runs to its end, but its final text is neither inserted nor printed, and the `toggle` that
stopped the recording says the dictation was cancelled and exits non-zero. A new dictation can start right after a
cancel. With no dictation to cancel, `cancel` says so and exits non-zero. A text kept for the next `toggle` is no
dictation to cancel: `cancel` says there is nothing to cancel, and that `toggle` still prints it, unless it runs with
`--no-print`.

### Failures and retry

When the final server cannot be reached, answers with an error, does not answer in time or answers without a text,
nothing is inserted and the daemon keeps the audio it sent in `$XDG_STATE_HOME/copper-dictate/failed-recording.wav`
(`~/.local/state/copper-dictate/` when the variable is unset), a file only your user can read. `copper-dictate retry`
sends it to the final server again and, like the stopping `toggle`, inserts the final text at the cursor of the window
that has the focus then and prints it unless run with `--no-print`; a successful retry deletes the file. One recording
is kept at a time: the next failure of the final server replaces it, a later successful dictation leaves it alone, and
it has no expiry, also across restarts of the daemon; delete the file to discard it. A retry that fails again keeps it,
and so does a `cancel` during a retry, which discards only that attempt. A retry during a recording or a transcription
is refused; without a kept recording, `retry` says there is nothing to retry and exits non-zero, and with one it cannot
read, it names the file and the reason and exits non-zero. When the file cannot be written, the daemon says why on
stderr, and a write that fails leaves no audio behind; when the older recording cannot be deleted either, that one
stays, and the daemon says so. No shortcut runs `retry`.

Every failed dictation and every refused `toggle` or `retry` also shows a desktop notification: the final server failing
(named by the host and port of the endpoint, with the reason, and the status of an HTTP error), the microphone failing,
delivering no audio or not starting, a live server that gave no text without a final server, and a `toggle` while a
transcription runs. Of these failures, only one of the final server offers a Retry action, and only when its recording
is kept; when it could not be kept, the notification says why instead. Two notifications follow a text that did go in,
at the cursor or, from the Retry action, on the clipboard: "Final text not corrected", when the correction failed or ran
out of time, and "Text may miss words", when without a final server the live server failed on speech no later window
held; each gives the reason. A final text that is not pasted, because a modifier key was still held 3 seconds after it
was ready, the daemon could not tell whether one was, or no window read the first piece of a text pasted in pieces,
stays on the clipboard, and a notification "Final text not pasted" says why and to paste it with Ctrl+V, or "Final text
not inserted" when it could not be put on the clipboard either, with the reason. A text pasted in pieces that stops
early leaves the rest on the clipboard: from a later piece on when a modifier key is still held before it or it fails
before its paste key, from a later piece on that no window reads, the last one included, and after a piece once
something fails after its paste key or another application sets the clipboard ("Insertion at the cursor" below has the
details; a first piece that fails before its paste key leaves nothing there, as a text pasted whole does), and a
notification "Final text pasted in part" says why and to paste the rest with Ctrl+V, or that the rest could not be put
on the clipboard, with the reason. Clicking a notification moves the keyboard focus to it, so the Retry action does not
insert: it sends the recording again and puts the final text, as an insertion would paste it, on the clipboard, a
notification "Final text copied" says to paste it with Ctrl+V, and the kept recording is deleted. A final text that
comes back blank is copied nowhere and deletes the recording too, and a notification "Retry gave no text" says so. When
the text cannot be put on the clipboard, the daemon's log gives the reason, the recording is kept, and a notification
"Final text not copied" says why and offers the Retry action again; when the recording is no longer kept by then (a
newer failure replaced it, say), that notification says the text could not be kept either and offers no Retry action. A
notification with the Retry action does not expire, so KDE Plasma keeps it with its action in the notification history
once the popup is gone; it closes once its recording is retried, or at the next failure of the final server. Every
notification names the desktop entry `install-desktop` writes, since Plasma keeps notifications without an installed
desktop entry out of its history: they reach the history once `install-desktop` has run, and without that entry the
Retry action stays in the popup only. Since Plasma removes the actions of a notification whose daemon stopped, a daemon
that starts with a kept recording it can read shows a notification with the Retry action for it, and one with a kept
recording it cannot read names the file and the reason only in its log. A recording without speech is no failure and
shows none, and neither does a `retry` with nothing to retry, which the Retry action says in the daemon's log; when the
Retry action finds a kept recording it cannot read, a notification names the file and the reason. `enabled = false` in
`[notifications]` turns the notifications off; `retry` works all the same. Without a session bus, the daemon says at
start that it cannot show notifications and dictates on; a notification the desktop does not take is named on stderr.

### Shortcuts and autostart

`copper-dictate install-desktop` sets both up on KDE Plasma. It names the binary by the absolute path it runs from, so
run it again after moving the binary. It writes the desktop entry `$XDG_DATA_HOME/applications/copper-dictate.desktop`
(`~/.local/share/applications/` when the variable is unset), whose two actions run `toggle --no-print` on Meta+H and
`cancel` on Meta+Shift+H, and rebuilds KDE's application database with `kbuildsycoca6`, so Plasma's global shortcut
service binds them at once; where `kbuildsycoca6` is missing or fails, it says so, and the shortcuts work from the next
login. After a move of the binary, the shortcuts run the new path only from the next login, since the shortcut service
keeps an entry it already knows; `install-desktop` says so. The desktop's shortcut settings list them under
copper-dictate, and a shortcut changed there stays changed when `install-desktop` runs again. It also writes the systemd
user unit `$XDG_CONFIG_HOME/systemd/user/copper-dictate.service` (`~/.config/systemd/user/` when the variable is unset),
enables it and restarts it, so a daemon the unit already runs gives way to this binary's; a daemon started by hand keeps
the socket, and the run then fails and says to stop that one and restart the unit. The daemon starts with every desktop
session (`graphical-session.target`), stops with it, and restarts after a crash. A second after the start,
`install-desktop` checks that the daemon runs; when it does not, for one with an incomplete configuration, the run fails
and names `journalctl --user -u copper-dictate.service`, which shows the daemon's log. Once the unit runs the daemon, a
change to `config.toml` takes effect after `systemctl --user restart copper-dictate`. Started this way, the daemon does
not see your shell's environment, so give it the API key with `api_key_file`. What `toggle` and `cancel` report when a
shortcut runs them (their status messages, such as that a recording started or a dictation was cancelled, warnings and
errors) goes to the user journal, `journalctl --user`; a failed dictation and a refused `toggle` also show a desktop
notification. No dictated text reaches the journal that way: `--no-print` keeps the final text off `toggle`'s output. A
final text that could not be inserted at the cursor is then nowhere; a dictation the final server failed is kept for
`retry` instead.

### Insertion at the cursor

On KDE Plasma (Wayland), the daemon inserts the final text at the cursor of the focused window, and a `toggle` run
without `--no-print` still prints it. Line breaks in the text become spaces and other control characters are dropped, so
a dictation never presses Enter or sends an escape sequence; a text of whitespace alone is not pasted. The daemon sets
the text as the clipboard and the primary selection, marked so Klipper keeps no copy, and sends Shift+Insert, which
pastes in terminals and in GUI text fields alike. The key waits until the desktop reports no modifier key held (Shift,
Ctrl, Alt, Meta and the like; Caps Lock or Num Lock turned on do not count): a text ready while you still hold the Meta
of Meta+H would otherwise reach the window as Meta+Shift+Insert, which pastes nothing. After the paste, the daemon puts
back what the clipboard and the primary selection held before (text, HTML, file lists and one image type, up to 64 MiB
per selection), 200 ms after the window read the text or after `restore_timeout_ms` when nothing read it. Contents a
password manager marked are not kept, so that selection is left empty, and a selection another application set in the
meantime is left as it is. Of the types it keeps, one that does not come back is named on stderr with the reason. When a
modifier key is still held 3 seconds after the text was ready, or the desktop has not said by then whether one is, the
daemon does not paste: it sets the text as the clipboard alone, without the Klipper mark, leaves it there instead of
putting the previous contents back, and a notification says so. The final text of a notification's Retry action is set
as the clipboard alone and without that mark, so Klipper's history keeps it, and it stays there until another
application sets the clipboard; a dictation in between puts it back like any previous contents.

A text longer than `piece_max_chars` (800 by default) is pasted in pieces, one after another, since Claude Code shows a
paste of more than 800 characters only as "[Pasted text #N]" and judges each paste alone. The limit counts UTF-16 code
units, as Claude Code does, so an umlaut counts once and an emoji twice. A piece ends after the last sentence end (".",
"!", "?" or "…" before a space) within the limit, or else before the last space, or, within a longer word, at the limit;
the space at a cut starts the next piece, so the pieces together are the text. The previous contents are kept once
before the first piece and come back after the last; each piece waits, as the first does, until no modifier key is held,
and the next follows once the window has read it. When the pieces stop early, the ones already pasted stay, the rest of
the text is set as the clipboard alone, as above, and a notification "Final text pasted in part" says why. They stop
before a later piece when a modifier key is still held 3 seconds into the wait for it, or the desktop has not said by
then whether one is, or when that piece fails before its paste key: the rest then starts with that piece, and when a
modifier key was held or its state unknown, a clipboard another application set meanwhile is what the notification
names. When no window reads a piece within `restore_timeout_ms`, the last one included, the rest starts with that piece
too; when it is the first, the whole text goes on the clipboard instead and the notification is "Final text not pasted".
They stop after a piece when something fails once its paste key was sent, or another application sets the clipboard
meanwhile: the rest then starts with the next piece, and after the last piece there is none. A first piece that fails
before its paste key leaves nothing on the clipboard, as a text pasted whole does. A primary selection another
application sets between pieces is kept and comes back at the end in place of the previous contents, while the later
pieces still go there for the paste key. `piece_max_chars = 0` pastes every text in one piece.

The key goes through the desktop's remote-control portal. At the first start Plasma asks for the permission in a "Remote
Control" dialog; with "Allow restoring on future sessions" ticked, later starts only show a notification, as the daemon
keeps the portal's token in `$XDG_STATE_HOME/copper-dictate/remote-desktop-token` (`~/.local/state/copper-dictate/` when
the variable is unset). Without a Wayland session, without `ext-data-control` on the compositor, or with the portal
missing, it says once on stderr why it cannot insert and keeps dictating, with the text on the output of `toggle` and
`retry` only; the Retry action of a notification then cannot copy its text either, keeps the recording and says so. A
final text that ends while the daemon's first remote-control session starts is not inserted either, while the text of a
Retry action during that start is copied once the start is done. When one insertion fails, the daemon puts the previous
contents back where it can, says on stderr what failed and whether the paste key had been sent (then the text may be at
the cursor all the same), and tries again with the next dictation. If the remote-control session has ended, that
dictation opens a new one with the saved token as it starts, since the desktop reports a modifier key only when it
changes. A session that opens only at the paste (the one at the dictation's start failed, the session ended during the
recording, or a `copper-dictate retry` found none open) cannot know of a Meta still held, so the daemon does not paste
then either: the text stays on the clipboard, and the notification says the key state was unknown. Plasma shows no "End"
for this session in its tray: the remote control ends when the daemon stops. After the portal ended the session itself
(when it restarts, for one) or the permission was denied, also at the daemon's start, the daemon deletes the token, so
the next dictation shows the dialog again, after a restart of the daemon as well.

### Overlay

While a dictation runs on KDE Plasma (Wayland), a small pill shows at the bottom centre of the active screen, 24 px
above the panel. White bars follow the microphone's loudness; one minute before `max_seconds` (halfway for a limit under
two minutes) they turn orange and the time left counts down beside them; at the limit a solid red line in place of the
bars and "Limit reached" say that the microphone stopped; blue bars that swell from the middle say that the final text
follows. With the live preview on, the pill grows into a card once the live server's first words arrive: up to three
lines of live text, at most 720 px wide, stand above the bars, the newest at the bottom, the agreed text in white and
the tentative text, which may still change, in grey. The words an answer of the live server adds to the agreed text turn
white one at a time, at even steps within `interval_ms` and none later than `interval_ms` after their answer, so that
the agreed text grows word by word; those still grey when the microphone stops turn white at once. The live text stays
until the dictation ends. The pill sinks out once the dictation ends: its text is on the way to the cursor, it held no
speech, it is cancelled or it fails. It takes neither the keyboard focus nor a click, so typing and clicks reach the
window beneath. A retry shows no overlay.

The overlay is a process of its own, `copper-dictate overlay`, that the daemon starts with itself and feeds the events
[docs/overlay-protocol.md](docs/overlay-protocol.md) describes on its standard input; it ends with the daemon. When it
cannot start, ends, or leaves its full input unread for two seconds (then the daemon ends it), the daemon says so on
stderr, the dictation goes on without it, and the next dictation starts it again. Its text is in Plasma's UI font, which
it finds with `fc-match` (fontconfig); without a font it shows the wave alone. Without a Wayland session there is no
overlay.

## Live server

`deploy/live-server/` runs a live server with Docker Compose:
[NeMo-Speech.cpp](https://github.com/NVIDIA/NeMo-Speech.cpp) v0.3.1 (Apache-2.0) serving
[Parakeet TDT 0.6B v3](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3) (CC-BY-4.0, by NVIDIA) for German and English
on its transcriptions endpoint, for the client's live preview. Compose builds the image on your machine from the
Dockerfile beside it, which downloads NeMo-Speech.cpp's release archive and checks it against its sha256; the archive
holds a ready build, so the build takes seconds plus the packages it installs. No model is in the image: at its first
start the container downloads the model, a Q8_0 GGUF of about 714 MB, from Hugging Face at a pinned revision into the
volume `model` and checks its sha256. A download that does not match is deleted and the container exits, and Docker
starts it again, which downloads the model again, until `docker compose --profile cpu down` stops it. At every later
start the model in the volume is checked again, and downloaded again when it does not match, as after a change of the
pinned model.

The default service, `live-server`, runs NeMo-Speech.cpp's Vulkan build on the GPU it gets as `/dev/dri`. To use it, the
container joins the group that owns the GPU's render node, and that group's id differs from host to host; put it in a
`.env` file beside `compose.yaml`, which Compose reads on every run:

```sh
cd deploy/live-server
echo "RENDER_GID=$(getent group render | cut -d: -f3)" > .env
docker compose up -d                   # the Vulkan build on the GPU
docker compose up -d live-server-cpu   # or the CPU build, on a machine without a usable GPU
curl http://127.0.0.1:8080/ready       # "ready":true once the model is loaded
curl -F file=@speech.wav http://127.0.0.1:8080/v1/audio/transcriptions
```

Run one of the two, as both take the same port. Without `RENDER_GID` the Vulkan service does not start and the error
names the group `render`. The live endpoint is `http://<host>:8080/v1/audio/transcriptions` with the model
`parakeet-tdt-0.6b-v3.oss-align.q8_0`, the id `/v1/models` lists; a request without `model` gets this one.

The port is published on `127.0.0.1` only, so only this machine reaches it, and `LIVE_SERVER_PORT` in `.env` changes it.
For a client on another machine, publish it on every network interface and give the server a key, which it then asks of
every request to its API as `Authorization: Bearer <key>` (`/ready` needs none); the client's live preview sends it. The
server still speaks plain HTTP, so the key and the audio cross the network unencrypted:

```sh
echo "LIVE_SERVER_ADDRESS=0.0.0.0" >> .env
echo "NEMO_SPEECH_HTTP_API_KEY=$(openssl rand -hex 32)" >> .env
docker compose up -d                   # the Vulkan build on the GPU
docker compose up -d live-server-cpu   # or the CPU build
```

After the repository's pins changed, `docker compose up -d --build` rebuilds the Vulkan service's image and
`docker compose up -d --build live-server-cpu` the CPU service's; `docker compose --profile cpu down --volumes` removes
the containers of both services and the downloaded model. NeMo-Speech.cpp's licence and notices are in the image under
`/opt/nemo-speech/share/licenses/`.

## Gateway

`copper-dictate gateway` offers the final text, the live text and the correction to other clients, such as
[Dictate](https://github.com/DevEmperor/DictateKeyboard) on Android, on a server beside your transcription server. It
reads `gateway.toml` in copper-dictate's configuration directory (`$XDG_CONFIG_HOME/copper-dictate/`,
`~/.config/copper-dictate/` when the variable is unset), or the file `--config` names:

```toml
[gateway]
listen = "0.0.0.0:8090" # the IP address and port the gateway listens on
api_key_file = "gateway.key" # the key every client sends as "Authorization: Bearer <key>"; required

[final]
endpoint = "http://127.0.0.1:8080/v1/audio/transcriptions"
model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
# api_key_file = "final.key"
# answer_timeout_seconds = 30 # how long the server may take to answer, beyond the recording's length; 30 when left out

# [live] # the live text while a client streams; without this section there is none
# kind = "transcription"
# endpoint = "http://127.0.0.1:8080/v1/audio/transcriptions"
# model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
# api_key_file = "live.key"
# interval_ms = 300 # the least time between the starts of two windows; 300 when left out
# context_ms = 10000 # the shortened speech a window reaches back before the end of the agreed text; 10000 when left out
# window_ms = 15000 # the most shortened speech a window holds, more than context_ms; 15000 when left out
# settled_after_ms = 1000 # the recording after a last word before it is agreed on; 1000 when left out
# enabled = true # false turns the live text off and keeps the section; true when left out

# [correction] # the Dictate endpoint's language model; without this section the endpoint answers 404
# endpoint = "http://litellm.lan:4000/v1/chat/completions"
# model = "claude-haiku"
# api_key_file = "correction.key"
# timeout_ms = 3000 # as in the client's [correction]; 3000 when left out
# enabled = true # false turns the correction off and keeps the section; true when left out

[text]
# terms = ["Claude Code", "copper-dictate"] # the term list for the vocabulary prompt and the correction
# replacements = [{ from = "Cloud Code", to = "Claude Code" }] # the replacement list for the Dictate endpoint

[recording]
# max_seconds = 900 # the most audio one commit or upload may hold; 15 minutes when left out
```

A relative key file counts from the configuration file's directory. The gateway reads every key from its file, none from
the environment; without `api_key_file` in `[final]`, `[live]` or `[correction]`, that server's requests carry no key.
`[live]`, `[correction]` and `replacements` take the settings of the client's, with the same rules (see
[Usage](#usage)). A missing or invalid key file, an address without a port, a `max_seconds` under 1, an empty `from` or
an invalid `[live]` or `[correction]` stops the gateway at start. SIGTERM, which `docker stop` and systemd send, stops
it with a line in its log and exit status 0; a dictation still open then ends without its final text.

A client connects to `ws://<host>:<port>/v1/realtime`, the path OpenAI's realtime API uses (Dictate derives it from the
base URL `http://<host>:<port>/v1`), with the gateway's key in the `Authorization` header; a request without it, or with
another key, gets `401`, and one to another path `404`. The gateway speaks plain `ws://` and `http://`: put a reverse
proxy in front of it for TLS. It reads the events Dictate sends: a `session.update` whose audio format, when it names
one, is `audio/pcm` at 24 kHz, the audio as base64 `input_audio_buffer.append`, and an `input_audio_buffer.commit` when
the client stops. At the commit, it trims the audio since the last commit to its speech, sends it as 16 kHz mono WAV
with the vocabulary prompt and the session's language to the final server, and answers with one
`conversation.item.input_audio_transcription.completed` that holds the final text, once the final server has answered. A
recording without speech gets an empty text and sends nothing to the final server. When the final server fails, the
client gets an `error` event and the gateway's log, on stderr, says why. A commit without audio since the last one gets
an `error` event (`input_audio_buffer_commit_empty`) and a line in the log, not an empty text. Audio since the last
commit longer than `max_seconds` gets one `error` event and a line in the log: the gateway discards it and the rest of
that audio up to the next commit, which then gets no answer, and the next item gets a new `item_id`. The gateway does no
turn detection of its own, so a `session.update` whose `turn_detection` is not `null` gets an `error` event. Another
audio format, another event or a binary frame also gets an `error` event. The model a client names is not used: the
final server gets the configured model. The language the `session.update` names in `audio.input.transcription`, as
`language` or, for the gpt-transcribe models, as the first of `languages`, goes to the final server with each commit
after it; without one, the final server detects the language unless it has a default of its own.

Dictate's voice keyboard and its system voice input record without the realtime API and post the finished recording to
the gateway's transcriptions endpoint, `POST /v1/audio/transcriptions`, on the same port and behind the same key, as
OpenAI's Audio Transcriptions API takes it: a `multipart/form-data` form whose `file` is a WAV of 16-bit PCM in one or
two channels at any sample rate, which Dictate uploads unless the recording is over 16 MiB (about 8 minutes at its 16
kHz). The gateway trims the recording to its speech, sends it as 16 kHz mono WAV with the vocabulary prompt to the final
server, and answers `{"text": "…"}`, or, with `response_format` `text`, the bare text as `text/plain`; a recording
without speech gets an empty text and sends nothing to the final server. A `language` the form names, or else the first
of its `languages[]`, as Dictate sends it for the gpt-transcribe models, goes to the final server, which otherwise
detects the language unless it has a default of its own; the form's `prompt`, Dictate's style prompt and the end of the
previous dictation, is not used, and neither is its `model`. Another container, such as the m4a Dictate packs a larger
recording into, gets `400` (`unsupported_audio_format`), another `response_format` `400`, a recording without audio
`400` (`audio_too_short`) and a recording longer than `max_seconds` `413` (`recording_too_long`), each with a line in
the log; when the final server fails, the client gets `422` (`final_text_failed`) and the log says why. The body may
hold `max_seconds` of 16-bit stereo at 48 kHz and 1 MiB more (about 173 MB at the default 15 minutes); a larger one gets
`413` unread.

With `[live]`, the gateway follows each item's audio as the client does a dictation's: it sends windows of its speech,
its pauses shortened, to the live server at most every `interval_ms` while new speech comes and until the live server
has answered for the last of it, and sends the client the words newly added to the agreed text (as under Usage), one
word per `conversation.item.input_audio_transcription.delta` with the item's `item_id`: the words one answer adds go out
at even steps within `interval_ms`, together with those still held, none held longer than `interval_ms`, so that the
client's preview grows word by word. It never sends tentative words, since a client such as Dictate appends every delta
and cannot take words back; a delta after the first starts with the space before its word, so the deltas add up to the
agreed text. The live text of an item ends at its commit: the words still held go out right before its `completed` or
`error`, no delta follows that event, and its final text replaces the live text. A failing live server costs the live
text, not the final text, and one line per item in the log at the item's end, with the client's address.

With `[correction]`, the gateway serves the Dictate endpoint for Dictate's rewording at `POST /v1/chat/completions` on
the same port and behind the same key: point Dictate's rewording provider at the base URL `http://<host>:<port>/v1` with
the gateway's key, and let a prompt run after each dictation (an auto-apply prompt). Turn off Dictate's auto-formatting,
whose request holds no `<text>` frame and gets `400`, and its custom words and its mappings, so that the term list and
the replacement list come from `gateway.toml` alone. The endpoint reads the Chat Completions request Dictate sends and
takes the text between `<text>` and `</text>` at the end of its last user message; the rest of Dictate's prompt is not
used. The correction gets that text with copper-dictate's instructions and the whole term list, as the client's does,
with the same time limit, and the replacement list, then the filter for a repeated last sentence, run on what it
returns. The answer is a `chat.completion` whose one choice holds the result as the assistant's message. A request
without that frame gets `400`, and a correction that fails or runs past its time limit `422`, each with an error in
OpenAI's shape and the reason in the gateway's log; Dictate then keeps the text it sent and says it was not corrected,
and the replacement list does not run on it. Without `[correction]`, or with it turned off, the endpoint answers `404`
and the log says the correction is not configured. Dictate does not send a request again after a `422` or a `404`, as it
would after a `5xx`, so its notice comes at once and a failed correction is paid for only once. The gateway checks a
request's path and key before it reads its body: one to the Dictate endpoint or the gateway's transcriptions endpoint
without the gateway's key gets `401`, and any other request that is not a WebSocket upgrade `404`. One to the Dictate
endpoint whose body is over 1 MiB gets `413`. One to either endpoint with the gateway's key and a transfer coding
instead of a `Content-Length` gets `411`; any request with a head over 16 KiB gets `431`, and one that is not HTTP
`400`. A request has 10 seconds to come whole, and as long again as its declared body takes at 1 Mbit/s, so an uploaded
recording of 10 MB has 90 seconds; one whose head has not come by then is closed with a line in the log, and one whose
body has not gets `408` (`request_timeout`) first. After a refusal before the body is read, the gateway stops writing
and reads at most 64 KiB or 2 seconds more of the body before it closes the connection, so that a client still sending
gets the answer instead of a reset.

### In a container

`deploy/gateway/` runs the gateway with Docker Compose beside the live server of `deploy/live-server/` (see
[Live server](#live-server)). Compose builds the image on your machine from the repository: a Rust image builds the
binary without the `desktop` feature, with the toolchain `rust-toolchain.toml` pins, and a Debian slim image, with the
CA certificates added, runs it. No image is published, and the image holds no configuration and no key. The container
runs `copper-dictate gateway --config /config/gateway.toml` as user 1000, with `/config` the directory `config/` beside
`compose.yaml`, mounted read-only: put `gateway.toml` and its key files there, readable only by user 1000. Git ignores
that directory. The container joins the network of the live server's Compose project,
`copper-dictate-live-server_default`, so start the live server first; on that network the gateway reaches it as
`live-server` (or `live-server-cpu`) on port 8080, for the final text as well as the live text. The gateway listens on
port 8090 inside the container:

```toml
[gateway]
listen = "0.0.0.0:8090"
api_key_file = "gateway.key"

[final]
endpoint = "http://live-server:8080/v1/audio/transcriptions"
model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"

[live]
kind = "transcription"
endpoint = "http://live-server:8080/v1/audio/transcriptions"
model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
```

When the live server asks for a key (`NEMO_SPEECH_HTTP_API_KEY`), put it in a file in `config/` too and name it in
`api_key_file` of `[final]` and `[live]`. Then:

```sh
cd deploy/gateway
mkdir -m 700 config
(umask 077; openssl rand -hex 32 > config/gateway.key)   # the key a client such as Dictate sends
# write config/gateway.toml as above
sudo chown -R 1000:1000 config                           # only when your own user is not user 1000
docker compose up -d
docker compose logs gateway                              # "listening at 0.0.0.0:8090"
```

The port is published on `127.0.0.1` only, so only this machine reaches it. `GATEWAY_ADDRESS` and `GATEWAY_PORT` in a
`.env` file beside `compose.yaml` change that, as for the live server: `GATEWAY_ADDRESS=0.0.0.0` lets a phone on the
network reach it, still in plain `ws://` and `http://`. Without `config/gateway.toml` the container exits and its log
names the missing file, `/config/gateway.toml`; with an invalid one it names the problem. Docker then starts it again
until `docker compose down` stops it. `docker compose stop` and `docker compose down` send SIGTERM, which reaches the
gateway as the container's first process, so the container stops at once, without Docker's 10-second wait. To run a
release, check out its tag and build again: `git checkout v<version>` and `docker compose up -d --build`.
`docker compose down` removes the container and `docker image rm copper-dictate-gateway` the image.

## Development

The toolchain comes from [mise](https://mise.jdx.dev/): `rust-toolchain.toml` pins Rust, `mise.toml` the cargo tools and
deno. Building also needs the ALSA development files and `pkg-config` (Debian and Ubuntu: `libasound2-dev pkg-config`),
and the tests fontconfig and a font (`fontconfig fonts-dejavu-core`). What only the desktop client uses (the daemon, the
platform parts, the microphone, the kept recording, the dictation session and its configuration) sits behind the
`desktop` Cargo feature, which is on by default. A build for a server leaves it out with
`cargo build --release --no-default-features`: that binary has only the `gateway` subcommand, needs neither the ALSA
development files nor `pkg-config`, and holds no ALSA, Wayland or D-Bus code; `mise run server` lints, builds and tests
it that way, and `scripts/check-server-build.sh` checks the libraries it needs. The gate also builds the gateway's
container image and runs it, which needs Docker or Podman, and `curl`.

```sh
mise run setup   # install the toolchain, the cargo tools and deno, enable the repository's git hooks
mise run gate    # most of CI's checks, run locally (the list: mise.toml)
```

The client is one binary crate, its modules grouped by role. `src/session.rs` is the core, the platform-independent
logic of a dictation, with what it shares with the gateway (the recording and the interfaces of the speech detection,
the final server, the correction and the live server) in `src/dictation.rs` and the replacement list and the filter for
a repeated last sentence in `src/text.rs`. `src/audio/` holds the audio source (the microphone and its resampling to 16
kHz mono), the speech detection that finds where to cut the silence, the WAV encoding and the reading of an uploaded
WAV, and the file that keeps the recording of a dictation the final server failed, `src/servers/` the clients of the
servers (the final server's, with its vocabulary prompt, the live server's, with the agreement of its windows, and the
correction's), `src/platform/` the platform parts (today the insertion on KDE Plasma: the clipboard through
`ext-data-control`, the remote-desktop portal and its emulated keyboard, and which clipboard contents are kept and when
they come back; the desktop notifications of failures and their Retry action; the overlay on KDE Plasma: the layer-shell
surface it draws on, the reading of the daemon's events, the scene and its motion, and the painting of the pill or card
and its text; and the setup `install-desktop` runs on KDE Plasma, which writes the shortcuts' desktop entry and the
autostart's systemd user unit), and `src/daemon.rs` the daemon, with the socket protocol it shares with `toggle`,
`cancel` and `retry`, and the framing of the overlay's standard input, in `src/daemon/protocol.rs`, the client of those
three commands in `src/daemon/client.rs`, the overlay process it starts and feeds in `src/daemon/overlay.rs` and the
desktop's configuration file in `src/daemon/config.rs`. The sections and keys the desktop's and the gateway's
configuration share (`config.rs`), the XDG directories (`xdg.rs`) and the log lines (`log.rs`) sit at the top, and
`src/gateway.rs` is the gateway, with the realtime protocol's events in `src/gateway/realtime.rs`, the audio of an item
as the live server follows it and its deltas in `src/gateway/live.rs`, the Dictate endpoint in `src/gateway/dictate.rs`,
the transcriptions endpoint's upload in `src/gateway/transcriptions.rs`, the reading of a request's head, its body and
its `multipart/form-data` form and the writing of an HTTP answer in `src/gateway/http.rs` and its configuration in
`src/gateway/config.rs`; `tests/gateway.rs` runs it as a process against a fake final server, a fake live server and a
fake correction server, and `tests/ci.rs` checks that CI lints and builds with and without the `desktop` feature and
that the gate lints, builds and tests without it. Beside the crate, `deploy/live-server/` holds the live server's
reference deployment, which `tests/live_server.rs` tests, and `deploy/gateway/` the gateway's, which
`tests/gateway_image.rs` tests and `scripts/check-gateway-image.sh` builds and runs as a container
(`mise run
gateway-image`, CI's `gateway-image` job).

## License

MIT — see [LICENSE](LICENSE).
