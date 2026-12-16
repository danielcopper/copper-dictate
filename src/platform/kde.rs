use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use thiserror::Error;

use crate::daemon::config::InsertionConfig;
use crate::log;
use crate::platform;
use crate::platform::contents::{self, Previous, RestoreClock, Snapshot};
use crate::platform::data_control::{Clipboard, ClipboardError, Incoming, SELECTIONS, Selection};
use crate::platform::keyboard::{Keyboard, KeyboardError};
use crate::platform::remote_desktop::{self, PortalError, RemoteDesktop, Started};
use crate::session::{self, Copying, Insertion, NoPaste, NotPasted, Unpasted};
use crate::text;
use crate::xdg;

#[derive(Debug, Error)]
enum PasteError {
    #[error(transparent)]
    Clipboard(#[from] ClipboardError),
    #[error(transparent)]
    Portal(#[from] PortalError),
    #[error(transparent)]
    Keyboard(#[from] KeyboardError),
    #[error("waiting for the desktop failed: {0}")]
    Wait(#[from] io::Error),
}

impl PasteError {
    /// Whether the session was ended on purpose or the permission denied, so that the next
    /// session asks the user instead of restoring the permission.
    fn asks_again(&self) -> bool {
        matches!(
            self,
            Self::Keyboard(KeyboardError::EndedOnPurpose(_)) | Self::Portal(PortalError::Denied)
        )
    }
}

#[derive(Debug, Error)]
enum Trouble {
    #[error(
        "cannot insert this final text at the cursor: {0}; it reaches only {output}, and the next \
         dictation tries again",
        output = platform::PRINTING_OUTPUT
    )]
    NotInserted(PasteError),
    #[error(
        "the paste key was sent, but then {0}; if the final text is not at the cursor, only \
         {output} has it",
        output = platform::PRINTING_OUTPUT
    )]
    AfterTheKey(PasteError),
    #[error(
        "the paste key of a piece of this final text was sent, but then {0}; if that piece is not \
         at the cursor, only {output} has it",
        output = platform::PRINTING_OUTPUT
    )]
    PieceAfterTheKey(PasteError),
    #[error("cannot paste a piece of this final text at the cursor: {0}")]
    PieceNotInserted(PasteError),
    #[error("no window read a piece of this final text within {millis} ms of its paste key")]
    PieceUnread { millis: u64 },
    #[error("the {0}'s previous contents do not come back after the insertion: {1}")]
    NotRestored(Selection, ClipboardError),
    #[error(
        "{why}, so {what} is not pasted and stays on the clipboard",
        why = why_not_pasted(.0),
        what = what_not_pasted(.0)
    )]
    LeftOnTheClipboard(NotPasted),
    #[error(
        "{why}, so {what} is not pasted, and it cannot go on the clipboard: {1}; it reaches only \
         {output}",
        why = why_not_pasted(.0),
        what = what_not_pasted(.0),
        output = platform::PRINTING_OUTPUT
    )]
    NotCopied(NotPasted, ClipboardError),
}

impl Trouble {
    fn unpasted(&self) -> Option<(NotPasted, Result<(), String>)> {
        match self {
            Self::LeftOnTheClipboard(what) => Some((*what, Ok(()))),
            Self::NotCopied(what, error) => Some((*what, Err(error.to_string()))),
            Self::NotInserted(_)
            | Self::AfterTheKey(_)
            | Self::PieceAfterTheKey(_)
            | Self::PieceNotInserted(_)
            | Self::PieceUnread { .. }
            | Self::NotRestored(..) => None,
        }
    }
}

fn what_not_pasted(what: &NotPasted) -> &'static str {
    match what {
        NotPasted::Whole(_) | NotPasted::WholeUnread { .. } => "this final text",
        NotPasted::Rest(_)
        | NotPasted::RestAfterAFailure
        | NotPasted::RestAfterTheClipboardChanged => "the rest of this final text",
    }
}

fn why_not_pasted(what: &NotPasted) -> String {
    let (why, wait) = match what {
        NotPasted::Whole(why) => (why, "after this final text came"),
        NotPasted::WholeUnread { millis } => {
            return format!(
                "no window read the first piece of this final text within {millis} ms of its paste \
                 key"
            );
        }
        NotPasted::Rest(why) => (
            why,
            "into the wait before the next piece of this final text",
        ),
        NotPasted::RestAfterAFailure => {
            return "the pieces of this final text stopped at a failure".to_owned();
        }
        NotPasted::RestAfterTheClipboardChanged => {
            return "another application set the clipboard while this final text was pasted in \
                    pieces"
                .to_owned();
        }
    };
    match why {
        NoPaste::ModifierHeld { seconds } => {
            format!("a modifier key is still held {seconds} s {wait}")
        }
        NoPaste::NoAnswer { seconds } => {
            format!("the desktop has not said within {seconds} s whether a modifier key is held")
        }
        NoPaste::KeysUnknown => "the input emulation connected only once this final text came, \
             too late to know whether a modifier key is held"
            .to_owned(),
    }
}

const MODIFIERS_WAIT: Duration = Duration::from_secs(3);

const STOPPED: &str = "the insertion at the cursor has stopped; the daemon's log says why";

enum Job {
    Prepare,
    Paste(String, Unpasted),
    Copy(String, Sender<Result<(), String>>),
}

/// Inserts by pasting: the final text goes to the clipboard and the primary selection, the
/// paste key is sent, and the previous contents come back.
#[derive(Clone)]
pub(crate) struct Paste {
    jobs: Sender<Job>,
    wake: Arc<Mutex<PipeWriter>>,
}

impl Paste {
    fn send(&self, job: Job) {
        if self.jobs.send(job).is_ok() {
            let _ = self
                .wake
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(&[1]);
        }
    }
}

impl Insertion for Paste {
    fn prepare(&self) {
        self.send(Job::Prepare);
    }

    fn insert(&self, text: String, unpasted: Unpasted) {
        self.send(Job::Paste(text, unpasted));
    }
}

impl Copying for Paste {
    fn copy(&self, text: String) -> Result<(), String> {
        let (copied, answer) = mpsc::channel();
        self.send(Job::Copy(text, copied));
        answer.recv().unwrap_or_else(|_| Err(STOPPED.to_owned()))
    }
}

/// Sets the insertion up on a thread of its own, since the portal may wait for the user's
/// permission.
pub(crate) fn start(config: &InsertionConfig, token_file: Option<PathBuf>) -> io::Result<Paste> {
    let config = config.clone();
    let (woken, wake) = io::pipe()?;
    let desktop = Kde {
        woken,
        wake: wake.try_clone()?,
    };
    let (jobs, received) = mpsc::channel();
    thread::Builder::new()
        .name("insertion".to_owned())
        .spawn(move || {
            let worker = Worker::new(desktop, &config, token_file);
            run(worker, &received);
        })?;
    Ok(Paste {
        jobs,
        wake: Arc::new(Mutex::new(wake)),
    })
}

/// Opens the clipboard and the remote control session at the start, where the portal asks
/// or notifies; a final text that ends meanwhile is not inserted, as the focus may have moved
/// on by then, while a copy asked for meanwhile is made.
fn run<D: Desktop>(mut worker: Worker<D>, jobs: &Receiver<Job>) {
    if let Err(error) = worker.open() {
        if !error.asks_again() {
            platform::cannot_insert(error);
            return;
        }
        worker.forget_what_failed(&error);
        log::eprint(format_args!(
            "the insertion at the cursor did not start: {error}; the next dictation asks again"
        ));
    }
    let mut missed = 0;
    for job in jobs.try_iter() {
        match job {
            Job::Prepare => {}
            Job::Paste(..) => missed += 1,
            Job::Copy(text, copied) => worker.copy(&text, &copied),
        }
    }
    if missed > 0 {
        log::eprint(format_args!(
            "final texts not inserted because they ended before the insertion was ready: {missed}"
        ));
    }
    loop {
        match worker.idle() {
            Ok(()) => {}
            Err(error @ PasteError::Wait(_)) => {
                platform::cannot_insert(error);
                return;
            }
            Err(error) => log::eprint(format_args!(
                "the insertion at the cursor stopped: {error}; the next dictation starts it again"
            )),
        }
        for job in jobs.try_iter() {
            match job {
                Job::Prepare => worker.prepare(),
                Job::Paste(text, unpasted) => {
                    let troubles = worker.insert(&text);
                    for trouble in &troubles {
                        log::eprint(format_args!("{trouble}"));
                    }
                    if let Some((why, copied)) = troubles.iter().find_map(Trouble::unpasted) {
                        unpasted(why, copied);
                    }
                }
                Job::Copy(text, copied) => worker.copy(&text, &copied),
            }
        }
    }
}

trait Selections {
    fn snapshot(&mut self, selection: Selection) -> Result<Previous, ClipboardError>;
    fn offer(
        &mut self,
        selection: Selection,
        contents: Arc<Snapshot>,
    ) -> Result<(), ClipboardError>;
    fn clear(&mut self, selection: Selection) -> Result<(), ClipboardError>;
    fn sync(&mut self) -> Result<(), ClipboardError>;
    fn offers(&self, selection: Selection, contents: &Arc<Snapshot>) -> bool;
    fn take_reads(&mut self) -> Vec<(String, Instant)>;
}

trait PasteKey {
    fn press(&mut self) -> Result<(), KeyboardError>;
    fn request_sync(&mut self) -> Result<(), KeyboardError>;
    fn synced(&self) -> bool;
    fn modifiers_held(&self) -> bool;
}

type Answer<S> = Receiver<Result<Started<S>, PortalError>>;

trait Desktop {
    type Clipboard: Selections;
    type Session;
    type Keyboard: PasteKey;

    fn connect_clipboard(&mut self) -> Result<Self::Clipboard, ClipboardError>;
    /// Asks the portal for a remote control session; the answer comes on the receiver and
    /// ends a `wait`, maybe only once the user gave it.
    fn start_session(&mut self, token: Option<&str>) -> io::Result<Answer<Self::Session>>;
    fn connect_keyboard(&mut self, session: Self::Session)
    -> Result<Self::Keyboard, KeyboardError>;
    /// Waits for the compositor, the input emulation or a new final text, at most until the
    /// deadline, and handles what arrived.
    fn wait(
        &mut self,
        clipboard: Option<&mut Self::Clipboard>,
        keyboard: Option<&mut Self::Keyboard>,
        until: Option<Instant>,
    ) -> Result<(), PasteError>;
}

#[derive(Clone, Copy)]
struct Waits {
    modifiers: Duration,
    restore: Duration,
}

