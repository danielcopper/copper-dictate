# copper-dictate

Self-hosted live dictation for Linux desktops: live text while the user speaks, an accurate final text when they stop.
This glossary fixes what the project's terms mean; the decisions behind them are in `docs/adr/` and the issues.

## Language

### Dictation

**Dictation**:\
Speech turned into text at the cursor. A dictation is one run from start to stop, with its recording, its final text
and, with the live preview, its live text; a cancel discards it.

**Live text**:\
The provisional text the live server returns while the user speaks: its agreed text, which stays, and its tentative
text, which may still change.\
_Avoid_: partial result, interim text

**Agreed text**:\
The front of the live text that no longer changes: with a transcriptions endpoint as the live server, the words two
windows of the recording in a row agree on, and, as they stand, the oldest words of a tentative text that, with two
seconds before it, or `context_ms` when that is shorter, no longer fits in one window.\
_Avoid_: settled text, stable text

**Tentative text**:\
The newest words of the live text, after its agreed text; the live server's next answer may still change them.\
_Avoid_: pending text, unstable text

**Live preview**:\
The live text, shown in the overlay while the user speaks. It is optional: without it, a dictation still ends in its
final text.\
_Avoid_: live transcript

**Final text**:\
The accurate text of a whole recording, computed once by the final server when the user stops. It is the text inserted
at the cursor, after its correction; with only a live server, the live text at stop takes its place.\
_Avoid_: final transcript, result

**Correction**:\
The optional repair of the final text by a language model with its context, the whole text and the term list: words
misheard where the context makes the right one clear, the spelling of terms from the term list, punctuation, sentences a
pause split, filler sounds dropped, and a spoken self-correction applied. It never replaces a word heard right,
rephrases, translates, adds or drops anything else. When it fails or runs past its time limit, the final text is
inserted uncorrected.\
_Avoid_: post-processing, cleanup, rewrite

**Spoken self-correction**:\
A few words the user takes back while speaking, with a cue ("nee, ich meinte", "no wait") and the words that replace
them; the correction keeps only the replacement. A cue that takes nothing back, a cancel without a replacement ("streich
das", "scratch that"), a sentence restarted without a cue and every unclear case stay as spoken.\
_Avoid_: self-repair, retraction

**Retry**:\
Sending the recording of a dictation whose final text failed to the final server again, and inserting the final text it
returns, or putting it on the clipboard when the retry comes from the notification. The recording is kept for it until a
retry succeeds or the next dictation the final server fails replaces it.

### Servers

**Live server**:\
The existing speech server that turns the audio into live text while the user speaks. Its address in the configuration
is the live endpoint.\
_Avoid_: preview server, streaming server

**Final server**:\
The existing transcription server that turns the whole recording, its silence trimmed, into the final text. Its address
in the configuration is the final endpoint.\
_Avoid_: Whisper server

**Correction server**:\
The existing chat server whose language model runs the correction. Its address in the configuration is the correction
endpoint.\
_Avoid_: LLM server

**Transcriptions endpoint**:\
OpenAI's `/v1/audio/transcriptions`, which takes a whole recording as a form upload and answers its text, on any server
that offers it: the final server, a live server of that kind, and the gateway, which answers it with the final text.\
_Avoid_: transcription endpoint, batch endpoint, upload endpoint

**Gateway**:\
copper-dictate's server that offers the client's orchestration of the existing servers to other clients, such as Dictate
on Android, over a protocol they already speak; `copper-dictate gateway` runs it. It serves no model of its own.\
_Avoid_: proxy, relay

**Dictate endpoint**:\
The gateway's OpenAI-compatible chat completions endpoint for Dictate's rewording: it takes the text between the
`<text>` and `</text>` tags of Dictate's request, runs the correction, the replacement list and the filter for a
repeated last sentence on it, and answers the result. It works only with that frame of Dictate's requests.\
_Avoid_: rewording proxy, adapter

### Client

**Core**:\
The platform-independent part of the client that runs a dictation: audio and start, stop, cancel and retry go in; what
the overlay shows and the text to insert come out. The counterpart of the platform parts.

**Platform part**:\
A part of the client that depends on the desktop it runs on, such as the shortcut, the insertion at the cursor and the
overlay. Each stands behind an interface, so another desktop gets its own without a change to the core.\
_Avoid_: adapter, integration, plugin

**Overlay**:\
The small window that shows a dictation while it runs: that it is recording, the live preview, or the notice that the
final text follows. It takes neither focus nor clicks.\
_Avoid_: popup, HUD

**Piece**:\
One paste of a final text too long for a single one: the insertion pastes such a text in pieces, one after another, each
short enough that Claude Code shows it in full, cut at a sentence end where one fits.\
_Avoid_: chunk, part

### Spelling

**Term list**:\
The user's own words, such as names and technical terms, kept in the configuration and spelled as they must appear in
the final text.\
_Avoid_: dictionary, hotwords, word list

**Vocabulary prompt**:\
A natural sentence built from the term list that goes to the final server with the recording, so that the final text
spells those terms right.\
_Avoid_: initial prompt, context prompt

**Replacement list**:\
Pairs kept in the configuration, each a recurring misrecognition and the text that replaces it in the final text; it
fixes what the vocabulary prompt cannot.\
_Avoid_: substitution list, autocorrect
