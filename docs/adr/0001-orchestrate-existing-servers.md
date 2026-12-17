---
status: accepted
decided: 2026-11-26
updated: 2026-12-17
---

# Orchestrate existing servers instead of shipping a model server

Decided in the PRD, [#4](https://github.com/danielcopper/copper-dictate/issues/4) (D2), extended in
[#44](https://github.com/danielcopper/copper-dictate/issues/44) (D1, D2, D19 and D20), and updated for the gateway in
[#73](https://github.com/danielcopper/copper-dictate/issues/73) (D13),
[#76](https://github.com/danielcopper/copper-dictate/issues/76),
[#77](https://github.com/danielcopper/copper-dictate/issues/77) and
[#94](https://github.com/danielcopper/copper-dictate/issues/94).

## Context

A dictation with a live preview uses two models: a fast one for the live text while the user speaks, and an accurate one
for the final text when they stop. A self-hoster may already run a transcription server, such as an OpenAI-compatible
Whisper server on a GPU, and wants the client to use it rather than run a second Whisper beside it (#4, user story 30).
A language model can then repair what the transcription misheard, and a self-hoster may already reach one through an
OpenAI-compatible chat endpoint.

## Decision

The client orchestrates existing servers: the final text comes from an OpenAI-compatible `/v1/audio/transcriptions`
endpoint, the live text from a live server of one of two kinds, a realtime WebSocket server that streams text or a
transcription endpoint the client sends short windows of the recording to, and the optional correction of the text from
an OpenAI-compatible `/v1/chat/completions` endpoint (#44, D2). Either the final server or the live server alone works:
without a final server, the live text at stop takes the final text's place (#44, D1 and D19). Which models they serve is
configuration, not code.

copper-dictate serves no model of its own. Besides the desktop client, `copper-dictate gateway` offers the same
orchestration of the existing servers to other clients, such as Dictate on Android, over a protocol they already speak,
OpenAI's realtime transcription WebSocket and, for a finished recording, its audio transcriptions endpoint, and, for
Dictate's rewording, an OpenAI-compatible chat completions endpoint that runs the client's correction, replacement list
and filter for a repeated last sentence; it is a server only in that it serves that orchestration, and its live text,
final text and correction come from the same live, final and correction servers the client uses (#73, D13; #76; #77;
#94).

## Considered options

- **Orchestrate existing servers** (chosen). The client connects to the final server and the live server the user
  configures, and, optionally, the correction endpoint; the final server can be an OpenAI-compatible transcription
  server the user already runs.
- **A server of its own**, shipped with the client, serving both models. It would sit beside the transcription server a
  self-hoster already runs, a second Whisper next to the first, and copper-dictate would maintain the model serving
  itself.
- **RealtimeSTT** as the server, with its live and final models. Not adopted: it loads its own Whisper on the GPU beside
  the existing one, sends no prompt to its final model (so no vocabulary prompt reaches it), and cannot call an external
  final server.

## Consequences

- The client speaks the protocols of the servers it orchestrates and follows their changes. Its tests run against small
  local fake servers that stand in for them; no CI test runs against real ones (#4, D13).
- The client builds the vocabulary prompt from the term list and sends it with the final request, and sends the whole
  term list with the correction's request; the correction, then the replacement list, then the filter for a repeated
  last sentence run in the client, in that order (#44, D20).
- A live model that cannot stream gets its live text from windows the client cuts and sends again and again; the client
  keeps the part two windows in a row agree on (#42, D9). That is client logic, not server code.
- The live server is a second server to run, so the live preview is optional: with only a final server, the client still
  dictates, and with only a live server too (#44, D1). The correction is a further optional server; without it, the text
  goes in as transcribed.
- The gateway is a server copper-dictate runs, beside the servers it orchestrates: it speaks the protocol of the clients
  it serves as well as theirs, follows that protocol's changes, and needs a key of its own, since it spends the servers'
  work on behalf of whoever reaches it (#73, D13).
- Someone without servers of their own is to start them from the reference compose files the repository will ship (#4,
  D11); operating the servers is not part of the client.