/// Keeps the clipboard connection and the remote control session between insertions; a failed
/// session is opened again when the next dictation starts, or else at its final text, and a
/// failed clipboard at the next final text.
struct Worker<D: Desktop> {
    desktop: D,
    waits: Waits,
    piece_max_chars: usize,
    token: SavedToken,
    clipboard: Option<D::Clipboard>,
    keyboard: Option<D::Keyboard>,
}

impl<D: Desktop> Worker<D> {
    fn new(desktop: D, config: &InsertionConfig, token_file: Option<PathBuf>) -> Self {
        Self {
            desktop,
            waits: Waits {
                modifiers: MODIFIERS_WAIT,
                restore: config.restore_timeout,
            },
            piece_max_chars: config.piece_max_chars,
            token: SavedToken::read(token_file),
            clipboard: None,
            keyboard: None,
        }
    }

    /// `KWin` reports a modifier only when it changes, so a keyboard connected at the paste misses
    /// a held Meta.
    fn prepare(&mut self) {
        if self.keyboard.is_some() {
            return;
        }
        if let Some(error) = self.open().err() {
            self.forget_what_failed(&error);
            log::eprint(format_args!(
                "the insertion at the cursor did not start for this dictation: {error}; its final \
                 text is not pasted, and goes on the clipboard only if the insertion connects at the \
                 final text"
            ));
        }
    }

    fn open(&mut self) -> Result<(&mut D, &mut D::Clipboard, &mut D::Keyboard), PasteError> {
        let clipboard = connected(&mut self.desktop, &mut self.clipboard)?;
        let keyboard = if let Some(keyboard) = self.keyboard.take() {
            keyboard
        } else {
            let answer = self.desktop.start_session(self.token.get())?;
            let Started { session, new_token } =
                wait_for_the_session(&mut self.desktop, clipboard, &answer)?;
            self.token.renew(new_token);
            self.desktop.connect_keyboard(session)?
        };
        let keyboard = self.keyboard.insert(keyboard);
        Ok((&mut self.desktop, clipboard, keyboard))
    }

    fn insert(&mut self, text: &str) -> Vec<Trouble> {
        let waits = self.waits;
        let piece_max_chars = self.piece_max_chars;
        let keys_known = self.keyboard.is_some();
        let troubles = match self.open() {
            Ok((desktop, clipboard, keyboard)) if keys_known => {
                paste(desktop, clipboard, keyboard, text, piece_max_chars, waits)
            }
            Ok((_, clipboard, _)) => vec![left_on_the_clipboard(
                clipboard,
                text,
                NotPasted::Whole(NoPaste::KeysUnknown),
            )],
            Err(error) => vec![Trouble::NotInserted(error)],
        };
        for trouble in &troubles {
            match trouble {
                Trouble::NotInserted(error)
                | Trouble::AfterTheKey(error)
                | Trouble::PieceAfterTheKey(error)
                | Trouble::PieceNotInserted(error) => {
                    self.forget_what_failed(error);
                }
                Trouble::NotRestored(..) | Trouble::NotCopied(..) => self.clipboard = None,
                Trouble::LeftOnTheClipboard(_) | Trouble::PieceUnread { .. } => {}
            }
        }
        troubles
    }

    /// Offers the text on the clipboard, where this connection serves it until another client
    /// sets the clipboard.
    fn copy(&mut self, text: &str, copied: &Sender<Result<(), String>>) {
        let offered = connected(&mut self.desktop, &mut self.clipboard)
            .and_then(|clipboard| copy_to(clipboard, text));
        if offered.is_err() {
            self.clipboard = None;
        }
        let _ = copied.send(offered.map_err(|error| error.to_string()));
    }

    fn idle(&mut self) -> Result<(), PasteError> {
        let waited = self
            .desktop
            .wait(self.clipboard.as_mut(), self.keyboard.as_mut(), None);
        if let Err(error) = &waited {
            self.forget_what_failed(error);
        }
        waited
    }

    fn forget_what_failed(&mut self, error: &PasteError) {
        if error.asks_again() {
            self.token.forget();
        }
        match error {
            PasteError::Clipboard(_) => self.clipboard = None,
            PasteError::Keyboard(error) if error.ends_the_session() => self.keyboard = None,
            PasteError::Keyboard(_) | PasteError::Portal(_) | PasteError::Wait(_) => {}
        }
    }
}

fn connected<'a, D: Desktop>(
    desktop: &mut D,
    clipboard: &'a mut Option<D::Clipboard>,
) -> Result<&'a mut D::Clipboard, ClipboardError> {
    let connection = match clipboard.take() {
        Some(connection) => connection,
        None => desktop.connect_clipboard()?,
    };
    Ok(clipboard.insert(connection))
}

/// The token that restores the remote control permission, kept in a file as well, so that
/// the daemon's next start restores it too; without one, the portal asks the user.
struct SavedToken {
    file: Option<PathBuf>,
    token: Option<String>,
}

impl SavedToken {
    fn read(file: Option<PathBuf>) -> Self {
        let token = file.as_deref().and_then(remote_desktop::read_token);
        Self { file, token }
    }

    fn get(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Keeps the token an opened session brought; a session opened without one that brought
    /// none leaves no token behind.
    fn renew(&mut self, new_token: Option<String>) {
        match new_token {
            Some(token) => {
                if let Some(file) = &self.file
                    && let Err(error) = xdg::write_private(file, token.as_bytes())
                {
                    log::eprint(format_args!(
                        "cannot keep the remote control permission in {}: {error}; the next \
                         start asks again",
                        file.display()
                    ));
                }
                self.token = Some(token);
            }
            None if self.token.is_none() => self.forget(),
            None => {}
        }
    }

    fn forget(&mut self) {
        self.token = None;
        if let Some(file) = &self.file
            && let Err(error) = xdg::remove_if_present(file)
        {
            log::eprint(format_args!(
                "cannot delete the remote control permission in {}: {error}; the file left \
                 behind may let the daemon's next start restore the permission without asking",
                file.display()
            ));
        }
    }
}

fn copy_to(clipboard: &mut impl Selections, text: &str) -> Result<(), ClipboardError> {
    clipboard.offer(Selection::Clipboard, Arc::new(contents::copied_text(text)))?;
    clipboard.sync()
}

fn paste<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    keyboard: &mut D::Keyboard,
    text: &str,
    piece_max_chars: usize,
    waits: Waits,
) -> Vec<Trouble> {
    match held_back(desktop, clipboard, keyboard, waits.modifiers) {
        Ok(None) => {}
        Ok(Some(why)) => {
            return vec![left_on_the_clipboard(
                clipboard,
                text,
                NotPasted::Whole(why),
            )];
        }
        Err(error) => return vec![Trouble::NotInserted(error)],
    }
    let mut previous = match snapshots(clipboard) {
        Ok(previous) => previous,
        Err(error) => return vec![Trouble::NotInserted(error.into())],
    };
    let mut troubles = Vec::new();
    let mut offered: Vec<Arc<Snapshot>> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let first = offered.is_empty();
        if let Some(last) = offered.last()
            && let Some(what) = before_the_next_piece(
                desktop,
                clipboard,
                keyboard,
                last,
                &mut previous,
                waits.modifiers,
                &mut troubles,
            )
        {
            troubles.push(left_on_the_clipboard(clipboard, rest, what));
            break;
        }
        let (piece, after) = rest.split_at(piece_end(rest, piece_max_chars));
        let snapshot = Arc::new(contents::final_text(piece));
        offered.push(Arc::clone(&snapshot));
        let piece = Piece {
            snapshot: &snapshot,
            rest,
            after,
            first,
        };
        if paste_piece(
            desktop,
            clipboard,
            keyboard,
            &piece,
            waits.restore,
            &mut troubles,
        )
        .is_break()
        {
            break;
        }
        rest = after;
    }
    for (selection, previous) in SELECTIONS.into_iter().zip(previous) {
        if offered
            .iter()
            .any(|piece| clipboard.offers(selection, piece))
            && let Err(error) = restore(clipboard, selection, previous)
        {
            troubles.push(Trouble::NotRestored(selection, error));
        }
    }
    troubles
}

struct Piece<'a> {
    snapshot: &'a Arc<Snapshot>,
    /// The text from this piece on.
    rest: &'a str,
    /// The text after this piece.
    after: &'a str,
    first: bool,
}

fn paste_piece<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    keyboard: &mut D::Keyboard,
    piece: &Piece<'_>,
    restore: Duration,
    troubles: &mut Vec<Trouble>,
) -> ControlFlow<()> {
    let in_pieces = !piece.first || !piece.after.is_empty();
    if let Err(error) = offer_and_press(clipboard, keyboard, piece.snapshot) {
        if piece.first {
            troubles.push(Trouble::NotInserted(error));
        } else {
            troubles.push(Trouble::PieceNotInserted(error));
            troubles.push(left_on_the_clipboard(
                clipboard,
                piece.rest,
                NotPasted::RestAfterAFailure,
            ));
        }
        return ControlFlow::Break(());
    }
    let waited = wait_for_the_read(desktop, clipboard, keyboard, restore);
    if !waited.errors.is_empty() {
        let after_the_key: fn(PasteError) -> Trouble = if in_pieces {
            Trouble::PieceAfterTheKey
        } else {
            Trouble::AfterTheKey
        };
        troubles.extend(waited.errors.into_iter().map(after_the_key));
        if !piece.after.is_empty() {
            troubles.push(left_on_the_clipboard(
                clipboard,
                piece.after,
                NotPasted::RestAfterAFailure,
            ));
        }
        return ControlFlow::Break(());
    }
    if !waited.read && in_pieces {
        let millis = u64::try_from(restore.as_millis()).unwrap_or(u64::MAX);
        let what = if piece.first {
            NotPasted::WholeUnread { millis }
        } else {
            troubles.push(Trouble::PieceUnread { millis });
            NotPasted::RestAfterAFailure
        };
        troubles.push(left_on_the_clipboard(clipboard, piece.rest, what));
        return ControlFlow::Break(());
    }
    ControlFlow::Continue(())
}

/// A clipboard another application set is reported before a modifier key still held, as the
/// rest replaces what it copied either way.
fn before_the_next_piece<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    keyboard: &mut D::Keyboard,
    last: &Arc<Snapshot>,
    previous: &mut [Previous; 2],
    modifiers: Duration,
    troubles: &mut Vec<Trouble>,
) -> Option<NotPasted> {
    let mut failed = |error: PasteError| {
        troubles.push(Trouble::PieceNotInserted(error));
        Some(NotPasted::RestAfterAFailure)
    };
    let held = match held_back(desktop, clipboard, keyboard, modifiers) {
        Ok(held) => held,
        Err(error) => return failed(error),
    };
    match selections_taken(clipboard, last, previous) {
        Ok(true) => Some(NotPasted::RestAfterTheClipboardChanged),
        Ok(false) => held.map(NotPasted::Rest),
        Err(error) => failed(error.into()),
    }
}

