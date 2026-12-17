# Overlay protocol

The overlay is a process of its own: the daemon, in a Wayland session, starts `copper-dictate overlay` when it starts
itself and writes the overlay's events to that process's standard input. A dictation that starts while the overlay
process is gone (it could not start, it ended, or the daemon ended it for leaving its full input unread) starts it
again. Nothing else feeds the overlay: there is no socket, and the end of its standard input tells the overlay that the
daemon is gone, so it ends too (#14, D1, D4 and D5).

## Framing

Every event is one JSON object on one line, ended by a line feed, in the framing the daemon's socket uses
(`src/daemon/protocol.rs`). The member `event` names the event; the members after it are its fields, in the order the
table lists them. An overlay skips a line it cannot read and goes on with the next.

## Events

| Event          | Fields                        | When the daemon sends it                                                                                          |
| -------------- | ----------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `recording`    | none                          | A dictation starts: the microphone records.                                                                       |
| `level`        | `dbfs`: number                | About 30 times a second while the microphone records (`recording`, `limit_near`).                                 |
| `live_text`    | `agreed`, `tentative`: string | The live text changed or an agreed word is revealed while the microphone records; only with the live preview on.  |
| `limit_near`   | `seconds`: whole number       | The recording limit is near; `seconds` is the time left, rounded up.                                              |
| `at_limit`     | none                          | The microphone stopped at the recording limit; the dictation waits for a `toggle` or a `cancel`.                  |
| `transcribing` | none                          | A `toggle` ended the recording or its wait at the limit; its final text is on the way, unless it holds no speech. |
| `done`         | none                          | The dictation ended: its final text went to the insertion, or it held no speech.                                  |
| `cancelled`    | none                          | A `cancel` discarded the dictation.                                                                               |
| `failed`       | none                          | The dictation failed: the recording, the final server, or, without one, the live server gave no text.             |

Without a final server, the live text at stop takes the final text's place in `transcribing` and `done`.

`dbfs` is the RMS loudness of the last 33 ms of the recording in dBFS, rounded to a tenth of a decibel: 0 is full scale,
and digital silence is -120. The protocol carries the measurement; how the overlay draws it is the overlay's own.

`live_text` carries the whole live text as far as the overlay shows it, so each one replaces the one before: `agreed` is
the end of the agreed text as far as it is revealed, which stays, and `tentative` the text after it: the agreed words
not yet revealed, then the tentative text, which may still change. Each is at most its last 400 characters, cut at the
start of a word unless a single word is longer, without control characters, and with every run of whitespace one space
(#15, D10).

The daemon reveals the words each answer of the live server adds to the agreed text one at a time, after the words still
waiting from the answer before: the first word waiting at once, the others at even steps within the live interval
(`interval_ms` in `[live]`), none later than one interval after its answer (#92). When the microphone stops, one last
`live_text` before `at_limit` or `transcribing` reveals the words still waiting.

`limit_near` comes one minute before the recording limit, or halfway for a limit under two minutes (#14, D7); the
overlay counts the time left down by itself from there.

## Order

A dictation's events come in this order, `level` and `live_text` between the others while the microphone records:

1. `recording`
2. `limit_near`, when the recording gets near the limit
3. `at_limit`, when the recording reaches the limit
4. `transcribing`, after the `toggle` that stops the dictation
5. one of `done`, `cancelled` and `failed`, which ends the dictation; the overlay hides

A `cancel` ends a dictation at any of these steps with `cancelled`. No `level` or `live_text` comes after `at_limit` or
`transcribing`. A retry (`copper-dictate retry` or the notification's Retry action) is no dictation and sends no events
(#14, D8).

When the overlay does not take its events in time, the daemon queues events for it; beyond 64 waiting events each new
event displaces the oldest waiting `level`, and no other event is ever dropped, so a dictation never waits for its
overlay (#14, D12 and D15). An overlay that leaves a write unfinished for two seconds (its standard input full) counts
as gone: the daemon ends it, says so on stderr, and the next dictation starts it again (#14, D14).

## Examples

One line of each event, as the daemon writes it:

```text
{"event":"recording"}
{"event":"level","dbfs":-23.5}
{"event":"live_text","agreed":"Please look at the rebase onto main and","tentative":"check whether"}
{"event":"limit_near","seconds":60}
{"event":"at_limit"}
{"event":"transcribing"}
{"event":"done"}
{"event":"cancelled"}
{"event":"failed"}
```