/// Whether another application set the clipboard since the piece was offered; a primary
/// selection it set is kept to come back at the end in place of the one from before.
fn selections_taken(
    clipboard: &mut impl Selections,
    piece: &Arc<Snapshot>,
    previous: &mut [Previous; 2],
) -> Result<bool, ClipboardError> {
    if !clipboard.offers(Selection::Primary, piece) {
        previous[Selection::Primary as usize] = snapshot(clipboard, Selection::Primary)?;
    }
    Ok(!clipboard.offers(Selection::Clipboard, piece))
}

fn piece_end(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 || text.encode_utf16().count() <= max_chars {
        return text.len();
    }
    let mut chars = 0;
    let mut fits = 0;
    let mut sentence_end = None;
    let mut space = None;
    let mut previous = None;
    for (at, char) in text.char_indices() {
        if chars > max_chars {
            break;
        }
        fits = at;
        if char == ' ' && at > 0 {
            space = Some(at);
            if previous.is_some_and(|end| text::SENTENCE_ENDS.contains(&end)) {
                sentence_end = Some(at);
            }
        }
        chars += char.len_utf16();
        previous = Some(char);
    }
    sentence_end
        .or(space)
        .unwrap_or_else(|| fits.max(text.chars().next().map_or(0, char::len_utf8)))
}

fn held_back<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    keyboard: &mut D::Keyboard,
    waited: Duration,
) -> Result<Option<NoPaste>, PasteError> {
    let deadline = Instant::now() + waited;
    let seconds = session::whole_seconds(waited);
    keyboard.request_sync()?;
    loop {
        let why = if !keyboard.synced() {
            NoPaste::NoAnswer { seconds }
        } else if keyboard.modifiers_held() {
            NoPaste::ModifierHeld { seconds }
        } else {
            return Ok(None);
        };
        if Instant::now() >= deadline {
            return Ok(Some(why));
        }
        desktop.wait(Some(&mut *clipboard), Some(&mut *keyboard), Some(deadline))?;
    }
}

fn left_on_the_clipboard(clipboard: &mut impl Selections, text: &str, what: NotPasted) -> Trouble {
    match copy_to(clipboard, text) {
        Ok(()) => Trouble::LeftOnTheClipboard(what),
        Err(error) => Trouble::NotCopied(what, error),
    }
}

fn snapshots(clipboard: &mut impl Selections) -> Result<[Previous; 2], ClipboardError> {
    Ok([
        snapshot(clipboard, Selection::Clipboard)?,
        snapshot(clipboard, Selection::Primary)?,
    ])
}

fn snapshot(
    clipboard: &mut impl Selections,
    selection: Selection,
) -> Result<Previous, ClipboardError> {
    let previous = clipboard.snapshot(selection)?;
    if let Previous::Kept { lost, .. } = &previous {
        for (mime, why) in lost {
            log::eprint(format_args!(
                "the {selection}'s {mime} does not come back after the insertion: {why}"
            ));
        }
    }
    Ok(previous)
}

fn offer_and_press(
    clipboard: &mut impl Selections,
    keyboard: &mut impl PasteKey,
    offered: &Arc<Snapshot>,
) -> Result<(), PasteError> {
    for selection in SELECTIONS {
        clipboard.offer(selection, Arc::clone(offered))?;
    }
    clipboard.sync()?;
    clipboard.take_reads();
    keyboard.press()?;
    Ok(())
}

/// Serves the clipboard until the portal answers; once the clipboard fails, there is nothing
/// left to serve, and the answer is waited for alone.
fn wait_for_the_session<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    answer: &Answer<D::Session>,
) -> Result<Started<D::Session>, PasteError> {
    loop {
        match answer.try_recv() {
            Ok(started) => return started.map_err(PasteError::from),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => break,
        }
        // A clipboard that fails here fails again at its next use, where that is said.
        if desktop.wait(Some(clipboard), None, None).is_err() {
            break;
        }
    }
    answer
        .recv()
        .map_err(|_| io::Error::other("the remote control session's start gave no answer"))?
        .map_err(PasteError::from)
}

struct Waited {
    errors: Vec<PasteError>,
    read: bool,
}

/// Serves a pasted text or piece until its restore clock runs out; once the key is sent, a failed
/// input emulation does not cut this short, as the window may still be reading it.
fn wait_for_the_read<D: Desktop>(
    desktop: &mut D,
    clipboard: &mut D::Clipboard,
    keyboard: &mut D::Keyboard,
    timeout: Duration,
) -> Waited {
    let mut errors = Vec::new();
    let mut keyboard = Some(keyboard);
    let mut clock = RestoreClock::started(Instant::now(), timeout);
    loop {
        for (mime, at) in clipboard.take_reads() {
            clock.read(&mime, at);
        }
        let restore_at = clock.restore_at();
        if Instant::now() >= restore_at {
            break;
        }
        if let Err(error) = desktop.wait(
            Some(&mut *clipboard),
            keyboard.as_deref_mut(),
            Some(restore_at),
        ) {
            let clipboard_failed = matches!(error, PasteError::Clipboard(_));
            errors.push(error);
            if clipboard_failed || keyboard.take().is_none() {
                break;
            }
        }
    }
    Waited {
        errors,
        read: clock.was_read(),
    }
}

fn restore(
    clipboard: &mut impl Selections,
    selection: Selection,
    previous: Previous,
) -> Result<(), ClipboardError> {
    match previous {
        Previous::Kept { snapshot, .. } if !snapshot.is_empty() => {
            clipboard.offer(selection, Arc::new(snapshot))
        }
        Previous::Empty | Previous::Secret | Previous::Kept { .. } => clipboard.clear(selection),
    }
}

impl Selections for Clipboard {
    fn snapshot(&mut self, selection: Selection) -> Result<Previous, ClipboardError> {
        Clipboard::snapshot(self, selection)
    }

    fn offer(
        &mut self,
        selection: Selection,
        contents: Arc<Snapshot>,
    ) -> Result<(), ClipboardError> {
        Clipboard::offer(self, selection, contents)
    }

    fn clear(&mut self, selection: Selection) -> Result<(), ClipboardError> {
        Clipboard::clear(self, selection)
    }

    fn sync(&mut self) -> Result<(), ClipboardError> {
        Clipboard::sync(self)
    }

    fn offers(&self, selection: Selection, contents: &Arc<Snapshot>) -> bool {
        Clipboard::offers(self, selection, contents)
    }

    fn take_reads(&mut self) -> Vec<(String, Instant)> {
        Clipboard::take_reads(self)
    }
}

impl PasteKey for Keyboard {
    fn press(&mut self) -> Result<(), KeyboardError> {
        self.paste()
    }

    fn request_sync(&mut self) -> Result<(), KeyboardError> {
        Keyboard::request_sync(self)
    }

    fn synced(&self) -> bool {
        Keyboard::synced(self)
    }

    fn modifiers_held(&self) -> bool {
        Keyboard::modifiers_held(self)
    }
}

struct Kde {
    woken: PipeReader,
    wake: PipeWriter,
}

impl Desktop for Kde {
    type Clipboard = Clipboard;
    type Session = RemoteDesktop;
    type Keyboard = Keyboard;

    fn connect_clipboard(&mut self) -> Result<Clipboard, ClipboardError> {
        Clipboard::connect()
    }

    fn start_session(&mut self, token: Option<&str>) -> io::Result<Answer<RemoteDesktop>> {
        let (sender, answer) = mpsc::channel();
        let token = token.map(str::to_owned);
        let mut wake = self.wake.try_clone()?;
        thread::Builder::new()
            .name("remote-desktop".to_owned())
            .spawn(move || {
                let _ = sender.send(remote_desktop::start(token.as_deref()));
                let _ = wake.write(&[1]);
            })?;
        Ok(answer)
    }

    fn connect_keyboard(&mut self, session: RemoteDesktop) -> Result<Keyboard, KeyboardError> {
        Keyboard::connect(session)
    }

    fn wait(
        &mut self,
        mut clipboard: Option<&mut Clipboard>,
        keyboard: Option<&mut Keyboard>,
        until: Option<Instant>,
    ) -> Result<(), PasteError> {
        let incoming = match clipboard.as_deref_mut() {
            Some(clipboard) => match clipboard.prepare_read()? {
                Some(incoming) => Some(incoming),
                None => return Ok(clipboard.dispatch()?),
            },
            None => None,
        };
        let (woken, compositor_ready, emulation_ready) = {
            let compositor = incoming.as_ref().map(Incoming::fd);
            let emulation = keyboard.as_deref().map(Keyboard::fd);
            let mut fds = vec![PollFd::new(&self.woken, PollFlags::IN)];
            fds.extend(
                compositor
                    .iter()
                    .chain(&emulation)
                    .map(|fd| PollFd::new(fd, PollFlags::IN)),
            );
            platform::poll_until(&mut fds, until)?;
            let mut ready = fds.iter().map(|fd| !fd.revents().is_empty());
            (
                ready.next().unwrap_or(false),
                compositor.is_some() && ready.next().unwrap_or(false),
                emulation.is_some() && ready.next().unwrap_or(false),
            )
        };
        if woken {
            let _ = (&self.woken).read(&mut [0; 64]);
        }
        if let Some(incoming) = incoming
            && compositor_ready
        {
            incoming.read()?;
        }
        if let Some(clipboard) = clipboard {
            clipboard.dispatch()?;
        }
        if emulation_ready && let Some(keyboard) = keyboard {
            keyboard.dispatch()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        Answer, Desktop, Job, Paste, PasteError, PasteKey, STOPPED, Selections, Trouble, Worker,
        run,
    };
    use crate::daemon::config::InsertionConfig;
    use crate::platform::contents::{self, Lost, Previous, Snapshot};
    use crate::platform::data_control::{ClipboardError, Selection};
    use crate::platform::keyboard::KeyboardError;
    use crate::platform::remote_desktop::{self, PortalError, Started};
    use crate::session::{Copying, NoPaste, NotPasted, Unpasted};
    use crate::test_support::TempDir;
    use crate::xdg;

    #[derive(Debug, Clone, Copy)]
    enum Failure {
        Clipboard,
        SessionEnded,
        EndedOnPurpose,
        Paused,
        Denied,
        NoPortal,
        Poll,
    }

    impl Failure {
        fn keyboard(self) -> KeyboardError {
            match self {
                Self::Paused => KeyboardError::Paused,
                Self::EndedOnPurpose => KeyboardError::EndedOnPurpose(None),
                _ => KeyboardError::Disconnected(None),
            }
        }

        fn portal(self) -> PortalError {
            match self {
                Self::Denied => PortalError::Denied,
                Self::NoPortal => PortalError::Missing(zbus::Error::InterfaceNotFound),
                _ => PortalError::Failed("Start"),
            }
        }

        fn paste(self) -> PasteError {
            match self {
                Self::Clipboard => ClipboardError::Finished.into(),
                Self::Denied | Self::NoPortal => self.portal().into(),
                Self::Poll => io::Error::other("poll failed").into(),
                Self::SessionEnded | Self::EndedOnPurpose | Self::Paused => self.keyboard().into(),
            }
        }
    }

    /// When the fake portal answers a session's start.
    #[derive(Clone, Copy)]
    enum PortalAnswers {
        AtOnce,
        AtTheNextWait,
        /// From another thread, a while after the start, whatever the waits do.
        Late,
    }

    type Answered = Result<Started<()>, PortalError>;

    struct Script {
        happened: Vec<String>,
        previous: [Previous; 2],
        /// Each step that fails, after how many of its runs succeed, and how.
        failing: Vec<(String, usize, Failure)>,
        taken_during_the_wait: Option<Selection>,
        taken_during_the_modifiers: Option<Selection>,
        tokens: Vec<&'static str>,
        portal_answers: PortalAnswers,
        /// Set from a session's start until its keyboard connects.
        portal_waits: bool,
        pending_answer: Option<(Sender<Answered>, Answered)>,
        /// Under `run`: the job each wait without a deadline brings, until none is left.
        dictations: Option<(Sender<Job>, Vec<Job>)>,
        offered: Vec<(Selection, Snapshot)>,
        /// The waits a modifier key stays held through; `usize::MAX` holds it through every wait,
        /// which then lasts until its deadline.
        held_for: usize,
        /// The waits after a sync before the compositor's answer arrives.
        answer_after: usize,
        unanswered_for: usize,
        /// The `held_for` each sync sets, in order, while any is left.
        holds: Vec<usize>,
        /// Whether a window reads what each press pastes, in order; once none is left, every
        /// press is read.
        reads: Vec<bool>,
        read_pending: bool,
    }

    impl Script {
        fn failure(&mut self, step: &str) -> Option<Failure> {
            let at = self
                .failing
                .iter()
                .position(|(failing, ..)| failing == step)?;
            let (_, succeeding, _) = &mut self.failing[at];
            if *succeeding > 0 {
                *succeeding -= 1;
                return None;
            }
            Some(self.failing.remove(at).2)
        }

        /// Another application sets the selection: the fake no longer offers it, and a
        /// snapshot finds that application's contents.
        fn take(&mut self, selection: Option<Selection>, clipboard: Option<&mut FakeClipboard>) {
            if let (Some(selection), Some(clipboard)) = (selection, clipboard) {
                clipboard.owned[selection as usize] = None;
                self.previous[selection as usize] = text("someone else's");
                self.happened
                    .push(format!("someone else sets the {selection}"));
            }
        }

        fn step(&mut self, step: String) -> Result<(), Failure> {
            let failure = self.failure(&step);
            self.happened.push(step);
            failure.map_or(Ok(()), Err)
        }
    }

    type Shared = Rc<RefCell<Script>>;

    fn script(previous: [Previous; 2]) -> Shared {
        Rc::new(RefCell::new(Script {
            happened: Vec::new(),
            previous,
            failing: Vec::new(),
            taken_during_the_wait: None,
            taken_during_the_modifiers: None,
            tokens: Vec::new(),
            portal_answers: PortalAnswers::AtOnce,
            portal_waits: false,
            pending_answer: None,
            dictations: None,
            offered: Vec::new(),
            held_for: 0,
            answer_after: 0,
            unanswered_for: 0,
            holds: Vec::new(),
            reads: Vec::new(),
            read_pending: false,
        }))
    }

    fn failing(script: &Shared, step: &str, failure: Failure) {
        failing_after(script, step, 0, failure);
    }

    fn failing_after(script: &Shared, step: &str, succeeding: usize, failure: Failure) {
        script
            .borrow_mut()
            .failing
            .push((step.to_owned(), succeeding, failure));
    }

    fn happened(script: &Shared) -> Vec<String> {
        script.borrow().happened.clone()
    }

    fn opened(script: &Shared) -> Vec<String> {
        happened(script)
            .into_iter()
            .filter(|step| step.starts_with("connect") || step.starts_with("open"))
            .collect()
    }

    fn text(text: &str) -> Previous {
        Previous::Kept {
            snapshot: Snapshot {
                contents: vec![("text/plain".to_owned(), text.as_bytes().to_vec())],
            },
            lost: Vec::new(),
        }
    }

    fn worker(script: &Shared, token_file: Option<PathBuf>) -> Worker<FakeDesktop> {
        let mut worker = Worker::new(FakeDesktop(Rc::clone(script)), &INSERTION, token_file);
        worker.waits.modifiers = WAITED;
        worker
    }

    fn saved_token(dir: &TempDir, token: &str) -> PathBuf {
        let token_file = dir.path().join("state/copper-dictate/remote-desktop-token");
        xdg::write_private(&token_file, token.as_bytes()).unwrap();
        token_file
    }

    /// A dictation's start and its final text.
    fn dictated(worker: &mut Worker<FakeDesktop>, text: &str) -> Vec<Trouble> {
        worker.prepare();
        worker.insert(text)
    }

    #[track_caller]
    fn inserted(worker: &mut Worker<FakeDesktop>, text: &str) {
        let troubles = dictated(worker, text);
        assert!(troubles.is_empty(), "{troubles:?}");
    }

    type Heard = Arc<Mutex<Vec<(NotPasted, Result<(), String>)>>>;

    fn paste_job(text: &str, heard: &Heard) -> Job {
        let heard = Arc::clone(heard);
        let unpasted: Unpasted =
            Box::new(move |why, copied| heard.lock().unwrap().push((why, copied)));
        Job::Paste(text.to_owned(), unpasted)
    }

    /// Runs the insertion's loop over these dictations, each a start and its final text, with
    /// the final texts of `early` queued before it starts.
    fn run_dictations(
        script: &Shared,
        token_file: Option<PathBuf>,
        early: &[&str],
        dictations: Vec<&'static str>,
    ) {
        let heard = Heard::default();
        run_jobs(
            script,
            token_file,
            early.iter().map(|text| paste_job(text, &heard)).collect(),
            dictations
                .into_iter()
                .flat_map(|text| [Job::Prepare, paste_job(text, &heard)])
                .collect(),
        );
    }

    fn run_jobs(script: &Shared, token_file: Option<PathBuf>, early: Vec<Job>, jobs: Vec<Job>) {
        let (sender, received) = mpsc::channel();
        for job in early {
            sender.send(job).unwrap();
        }
        script.borrow_mut().dictations = Some((sender, jobs));
        run(worker(script, token_file), &received);
        script.borrow_mut().dictations = None;
    }

    fn copy_job(text: &str) -> (Job, Receiver<Result<(), String>>) {
        let (copied, answer) = mpsc::channel();
        (Job::Copy(text.to_owned(), copied), answer)
    }

    struct FakeDesktop(Shared);

    struct FakeClipboard {
        script: Shared,
        owned: [Option<Arc<Snapshot>>; 2],
    }

    struct FakeKeyboard(Shared);

    impl Desktop for FakeDesktop {
        type Clipboard = FakeClipboard;
        type Session = ();
        type Keyboard = FakeKeyboard;

        fn connect_clipboard(&mut self) -> Result<FakeClipboard, ClipboardError> {
            self.0
                .borrow_mut()
                .step("connect the clipboard".to_owned())
                .map_err(|_| ClipboardError::NoSeat)?;
            Ok(FakeClipboard {
                script: Rc::clone(&self.0),
                owned: [None, None],
            })
        }

        fn start_session(&mut self, token: Option<&str>) -> io::Result<Answer<()>> {
            let script = &mut *self.0.borrow_mut();
            let answered = script
                .step(token.map_or_else(
                    || "open a session without a token".to_owned(),
                    |token| format!("open a session with the token {token}"),
                ))
                .map_err(Failure::portal)
                .map(|()| Started {
                    session: (),
                    new_token: (!script.tokens.is_empty())
                        .then(|| script.tokens.remove(0).to_owned()),
                });
            let (sender, answer) = mpsc::channel();
            match script.portal_answers {
                PortalAnswers::AtOnce => sender.send(answered).unwrap(),
                PortalAnswers::AtTheNextWait => {
                    script.portal_waits = true;
                    script.pending_answer = Some((sender, answered));
                }
                PortalAnswers::Late => {
                    script.portal_waits = true;
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(50));
                        let _ = sender.send(answered);
                    });
                }
            }
            Ok(answer)
        }

        fn connect_keyboard(&mut self, (): ()) -> Result<FakeKeyboard, KeyboardError> {
            let mut script = self.0.borrow_mut();
            script.portal_waits = false;
            script
                .failure("connect the keyboard")
                .map_or(Ok(()), |failure| Err(failure.keyboard()))?;
            Ok(FakeKeyboard(Rc::clone(&self.0)))
        }

        fn wait(
            &mut self,
            clipboard: Option<&mut FakeClipboard>,
            keyboard: Option<&mut FakeKeyboard>,
            until: Option<Instant>,
        ) -> Result<(), PasteError> {
            let script = &mut *self.0.borrow_mut();
            if script.portal_waits {
                if let Some((sender, answered)) = script.pending_answer.take() {
                    sender.send(answered).unwrap();
                }
                return script
                    .step(
                        if clipboard.is_some() {
                            "wait for the portal"
                        } else {
                            "wait for the portal without the clipboard"
                        }
                        .to_owned(),
                    )
                    .map_err(Failure::paste);
            }
            let Some(until) = until else {
                let mut step = "wait between dictations";
                if let Some((jobs, dictations)) = &mut script.dictations {
                    if dictations.is_empty() {
                        return Err(io::Error::other("no dictation left").into());
                    }
                    let job = dictations.remove(0);
                    if matches!(job, Job::Paste(..)) {
                        step = "wait during the recording";
                    }
                    jobs.send(job).unwrap();
                }
                return script.step(step.to_owned()).map_err(Failure::paste);
            };
            if keyboard.is_some() && (script.unanswered_for > 0 || script.held_for > 0) {
                script
                    .step("wait for the modifiers".to_owned())
                    .map_err(Failure::paste)?;
                let taken = script.taken_during_the_modifiers.take();
                script.take(taken, clipboard);
                if script.unanswered_for == usize::MAX || script.held_for == usize::MAX {
                    thread::sleep(until.saturating_duration_since(Instant::now()));
                } else {
                    script.unanswered_for = script.unanswered_for.saturating_sub(1);
                    script.held_for = script.held_for.saturating_sub(1);
                }
                return Ok(());
            }
            let step = if keyboard.is_some() {
                "wait"
            } else {
                "wait for the clipboard alone"
            };
            script.step(step.to_owned()).map_err(Failure::paste)?;
            let taken = script.taken_during_the_wait.take();
            script.take(taken, clipboard);
            thread::sleep(until.saturating_duration_since(Instant::now()));
            Ok(())
        }
    }

    impl FakeClipboard {
        fn step(&self, step: String) -> Result<(), ClipboardError> {
            self.script
                .borrow_mut()
                .step(step)
                .map_err(|_| ClipboardError::Finished)
        }
    }

    impl Selections for FakeClipboard {
        fn snapshot(&mut self, selection: Selection) -> Result<Previous, ClipboardError> {
            self.step(format!("take the {selection}"))?;
            Ok(self.owned[selection as usize].as_ref().map_or_else(
                || self.script.borrow().previous[selection as usize].clone(),
                |owned| Previous::Kept {
                    snapshot: owned.as_ref().clone(),
                    lost: Vec::new(),
                },
            ))
        }

        fn offer(
            &mut self,
            selection: Selection,
            contents: Arc<Snapshot>,
        ) -> Result<(), ClipboardError> {
            let text = String::from_utf8_lossy(contents.data("text/plain").unwrap_or_default());
            self.step(format!("offer the {selection}: {text}"))?;
            self.script
                .borrow_mut()
                .offered
                .push((selection, contents.as_ref().clone()));
            self.owned[selection as usize] = Some(contents);
            Ok(())
        }

        fn clear(&mut self, selection: Selection) -> Result<(), ClipboardError> {
            self.step(format!("clear the {selection}"))?;
            self.owned[selection as usize] = None;
            Ok(())
        }

        fn sync(&mut self) -> Result<(), ClipboardError> {
            self.step("sync".to_owned())
        }

        fn offers(&self, selection: Selection, contents: &Arc<Snapshot>) -> bool {
            self.owned[selection as usize]
                .as_ref()
                .is_some_and(|owned| Arc::ptr_eq(owned, contents))
        }

        fn take_reads(&mut self) -> Vec<(String, Instant)> {
            let mut script = self.script.borrow_mut();
            if !script.read_pending {
                return Vec::new();
            }
            script.read_pending = false;
            vec![("text/plain;charset=utf-8".to_owned(), Instant::now())]
        }
    }

    impl PasteKey for FakeKeyboard {
        fn press(&mut self) -> Result<(), KeyboardError> {
            let mut script = self.0.borrow_mut();
            script
                .step("press Shift+Insert".to_owned())
                .map_err(Failure::keyboard)?;
            script.read_pending = script.reads.is_empty() || script.reads.remove(0);
            Ok(())
        }

        fn request_sync(&mut self) -> Result<(), KeyboardError> {
            let mut script = self.0.borrow_mut();
            script.unanswered_for = script.answer_after;
            if !script.holds.is_empty() {
                script.held_for = script.holds.remove(0);
            }
            Ok(())
        }

        fn synced(&self) -> bool {
            self.0.borrow().unanswered_for == 0
        }

        fn modifiers_held(&self) -> bool {
            self.0.borrow().held_for > 0
        }
    }

    const OPENED: [&str; 2] = ["connect the clipboard", "open a session without a token"];
    const INSERTION: InsertionConfig = InsertionConfig {
        restore_timeout: Duration::from_millis(5),
        piece_max_chars: 800,
    };
    const WAITED: Duration = Duration::from_millis(5);
    const TAKEN: [&str; 2] = ["take the clipboard", "take the primary selection"];

    fn steps(groups: &[&[&str]]) -> Vec<String> {
        groups
            .iter()
            .flat_map(|group| group.iter().map(|step| (*step).to_owned()))
            .collect()
    }

    #[test]
    fn the_final_text_is_offered_on_both_selections_pasted_and_the_previous_contents_come_back() {
        let script = script([text("copied"), text("selected")]);

        inserted(&mut worker(&script, None), "Grüße");

        assert_eq!(
            happened(&script),
            steps(&[
                &OPENED,
                &TAKEN,
                &[
                    "offer the clipboard: Grüße",
                    "offer the primary selection: Grüße",
                    "sync",
                    "press Shift+Insert",
                    "wait",
                    "offer the clipboard: copied",
                    "offer the primary selection: selected",
                ],
            ])
        );
    }

    #[test]
    fn when_the_key_fails_the_previous_contents_come_back_at_once() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "press Shift+Insert", Failure::Paused);

        let troubles = dictated(&mut worker(&script, None), "lost");

        assert!(
            matches!(
                troubles[..],
                [Trouble::NotInserted(PasteError::Keyboard(
                    KeyboardError::Paused
                ))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[7..],
            [
                "press Shift+Insert",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_session_lost_after_the_key_leaves_the_final_text_on_offer_until_the_restore() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "wait", Failure::SessionEnded);

        let troubles = dictated(&mut worker(&script, None), "pasted");

        assert!(
            matches!(
                troubles[..],
                [Trouble::AfterTheKey(PasteError::Keyboard(
                    KeyboardError::Disconnected(None)
                ))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "wait for the clipboard alone",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_clipboard_that_fails_after_the_key_gets_the_previous_contents_back_at_once() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "wait", Failure::Clipboard);

        let troubles = dictated(&mut worker(&script, None), "pasted");

        assert!(
            matches!(
                troubles[..],
                [Trouble::AfterTheKey(PasteError::Clipboard(_))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn when_the_primary_selection_cannot_be_set_the_clipboard_still_gets_its_contents_back() {
        let script = script([text("copied"), text("selected")]);
        failing(
            &script,
            "offer the primary selection: lost",
            Failure::Clipboard,
        );

        let troubles = dictated(&mut worker(&script, None), "lost");

        assert!(
            matches!(
                troubles[..],
                [Trouble::NotInserted(PasteError::Clipboard(_))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[4..],
            [
                "offer the clipboard: lost",
                "offer the primary selection: lost",
                "offer the clipboard: copied",
            ]
        );
    }

    #[test]
    fn every_failure_of_one_insertion_is_told_and_only_the_failed_parts_are_opened_again() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "press Shift+Insert", Failure::Paused);
        failing(&script, "offer the clipboard: copied", Failure::Clipboard);
        let mut worker = worker(&script, None);

        let troubles = dictated(&mut worker, "lost");
        let after_the_first = happened(&script);
        inserted(&mut worker, "pasted");

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::NotInserted(PasteError::Keyboard(KeyboardError::Paused)),
                    Trouble::NotRestored(Selection::Clipboard, _),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            after_the_first[8..],
            [
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session without a token",
                "connect the clipboard",
            ]
        );
    }

    #[test]
    fn a_text_that_may_not_be_at_the_cursor_is_said_to_reach_only_a_printing_toggle_or_retry() {
        let failed = || PasteError::from(KeyboardError::Paused);

        for trouble in [
            Trouble::NotInserted(failed()),
            Trouble::AfterTheKey(failed()),
            Trouble::NotCopied(
                NotPasted::Whole(NoPaste::KeysUnknown),
                ClipboardError::Finished,
            ),
        ] {
            let message = trouble.to_string();
            assert!(
                message.contains("only the output of a toggle or retry run without --no-print"),
                "{message}"
            );
        }
    }

    #[test]
    fn each_failure_says_whether_the_paste_key_was_sent() {
        let failed = || PasteError::from(KeyboardError::Paused);

        let not_pasted = Trouble::NotInserted(failed()).to_string();
        let after_the_key = Trouble::AfterTheKey(failed()).to_string();
        let not_restored =
            Trouble::NotRestored(Selection::Primary, ClipboardError::Finished).to_string();

        assert!(not_pasted.starts_with("cannot insert"), "{not_pasted}");
        assert!(
            after_the_key.starts_with("the paste key was sent"),
            "{after_the_key}"
        );
        assert!(
            not_restored.starts_with("the primary selection's previous contents"),
            "{not_restored}"
        );
    }

    #[test]
    fn a_final_text_left_on_the_clipboard_says_why_it_was_not_pasted() {
        let left = |why| Trouble::LeftOnTheClipboard(NotPasted::Whole(why)).to_string();

        assert_eq!(
            left(NoPaste::ModifierHeld { seconds: 3 }),
            "a modifier key is still held 3 s after this final text came, so this final text is \
             not pasted and stays on the clipboard"
        );
        assert_eq!(
            left(NoPaste::NoAnswer { seconds: 3 }),
            "the desktop has not said within 3 s whether a modifier key is held, so this final \
             text is not pasted and stays on the clipboard"
        );
        assert_eq!(
            left(NoPaste::KeysUnknown),
            "the input emulation connected only once this final text came, too late to know \
             whether a modifier key is held, so this final text is not pasted and stays on the \
             clipboard"
        );
    }

    #[test]
    fn a_selection_someone_else_sets_during_the_wait_is_left_alone() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().taken_during_the_wait = Some(Selection::Clipboard);

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "someone else sets the clipboard",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn contents_marked_as_a_password_are_not_restored_and_leave_the_selection_empty() {
        let script = script([Previous::Secret, Previous::Empty]);

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script)[8..],
            ["wait", "clear the clipboard", "clear the primary selection"]
        );
    }

    #[test]
    fn contents_none_of_whose_types_could_be_kept_leave_the_selection_empty() {
        let script = script([
            Previous::Kept {
                snapshot: Snapshot {
                    contents: Vec::new(),
                },
                lost: vec![("image/png".to_owned(), Lost::TooBig)],
            },
            text("selected"),
        ]);

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "clear the clipboard",
                "offer the primary selection: selected"
            ]
        );
    }

    #[test]
    fn a_paused_keyboard_fails_only_that_insertion_and_the_next_one_keeps_the_session() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "press Shift+Insert", Failure::Paused);
        let mut worker = worker(&script, None);

        assert!(!dictated(&mut worker, "first").is_empty());
        inserted(&mut worker, "second");

        assert_eq!(opened(&script), OPENED);
        let happened = happened(&script);
        assert!(
            happened.contains(&"offer the clipboard: second".to_owned()),
            "{happened:?}"
        );
        assert_eq!(
            happened.last().unwrap(),
            "offer the primary selection: selected"
        );
    }

    #[test]
    fn after_the_session_ended_the_next_dictation_opens_one_with_the_saved_token() {
        let dir = TempDir::new();
        let token_file = dir.path().join("state/copper-dictate/remote-desktop-token");
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().tokens = vec!["first", "second"];
        failing(&script, "press Shift+Insert", Failure::SessionEnded);
        let mut worker = worker(&script, Some(token_file.clone()));

        assert!(!dictated(&mut worker, "lost").is_empty());
        inserted(&mut worker, "pasted");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session without a token",
                "open a session with the token first",
            ]
        );
        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
        assert_eq!(
            remote_desktop::read_token(&token_file).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn after_a_session_ended_on_purpose_the_next_dictation_asks_again_and_later_ones_restore_it() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().tokens = vec!["first", "second"];
        failing(&script, "wait between dictations", Failure::EndedOnPurpose);
        failing(&script, "wait between dictations", Failure::SessionEnded);
        let mut worker = worker(&script, Some(token_file));
        worker.open().unwrap();

        assert!(worker.idle().is_err());
        inserted(&mut worker, "asked");
        assert!(worker.idle().is_err());
        inserted(&mut worker, "restored");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session without a token",
                "open a session with the token second",
            ]
        );
    }

    #[test]
    fn after_a_denied_permission_the_next_dictation_asks_again() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        failing(
            &script,
            "open a session with the token saved",
            Failure::Denied,
        );
        let mut worker = worker(&script, Some(token_file));

        let troubles = worker.insert("lost");
        inserted(&mut worker, "pasted");

        assert!(
            matches!(
                troubles[..],
                [Trouble::NotInserted(PasteError::Portal(
                    PortalError::Denied
                ))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session without a token",
            ]
        );
    }

    #[test]
    fn a_session_that_ends_between_dictations_is_opened_again_by_the_next_one() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait between dictations", Failure::SessionEnded);
        let mut worker = worker(&script, None);
        worker.open().unwrap();

        assert!(worker.idle().is_err());
        inserted(&mut worker, "pasted");

        assert_eq!(
            happened(&script)[..5],
            [
                "connect the clipboard",
                "open a session without a token",
                "wait between dictations",
                "open a session without a token",
                "take the clipboard",
            ]
        );
    }

    #[test]
    fn a_failed_clipboard_is_connected_again_by_the_next_dictation() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "sync", Failure::Clipboard);
        let mut worker = worker(&script, None);

        assert!(!dictated(&mut worker, "lost").is_empty());
        inserted(&mut worker, "pasted");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session without a token",
                "connect the clipboard",
            ]
        );
        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
    }

    #[test]
    fn a_session_that_cannot_be_opened_fails_only_that_dictation() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "open a session without a token", Failure::Denied);
        let mut worker = worker(&script, None);

        let first = worker.insert("lost");
        let after_the_first = happened(&script);
        inserted(&mut worker, "pasted");

        assert!(
            matches!(
                first[..],
                [Trouble::NotInserted(PasteError::Portal(
                    PortalError::Denied
                ))]
            ),
            "{first:?}"
        );
        assert_eq!(after_the_first, OPENED);
        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
    }

    #[test]
    fn a_failed_insertion_leaves_the_next_dictation_to_be_inserted() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "press Shift+Insert", Failure::Paused);

        run_dictations(&script, None, &[], vec!["lost", "pasted"]);

        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
    }

    #[test]
    fn a_copy_offers_the_final_text_on_the_clipboard_alone_and_leaves_it_there() {
        let script = script([text("copied"), text("selected")]);
        let (copied, answer) = mpsc::channel();

        worker(&script, None).copy("Grüße", &copied);

        assert_eq!(answer.try_recv(), Ok(Ok(())));
        assert_eq!(
            happened(&script),
            [
                "connect the clipboard",
                "offer the clipboard: Grüße",
                "sync"
            ]
        );
    }

    #[test]
    fn a_copy_leaves_its_text_unmarked_for_klipper_while_a_paste_marks_it() {
        let script = script([Previous::Empty, Previous::Empty]);
        let mut worker = worker(&script, None);
        let (copied, _answer) = mpsc::channel();

        worker.copy("copied", &copied);
        inserted(&mut worker, "pasted");

        let offered = script.borrow().offered.clone();
        assert_eq!(
            offered,
            [
                (Selection::Clipboard, contents::copied_text("copied")),
                (Selection::Clipboard, contents::final_text("pasted")),
                (Selection::Primary, contents::final_text("pasted")),
                (Selection::Clipboard, contents::copied_text("copied")),
            ]
        );
        let marks: Vec<_> = offered
            .iter()
            .map(|(_, snapshot)| snapshot.data("x-kde-passwordManagerHint"))
            .collect();
        assert_eq!(
            marks,
            [None, Some(&b"secret"[..]), Some(&b"secret"[..]), None]
        );
    }

    #[test]
    fn a_copied_text_is_on_the_clipboard_again_after_the_next_paste() {
        let script = script([text("copied"), text("selected")]);
        let mut worker = worker(&script, None);
        let (copied, _answer) = mpsc::channel();
        worker.copy("retried", &copied);

        inserted(&mut worker, "next");

        let happened = happened(&script);
        assert_eq!(
            happened[happened.len() - 2..],
            [
                "offer the clipboard: retried",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_copy_that_fails_gives_the_reason_and_the_next_copy_connects_again() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "offer the clipboard: lost", Failure::Clipboard);
        let mut worker = worker(&script, None);
        let (copied, answer) = mpsc::channel();

        worker.copy("lost", &copied);
        worker.copy("copied", &copied);

        assert_eq!(
            answer.try_iter().collect::<Vec<_>>(),
            [
                Err("the compositor ended the clipboard device".to_owned()),
                Ok(())
            ]
        );
        assert_eq!(
            opened(&script),
            ["connect the clipboard", "connect the clipboard"]
        );
    }

    #[test]
    fn a_copy_asked_for_while_the_insertion_starts_or_between_dictations_is_made() {
        let script = script([Previous::Empty, Previous::Empty]);
        let (early, early_answer) = copy_job("early");
        let (later, later_answer) = copy_job("later");

        run_jobs(&script, None, vec![early], vec![later]);

        assert_eq!(early_answer.try_recv(), Ok(Ok(())));
        assert_eq!(later_answer.try_recv(), Ok(Ok(())));
        let happened = happened(&script);
        for copied in ["offer the clipboard: early", "offer the clipboard: later"] {
            assert!(happened.contains(&copied.to_owned()), "{happened:?}");
        }
    }

    #[test]
    fn a_copy_after_the_insertion_stopped_says_so() {
        let (jobs, received) = mpsc::channel();
        drop(received);
        let (_woken, wake) = io::pipe().unwrap();
        let paste = Paste {
            jobs,
            wake: Arc::new(Mutex::new(wake)),
        };

        assert_eq!(paste.copy("lost".to_owned()), Err(STOPPED.to_owned()));
    }

    #[test]
    fn a_session_lost_between_dictations_is_opened_again_for_the_next_one() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait between dictations", Failure::SessionEnded);

        run_dictations(&script, None, &[], vec!["pasted"]);

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session without a token",
                "open a session without a token",
            ]
        );
        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
    }

    #[test]
    fn a_final_text_that_ends_before_the_insertion_is_ready_is_not_inserted() {
        let script = script([Previous::Empty, Previous::Empty]);

        run_dictations(&script, None, &["early"], vec!["pasted"]);

        let happened = happened(&script);
        assert!(
            !happened.contains(&"offer the clipboard: early".to_owned()),
            "{happened:?}"
        );
        assert!(
            happened.contains(&"offer the clipboard: pasted".to_owned()),
            "{happened:?}"
        );
    }

    #[test]
    fn an_insertion_that_cannot_start_inserts_no_dictation() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "open a session without a token", Failure::NoPortal);

        run_dictations(&script, None, &[], vec!["lost"]);

        assert_eq!(happened(&script), OPENED);
    }

    #[test]
    fn a_session_ended_on_purpose_after_the_key_is_asked_for_again_by_the_next_dictation() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait", Failure::EndedOnPurpose);
        let mut worker = worker(&script, Some(token_file.clone()));

        assert!(!dictated(&mut worker, "pasted").is_empty());
        inserted(&mut worker, "next");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session without a token",
            ]
        );
        assert!(!token_file.exists());
    }

    #[test]
    fn a_session_lost_after_the_key_is_opened_again_with_the_saved_token_by_the_next_dictation() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().tokens = vec!["renewed"];
        failing(&script, "wait", Failure::SessionEnded);
        let mut worker = worker(&script, Some(token_file));

        assert!(!dictated(&mut worker, "pasted").is_empty());
        inserted(&mut worker, "next");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session with the token renewed",
            ]
        );
    }

    #[test]
    fn a_wait_that_fails_again_once_the_session_is_lost_restores_at_once() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "wait", Failure::SessionEnded);
        failing(&script, "wait for the clipboard alone", Failure::Poll);

        let troubles = dictated(&mut worker(&script, None), "pasted");

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::AfterTheKey(PasteError::Keyboard(KeyboardError::Disconnected(None))),
                    Trouble::AfterTheKey(PasteError::Wait(_)),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "wait for the clipboard alone",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_daemon_started_again_after_a_session_ended_on_purpose_asks_again_too() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait between dictations", Failure::EndedOnPurpose);
        let mut before = worker(&script, Some(token_file.clone()));
        before.open().unwrap();
        assert!(before.idle().is_err());
        drop(before);

        inserted(&mut worker(&script, Some(token_file)), "pasted");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "connect the clipboard",
                "open a session without a token",
            ]
        );
    }

    #[test]
    fn a_daemon_started_again_after_a_denied_permission_asks_again_too() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        failing(
            &script,
            "open a session with the token saved",
            Failure::Denied,
        );
        assert!(
            !worker(&script, Some(token_file.clone()))
                .insert("lost")
                .is_empty()
        );

        inserted(&mut worker(&script, Some(token_file)), "pasted");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "connect the clipboard",
                "open a session without a token",
            ]
        );
    }

    #[test]
    fn a_token_left_behind_is_deleted_when_the_session_that_asked_again_brings_none() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let token_dir = token_file.parent().unwrap().to_owned();
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait between dictations", Failure::EndedOnPurpose);
        let mut worker = worker(&script, Some(token_file.clone()));
        worker.open().unwrap();

        fs::set_permissions(&token_dir, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(worker.idle().is_err());
        fs::set_permissions(&token_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(token_file.exists());
        inserted(&mut worker, "asked");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session without a token",
            ]
        );
        assert!(!token_file.exists());
    }

    #[test]
    fn the_token_of_a_session_whose_keyboard_does_not_connect_is_kept() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().tokens = vec!["renewed", "later"];
        failing(&script, "connect the keyboard", Failure::SessionEnded);
        let mut worker = worker(&script, Some(token_file.clone()));

        assert!(!worker.insert("lost").is_empty());
        assert_eq!(
            remote_desktop::read_token(&token_file).as_deref(),
            Some("renewed")
        );
        inserted(&mut worker, "pasted");

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session with the token renewed",
            ]
        );
    }

    #[test]
    fn the_clipboard_is_served_while_the_portal_waits_for_the_user() {
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().portal_answers = PortalAnswers::AtTheNextWait;

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script)[..4],
            [
                "connect the clipboard",
                "open a session without a token",
                "wait for the portal",
                "take the clipboard",
            ]
        );
    }

    #[test]
    fn a_clipboard_that_fails_while_the_portal_waits_is_not_served_again_and_the_session_opens() {
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().portal_answers = PortalAnswers::Late;
        failing(&script, "wait for the portal", Failure::Clipboard);

        let troubles = dictated(&mut worker(&script, None), "pasted");

        assert!(troubles.is_empty(), "{troubles:?}");
        assert_eq!(
            happened(&script)[..4],
            [
                "connect the clipboard",
                "open a session without a token",
                "wait for the portal",
                "take the clipboard",
            ]
        );
    }

    #[test]
    fn a_permission_denied_at_the_start_is_asked_for_again_by_the_next_dictation() {
        let dir = TempDir::new();
        let token_file = saved_token(&dir, "saved");
        let script = script([Previous::Empty, Previous::Empty]);
        failing(
            &script,
            "open a session with the token saved",
            Failure::Denied,
        );

        run_dictations(&script, Some(token_file.clone()), &[], vec!["pasted"]);

        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session with the token saved",
                "open a session without a token",
            ]
        );
        assert!(
            happened(&script).contains(&"offer the clipboard: pasted".to_owned()),
            "{:?}",
            happened(&script)
        );
        assert!(!token_file.exists());
    }

    #[test]
    fn a_final_text_that_comes_while_a_modifier_is_held_is_pasted_once_it_is_released() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().held_for = 2;

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script),
            steps(&[
                &OPENED,
                &["wait for the modifiers", "wait for the modifiers"],
                &TAKEN,
                &[
                    "offer the clipboard: pasted",
                    "offer the primary selection: pasted",
                    "sync",
                    "press Shift+Insert",
                    "wait",
                    "offer the clipboard: copied",
                    "offer the primary selection: selected",
                ],
            ])
        );
    }

    #[test]
    fn the_paste_key_waits_for_the_compositors_answer_on_the_modifiers() {
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().answer_after = 1;

        inserted(&mut worker(&script, None), "pasted");

        assert_eq!(
            happened(&script)[..4],
            [
                "connect the clipboard",
                "open a session without a token",
                "wait for the modifiers",
                "take the clipboard",
            ]
        );
    }

    #[test]
    fn the_paste_key_waits_three_seconds_for_held_modifiers() {
        let worker = Worker::new(
            FakeDesktop(script([Previous::Empty, Previous::Empty])),
            &INSERTION,
            None,
        );

        assert_eq!(worker.waits.modifiers, Duration::from_secs(3));
    }

    fn unpasted(troubles: &[Trouble]) -> Vec<Option<(NotPasted, Result<(), String>)>> {
        troubles.iter().map(Trouble::unpasted).collect()
    }

    #[test]
    fn a_final_text_whose_modifiers_are_still_held_after_the_wait_stays_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().held_for = usize::MAX;

        let troubles = dictated(&mut worker(&script, None), "held");

        assert_eq!(
            unpasted(&troubles),
            [Some((
                NotPasted::Whole(NoPaste::ModifierHeld { seconds: 1 }),
                Ok(())
            ))]
        );
        assert_eq!(
            happened(&script),
            steps(&[
                &OPENED,
                &[
                    "wait for the modifiers",
                    "offer the clipboard: held",
                    "sync"
                ],
            ])
        );
        assert_eq!(
            script.borrow().offered,
            [(Selection::Clipboard, contents::copied_text("held"))]
        );
    }

    #[test]
    fn a_held_final_text_the_clipboard_cannot_take_gives_the_reason() {
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().held_for = 1;
        failing(&script, "offer the clipboard: held", Failure::Clipboard);
        let mut worker = worker(&script, None);
        worker.waits.modifiers = Duration::ZERO;

        let troubles = dictated(&mut worker, "held");
        script.borrow_mut().held_for = 0;
        inserted(&mut worker, "pasted");

        assert!(
            matches!(
                troubles[..],
                [Trouble::NotCopied(_, ClipboardError::Finished)]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            unpasted(&troubles),
            [Some((
                NotPasted::Whole(NoPaste::ModifierHeld { seconds: 0 }),
                Err("the compositor ended the clipboard device".to_owned())
            ))]
        );
        assert_eq!(
            opened(&script),
            [
                "connect the clipboard",
                "open a session without a token",
                "connect the clipboard",
            ]
        );
    }

    #[test]
    fn a_final_text_whose_modifiers_the_compositor_never_answers_for_stays_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().answer_after = usize::MAX;

        let troubles = dictated(&mut worker(&script, None), "unanswered");

        assert_eq!(
            unpasted(&troubles),
            [Some((
                NotPasted::Whole(NoPaste::NoAnswer { seconds: 1 }),
                Ok(())
            ))]
        );
        assert_eq!(
            script.borrow().offered,
            [(Selection::Clipboard, contents::copied_text("unanswered"))]
        );
    }

    #[test]
    fn a_final_text_whose_dictation_could_not_connect_the_keyboard_stays_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "open a session without a token", Failure::NoPortal);
        let mut worker = worker(&script, None);

        let troubles = dictated(&mut worker, "unknown");
        let after_the_first = happened(&script);
        inserted(&mut worker, "pasted");

        assert_eq!(
            unpasted(&troubles),
            [Some((NotPasted::Whole(NoPaste::KeysUnknown), Ok(())))]
        );
        assert_eq!(
            after_the_first,
            steps(&[
                &OPENED,
                &[
                    "open a session without a token",
                    "offer the clipboard: unknown",
                    "sync"
                ],
            ])
        );
        assert_eq!(
            script.borrow().offered[0],
            (Selection::Clipboard, contents::copied_text("unknown"))
        );
    }

    #[test]
    fn a_final_text_whose_session_was_lost_during_the_recording_stays_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "wait during the recording", Failure::SessionEnded);
        let heard = Heard::default();

        run_jobs(
            &script,
            None,
            Vec::new(),
            vec![Job::Prepare, paste_job("unknown", &heard)],
        );

        assert_eq!(
            *heard.lock().unwrap(),
            [(NotPasted::Whole(NoPaste::KeysUnknown), Ok(()))]
        );
        assert_eq!(
            script.borrow().offered,
            [(Selection::Clipboard, contents::copied_text("unknown"))]
        );
    }

    #[test]
    fn a_dictation_that_starts_connects_the_keyboard_before_its_final_text_comes() {
        let script = script([Previous::Empty, Previous::Empty]);
        let mut worker = worker(&script, None);

        worker.prepare();
        let at_the_start = happened(&script);
        inserted(&mut worker, "pasted");

        assert_eq!(at_the_start, OPENED);
        assert_eq!(opened(&script), OPENED);
    }

    #[test]
    fn a_dictation_that_starts_with_the_keyboard_connected_opens_nothing() {
        let script = script([Previous::Empty, Previous::Empty]);
        let mut worker = worker(&script, None);
        worker.open().unwrap();

        worker.prepare();

        assert_eq!(happened(&script), OPENED);
    }

    #[test]
    fn a_session_lost_between_dictations_is_opened_again_when_the_next_one_starts() {
        let script = script([Previous::Empty, Previous::Empty]);
        failing(&script, "wait between dictations", Failure::SessionEnded);

        run_jobs(
            &script,
            None,
            Vec::new(),
            vec![Job::Prepare, paste_job("pasted", &Heard::default())],
        );

        assert_eq!(
            happened(&script)[..6],
            [
                "connect the clipboard",
                "open a session without a token",
                "wait between dictations",
                "open a session without a token",
                "wait during the recording",
                "take the clipboard",
            ]
        );
    }

    fn with_pieces(script: &Shared, piece_max_chars: usize) -> Worker<FakeDesktop> {
        let mut worker = Worker::new(
            FakeDesktop(Rc::clone(script)),
            &InsertionConfig {
                piece_max_chars,
                ..INSERTION
            },
            None,
        );
        worker.waits.modifiers = WAITED;
        worker
    }

    /// The pieces offered to be pasted, in order, with both previous selections empty.
    fn pasted(script: &Shared) -> Vec<String> {
        script
            .borrow()
            .offered
            .iter()
            .filter(|(selection, _)| *selection == Selection::Primary)
            .map(|(_, snapshot)| {
                String::from_utf8(snapshot.data("text/plain").unwrap().to_vec()).unwrap()
            })
            .collect()
    }

    const TWO_SENTENCES: &str = "Grüße aus Köln. Bis morgen früh.";

    #[test]
    fn a_text_over_the_limit_is_pasted_in_pieces_each_read_before_the_next() {
        let script = script([text("copied"), text("selected")]);

        inserted(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert_eq!(
            happened(&script),
            steps(&[
                &OPENED,
                &TAKEN,
                &[
                    "offer the clipboard: Grüße aus Köln.",
                    "offer the primary selection: Grüße aus Köln.",
                    "sync",
                    "press Shift+Insert",
                    "wait",
                    "offer the clipboard:  Bis morgen früh.",
                    "offer the primary selection:  Bis morgen früh.",
                    "sync",
                    "press Shift+Insert",
                    "wait",
                    "offer the clipboard: copied",
                    "offer the primary selection: selected",
                ],
            ])
        );
    }

    #[test]
    fn a_piece_ends_at_a_sentence_end_else_at_a_space_else_at_the_limit_and_the_pieces_give_the_text()
     {
        let script = script([Previous::Empty, Previous::Empty]);
        let text = "Ja. eins zwei drei Donaudampfschifffahrt";

        inserted(&mut with_pieces(&script, 12), text);

        let pieces = pasted(&script);
        assert_eq!(
            pieces,
            ["Ja.", " eins zwei", " drei", " Donaudampfs", "chifffahrt"]
        );
        assert_eq!(pieces.concat(), text);
    }

    #[test]
    fn the_piece_limit_counts_utf16_code_units_as_claude_code_does() {
        let script = script([Previous::Empty, Previous::Empty]);

        inserted(&mut with_pieces(&script, 4), "Hi 😀😀😀");

        assert_eq!(pasted(&script), ["Hi", " 😀", "😀😀"]);
    }

    #[test]
    fn a_text_within_the_limit_or_with_the_pieces_off_is_pasted_whole() {
        let within = script([Previous::Empty, Previous::Empty]);
        let off = script([Previous::Empty, Previous::Empty]);

        inserted(&mut with_pieces(&within, 20), "Zwanzig Zeichen. Ja!");
        inserted(&mut with_pieces(&off, 0), TWO_SENTENCES);

        assert_eq!(pasted(&within), ["Zwanzig Zeichen. Ja!"]);
        assert_eq!(pasted(&off), [TWO_SENTENCES]);
    }

    #[test]
    fn a_modifier_held_before_a_later_piece_leaves_the_rest_alone_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().holds = vec![0, usize::MAX];

        let troubles = dictated(
            &mut with_pieces(&script, 20),
            "Grüße aus Köln. Bis morgen früh. Tschüss!",
        );

        assert_eq!(
            unpasted(&troubles),
            [Some((
                NotPasted::Rest(NoPaste::ModifierHeld { seconds: 1 }),
                Ok(())
            ))]
        );
        assert_eq!(
            happened(&script)[9..],
            [
                "wait for the modifiers",
                "offer the clipboard:  Bis morgen früh. Tschüss!",
                "sync",
                "offer the primary selection: selected",
            ]
        );
        assert_eq!(
            script.borrow().offered[2],
            (
                Selection::Clipboard,
                contents::copied_text(" Bis morgen früh. Tschüss!")
            )
        );
    }

    #[test]
    fn a_later_piece_that_fails_leaves_the_rest_from_it_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        failing(
            &script,
            "offer the primary selection:  Bis morgen früh.",
            Failure::Clipboard,
        );

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::PieceNotInserted(PasteError::Clipboard(_)),
                    Trouble::LeftOnTheClipboard(NotPasted::RestAfterAFailure),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[9..],
            [
                "offer the clipboard:  Bis morgen früh.",
                "offer the primary selection:  Bis morgen früh.",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_piece_whose_session_is_lost_after_the_key_leaves_the_rest_after_it_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "wait", Failure::SessionEnded);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::PieceAfterTheKey(PasteError::Keyboard(KeyboardError::Disconnected(
                        None
                    ))),
                    Trouble::LeftOnTheClipboard(NotPasted::RestAfterAFailure),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[9..],
            [
                "wait for the clipboard alone",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_first_piece_that_fails_before_its_key_leaves_nothing_on_the_clipboard_as_a_whole_text_does()
     {
        let script = script([text("copied"), text("selected")]);
        failing(&script, "press Shift+Insert", Failure::Paused);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [Trouble::NotInserted(PasteError::Keyboard(
                    KeyboardError::Paused
                ))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[7..],
            [
                "press Shift+Insert",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn the_rest_of_a_final_text_left_on_the_clipboard_says_why_it_was_not_pasted() {
        let left = |what| Trouble::LeftOnTheClipboard(what).to_string();
        let piece_failed =
            Trouble::PieceNotInserted(PasteError::from(KeyboardError::Paused)).to_string();

        let piece_after_the_key =
            Trouble::PieceAfterTheKey(PasteError::from(KeyboardError::Paused)).to_string();
        let unread = Trouble::PieceUnread { millis: 1000 }.to_string();

        assert_eq!(
            left(NotPasted::Rest(NoPaste::ModifierHeld { seconds: 3 })),
            "a modifier key is still held 3 s into the wait before the next piece of this final \
             text, so the rest of this final text is not pasted and stays on the clipboard"
        );
        assert_eq!(
            left(NotPasted::RestAfterAFailure),
            "the pieces of this final text stopped at a failure, so the rest of this final text \
             is not pasted and stays on the clipboard"
        );
        assert_eq!(
            left(NotPasted::RestAfterTheClipboardChanged),
            "another application set the clipboard while this final text was pasted in pieces, so \
             the rest of this final text is not pasted and stays on the clipboard"
        );
        assert!(
            piece_failed.starts_with("cannot paste a piece of this final text"),
            "{piece_failed}"
        );
        assert!(
            piece_after_the_key.starts_with("the paste key of a piece of this final text was sent")
                && piece_after_the_key.contains("if that piece is not at the cursor"),
            "{piece_after_the_key}"
        );
        assert_eq!(
            unread,
            "no window read a piece of this final text within 1000 ms of its paste key"
        );
    }

    #[test]
    fn a_held_back_wait_that_fails_before_a_later_piece_leaves_the_rest_from_it_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().holds = vec![0, 1];
        failing(&script, "wait for the modifiers", Failure::SessionEnded);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::PieceNotInserted(PasteError::Keyboard(KeyboardError::Disconnected(
                        None
                    ))),
                    Trouble::LeftOnTheClipboard(NotPasted::RestAfterAFailure),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[9..],
            [
                "wait for the modifiers",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_question_mark_an_exclamation_mark_and_an_ellipsis_before_a_space_end_a_piece() {
        let lead = script([Previous::Empty, Previous::Empty]);
        let question = script([Previous::Empty, Previous::Empty]);
        let ellipsis = script([Previous::Empty, Previous::Empty]);

        inserted(&mut with_pieces(&lead, 12), "Wirklich? Ja! eins zwei");
        inserted(&mut with_pieces(&question, 12), "Na? eins zwei drei");
        inserted(&mut with_pieces(&ellipsis, 12), "Tja… eins zwei drei");

        assert_eq!(pasted(&lead), ["Wirklich?", " Ja!", " eins zwei"]);
        assert_eq!(pasted(&question), ["Na?", " eins zwei", " drei"]);
        assert_eq!(pasted(&ellipsis), ["Tja…", " eins zwei", " drei"]);
    }

    #[test]
    fn a_character_longer_than_the_limit_is_a_piece_of_its_own() {
        let script = script([Previous::Empty, Previous::Empty]);

        inserted(&mut with_pieces(&script, 1), "😀😀");

        assert_eq!(pasted(&script), ["😀", "😀"]);
    }

    #[test]
    fn a_piece_no_window_reads_stops_the_pieces_and_goes_on_the_clipboard_with_the_rest() {
        let script = script([Previous::Empty, Previous::Empty]);
        script.borrow_mut().reads = vec![true, false];

        let troubles = dictated(&mut with_pieces(&script, 6), "Eins. Zwei. Drei.");

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::PieceUnread { .. },
                    Trouble::LeftOnTheClipboard(NotPasted::RestAfterAFailure),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(pasted(&script), ["Eins.", " Zwei."]);
        assert_eq!(
            script.borrow().offered.last(),
            Some(&(Selection::Clipboard, contents::copied_text(" Zwei. Drei.")))
        );
    }

    #[test]
    fn a_clipboard_another_application_sets_between_pieces_stops_them_and_takes_the_rest() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().taken_during_the_wait = Some(Selection::Clipboard);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert_eq!(
            unpasted(&troubles),
            [Some((NotPasted::RestAfterTheClipboardChanged, Ok(())))]
        );
        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "someone else sets the clipboard",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_primary_selection_another_application_sets_between_pieces_gets_its_contents_back_at_the_end()
     {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().taken_during_the_wait = Some(Selection::Primary);

        inserted(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "someone else sets the primary selection",
                "take the primary selection",
                "offer the clipboard:  Bis morgen früh.",
                "offer the primary selection:  Bis morgen früh.",
                "sync",
                "press Shift+Insert",
                "wait",
                "offer the clipboard: copied",
                "offer the primary selection: someone else's",
            ]
        );
    }

    #[test]
    fn a_first_piece_no_window_reads_leaves_the_whole_text_on_the_clipboard() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().reads = vec![false];

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert_eq!(
            unpasted(&troubles),
            [Some((NotPasted::WholeUnread { millis: 5 }, Ok(())))]
        );
        assert_eq!(
            troubles[0].to_string(),
            "no window read the first piece of this final text within 5 ms of its paste key, so \
             this final text is not pasted and stays on the clipboard"
        );
        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "offer the clipboard: Grüße aus Köln. Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_clipboard_set_during_the_modifier_wait_before_a_later_piece_is_told_as_changed() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().holds = vec![0, usize::MAX];
        script.borrow_mut().taken_during_the_modifiers = Some(Selection::Clipboard);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert_eq!(
            unpasted(&troubles),
            [Some((NotPasted::RestAfterTheClipboardChanged, Ok(())))]
        );
        assert_eq!(
            happened(&script)[9..],
            [
                "wait for the modifiers",
                "someone else sets the clipboard",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_text_pasted_whole_that_no_window_reads_comes_back_as_before() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().reads = vec![false];

        inserted(&mut with_pieces(&script, 800), TWO_SENTENCES);

        assert_eq!(
            happened(&script)[8..],
            [
                "wait",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_last_piece_no_window_reads_goes_on_the_clipboard_alone() {
        let script = script([text("copied"), text("selected")]);
        script.borrow_mut().reads = vec![true, false];

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [
                    Trouble::PieceUnread { millis: 5 },
                    Trouble::LeftOnTheClipboard(NotPasted::RestAfterAFailure),
                ]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[13..],
            [
                "wait",
                "offer the clipboard:  Bis morgen früh.",
                "sync",
                "offer the primary selection: selected",
            ]
        );
    }

    #[test]
    fn a_last_piece_whose_session_is_lost_after_the_key_says_only_that_piece_may_be_missing() {
        let script = script([text("copied"), text("selected")]);
        failing_after(&script, "wait", 1, Failure::SessionEnded);

        let troubles = dictated(&mut with_pieces(&script, 20), TWO_SENTENCES);

        assert!(
            matches!(
                troubles[..],
                [Trouble::PieceAfterTheKey(PasteError::Keyboard(
                    KeyboardError::Disconnected(None)
                ))]
            ),
            "{troubles:?}"
        );
        assert_eq!(
            happened(&script)[13..],
            [
                "wait",
                "wait for the clipboard alone",
                "offer the clipboard: copied",
                "offer the primary selection: selected",
            ]
        );
    }
}
