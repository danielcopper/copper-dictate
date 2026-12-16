use std::collections::HashMap;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use futures_core::Stream;
use ureq::http::Uri;
use zbus::wire::Variant;
use zbus::{Connection, Proxy};

use super::shortcuts::DESKTOP_ENTRY_NAME;
use crate::daemon::config::NotificationConfig;
use crate::dictation::ServerFailure;
use crate::log;
use crate::session::{Busy, Failure, NoPaste, NotPasted, Notifier, Refusal};

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const APP_NAME: &str = "copper-dictate";
/// Other applications' notifications may send their actions to this daemon too.
const RETRY: &str = "copper-dictate-retry";
const RETRY_OFFER: &str =
    "The recording is kept: Retry, or `copper-dictate retry`, sends it again.";
/// Notification servers show a text of any length; the final server's answer and the reasons the
/// live server or the correction failed are cut to this.
const ANSWER_LIMIT: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Message {
    summary: String,
    body: String,
    retry: bool,
}

impl Message {
    /// KDE Plasma drops the actions of a notification that expired, unless it is resident.
    fn expire_timeout(&self) -> i32 {
        if self.retry { 0 } else { -1 }
    }

    /// KDE Plasma keeps notifications of no installed desktop entry out of its history.
    fn hints(&self) -> HashMap<&'static str, Variant<'static>> {
        let mut hints = HashMap::from([("desktop-entry", Variant::from(DESKTOP_ENTRY_NAME))]);
        if self.retry {
            hints.insert("resident", Variant::from(true));
        }
        hints
    }
}

enum Command {
    Show(Message),
    /// Closes the notification that offers the retry, as its recording is being retried,
    /// replaced or deleted.
    CloseRetry,
}

/// The calls to the desktop's notification service.
trait Desktop: Send + 'static {
    fn show(&mut self, message: &Message) -> zbus::Result<u32>;
    fn close(&mut self, id: u32) -> zbus::Result<()>;
}

struct Notifications {
    server: Option<String>,
    commands: Sender<Command>,
}

impl Notifier for Notifications {
    fn refused(&self, refusal: &Refusal) {
        self.send(Command::Show(refused(refusal)));
    }

    fn failed(&self, failure: &Failure) {
        if matches!(failure, Failure::FinalServer { .. }) {
            self.send(Command::CloseRetry);
        }
        self.send(Command::Show(failed(self.server.as_deref(), failure)));
    }

    fn retrying(&self) {
        self.send(Command::CloseRetry);
    }

    fn unreadable(&self, reason: &str) {
        self.send(Command::Show(unreadable(reason)));
    }

    fn copied(&self) {
        self.send(Command::Show(copied()));
    }

    fn not_copied(&self, reason: &str, kept: bool) {
        if kept {
            self.send(Command::CloseRetry);
        }
        self.send(Command::Show(not_copied(reason, kept)));
    }

    fn blank(&self) {
        self.send(Command::Show(blank()));
    }

    fn kept(&self) {
        self.send(Command::Show(kept()));
    }

    fn uncorrected(&self, reason: &str) {
        self.send(Command::Show(uncorrected(reason)));
    }

    fn incomplete(&self, reason: &str) {
        self.send(Command::Show(incomplete(reason)));
    }

    fn not_pasted(&self, what: NotPasted, copied: Result<(), &str>) {
        self.send(Command::Show(not_pasted(what, copied)));
    }
}

impl Notifications {
    fn new(endpoint: Option<&Uri>, commands: Sender<Command>) -> Self {
        Self {
            server: endpoint.map(server_name),
            commands,
        }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

/// Where the notifications are turned off or the desktop has no session bus: shows nothing.
pub(crate) struct NoNotifications;

impl Notifier for NoNotifications {
    fn refused(&self, _refusal: &Refusal) {}

    fn failed(&self, _failure: &Failure) {}

    fn retrying(&self) {}

    fn unreadable(&self, _reason: &str) {}

    fn copied(&self) {}

    fn not_copied(&self, _reason: &str, _kept: bool) {}

    fn blank(&self) {}

    fn kept(&self) {}

    fn uncorrected(&self, _reason: &str) {}

    fn incomplete(&self, _reason: &str) {}

    fn not_pasted(&self, _what: NotPasted, _copied: Result<(), &str>) {}
}

/// The notifications, and the retries their action asks for; without a session bus the
/// daemon says so once and shows none.
pub(crate) fn start(
    config: &NotificationConfig,
    endpoint: Option<&Uri>,
) -> (Box<dyn Notifier>, Receiver<()>) {
    start_with(config, endpoint, || zbus::block_on(Connection::session()))
}

fn start_with(
    config: &NotificationConfig,
    endpoint: Option<&Uri>,
    connect: impl FnOnce() -> zbus::Result<Connection>,
) -> (Box<dyn Notifier>, Receiver<()>) {
    let (retries, requested) = mpsc::channel();
    if !config.enabled {
        return (Box::new(NoNotifications), requested);
    }
    match connect() {
        Ok(connection) => {
            let (commands, received) = mpsc::channel();
            let shown = Shown::default();
            let listening = connection.clone();
            let actions = shown.clone();
            spawn("notification actions", move || {
                listen(&listening, &actions, &retries);
            });
            spawn("notifications", move || {
                run(Bus { connection }, &received, &shown);
            });
            (Box::new(Notifications::new(endpoint, commands)), requested)
        }
        Err(error) => {
            log::eprint(format_args!(
                "cannot show desktop notifications: the session bus cannot be reached: {error}"
            ));
            (Box::new(NoNotifications), requested)
        }
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().name(name.to_owned()).spawn(run) {
        log::eprint(format_args!("cannot show desktop notifications: {error}"));
    }
}

fn server_name(endpoint: &Uri) -> String {
    let host = endpoint.host().unwrap_or_default();
    let port = endpoint
        .port_u16()
        .unwrap_or(if endpoint.scheme_str() == Some("https") {
            443
        } else {
            80
        });
    format!("{host}:{port}")
}

fn refused(refusal: &Refusal) -> Message {
    let (summary, body) = match refusal {
        Refusal::Busy(Busy::Recording) => (
            "Dictation running",
            "A recording is in progress; stop or cancel it first.".to_owned(),
        ),
        Refusal::Busy(Busy::Transcribing) => (
            "Dictation running",
            "A transcription is still in progress; try again when its text is in.".to_owned(),
        ),
        Refusal::CannotStart(reason) => (
            "Recording not started",
            format!("The microphone does not start: {reason}"),
        ),
    };
    message(summary, &body, false)
}

fn failed(server: Option<&str>, failure: &Failure) -> Message {
    let body = match failure {
        Failure::Recording(reason) => format!("The recording failed: {reason}"),
        Failure::NoAudio => "The microphone delivered no audio, so nothing was sent.".to_owned(),
        Failure::NoLiveText(None) => {
            "The live server gave no text, so nothing was inserted.".to_owned()
        }
        Failure::NoLiveText(Some(reason)) => format!(
            "The live server gave no text, so nothing was inserted: {}.",
            cut(reason)
        ),
        Failure::FinalServer { failure, kept } => {
            let reason = match failure {
                ServerFailure::Unreachable(reason) => format!("cannot be reached: {reason}"),
                ServerFailure::Status { status, answer } => {
                    format!("answered with HTTP status {status}: {}", cut(answer))
                }
                ServerFailure::NoAnswer { seconds } => {
                    format!("did not answer within {seconds} seconds")
                }
                ServerFailure::NoText(reason) => {
                    format!("answered without a transcription: {reason}")
                }
            };
            let retry = match kept {
                Ok(()) => RETRY_OFFER.to_owned(),
                Err(why) => format!("The recording could not be kept for a retry: {why}."),
            };
            let server = server.map_or_else(String::new, |server| format!(" {server}"));
            format!("The final server{server} {reason}. {retry}")
        }
    };
    message(
        "Dictation failed",
        &body,
        matches!(failure, Failure::FinalServer { kept: Ok(()), .. }),
    )
}

fn unreadable(reason: &str) -> Message {
    message(
        "Retry failed",
        &format!("Nothing was sent: {reason}."),
        false,
    )
}

fn copied() -> Message {
    message(
        "Final text copied",
        "The retried final text is on the clipboard: paste it with Ctrl+V.",
        false,
    )
}

fn not_copied(reason: &str, kept: bool) -> Message {
    let after = if kept {
        RETRY_OFFER
    } else {
        "The text could not be kept: its recording is no longer the one kept for a retry."
    };
    message(
        "Final text not copied",
        &format!("The retried final text could not be put on the clipboard: {reason}. {after}"),
        kept,
    )
}

fn blank() -> Message {
    message(
        "Retry gave no text",
        "The final server answered the retry without any text, so nothing was copied and the \
         recording is deleted.",
        false,
    )
}

fn kept() -> Message {
    message(
        "Dictation kept for a retry",
        &format!("A dictation was kept for a retry before copper-dictate started. {RETRY_OFFER}"),
        true,
    )
}

fn uncorrected(reason: &str) -> Message {
    message(
        "Final text not corrected",
        &format!(
            "The final text is as it was heard, without the correction: {}.",
            cut(reason)
        ),
        false,
    )
}

fn incomplete(reason: &str) -> Message {
    message(
        "Text may miss words",
        &format!(
            "The live server failed during the dictation, so the inserted text may miss words: {}.",
            cut(reason)
        ),
        false,
    )
}

fn not_pasted(what: NotPasted, copied: Result<(), &str>) -> Message {
    let why = match what {
        NotPasted::Whole(why) => reason(why, false),
        NotPasted::WholeUnread { millis } => format!(
            "No window read the first piece of the final text within {millis} ms of its paste \
             key, so it was not pasted"
        ),
        NotPasted::Rest(why) => reason(why, true),
        NotPasted::RestAfterAFailure => {
            "Pasting a piece of the final text failed, as the daemon's \
             log says, so the rest of it was not pasted"
                .to_owned()
        }
        NotPasted::RestAfterTheClipboardChanged => "Another application set the clipboard while \
             the final text was pasted in pieces, so the rest of it was not pasted"
            .to_owned(),
    };
    match (what, copied) {
        (NotPasted::Whole(_) | NotPasted::WholeUnread { .. }, Ok(())) => message(
            "Final text not pasted",
            &format!("{why}. It is on the clipboard: paste it with Ctrl+V."),
            false,
        ),
        (NotPasted::Whole(_) | NotPasted::WholeUnread { .. }, Err(reason)) => message(
            "Final text not inserted",
            &format!("{why}, and it could not be put on the clipboard: {reason}."),
            false,
        ),
        (_, Ok(())) => message(
            "Final text pasted in part",
            &format!("{why}. The rest is on the clipboard: paste it with Ctrl+V."),
            false,
        ),
        (_, Err(reason)) => message(
            "Final text pasted in part",
            &format!("{why}, and it could not be put on the clipboard: {reason}."),
            false,
        ),
    }
}

fn reason(why: NoPaste, before_a_later_piece: bool) -> String {
    let (since, it, text) = if before_a_later_piece {
        (
            "a piece of the final text was pasted",
            "the rest of it",
            "the rest of the final text",
        )
    } else {
        ("the final text was ready", "it", "the final text")
    };
    match why {
        NoPaste::ModifierHeld { seconds } => format!(
            "A modifier key such as Meta was still held {seconds} seconds after {since}, so {it} \
             was not pasted"
        ),
        NoPaste::NoAnswer { seconds } => format!(
            "The desktop did not say within {seconds} seconds whether a modifier key such as Meta \
             was held, so {text} was not pasted"
        ),
        NoPaste::KeysUnknown => format!(
            "Whether a modifier key such as Meta was held was unknown, as the remote control \
             connected only once the final text was ready, so {it} was not pasted"
        ),
    }
}

fn cut(answer: &str) -> String {
    match answer.char_indices().nth(ANSWER_LIMIT) {
        Some((end, _)) => format!("{}…", &answer[..end]),
        None => answer.to_owned(),
    }
}

/// The body may hold markup on some notification servers; the text stays text.
fn message(summary: &str, body: &str, retry: bool) -> Message {
    let body = body
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Message {
        summary: summary.to_owned(),
        body,
        retry,
    }
}

/// The notification that offers the retry while it stands.
#[derive(Clone, Default)]
struct Shown(Arc<Mutex<Option<u32>>>);

impl Shown {
    fn offering_retry(&self) -> MutexGuard<'_, Option<u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, id: u32, offers_retry: bool) {
        if offers_retry {
            *self.offering_retry() = Some(id);
        }
    }

    fn take_retry(&self) -> Option<u32> {
        self.offering_retry().take()
    }

    fn offers_retry(&self, id: u32) -> bool {
        *self.offering_retry() == Some(id)
    }
}

fn run(mut desktop: impl Desktop, commands: &Receiver<Command>, shown: &Shown) {
    for command in commands {
        match command {
            Command::Show(message) => match desktop.show(&message) {
                Ok(id) => shown.add(id, message.retry),
                Err(error) => log::eprint(format_args!(
                    "cannot show the desktop notification \"{}\": {error}",
                    message.summary
                )),
            },
            Command::CloseRetry => close_retry(&mut desktop, shown),
        }
    }
}

fn close_retry(desktop: &mut impl Desktop, shown: &Shown) {
    if let Some(id) = shown.take_retry()
        && let Err(error) = desktop.close(id)
    {
        log::eprint(format_args!(
            "cannot close the desktop notification that offers the retry: {error}"
        ));
    }
}

fn on_action(shown: &Shown, id: u32, action: &str, retries: &Sender<()>) {
    if action == RETRY && shown.offers_retry(id) {
        let _ = retries.send(());
    }
}

async fn proxy(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(connection, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS).await
}

struct Bus {
    connection: Connection,
}

impl Desktop for Bus {
    fn close(&mut self, id: u32) -> zbus::Result<()> {
        zbus::block_on(async {
            proxy(&self.connection)
                .await?
                .call("CloseNotification", &(id,))
                .await
        })
    }

    fn show(&mut self, message: &Message) -> zbus::Result<u32> {
        let actions: Vec<&str> = if message.retry {
            vec![RETRY, "Retry"]
        } else {
            Vec::new()
        };
        zbus::block_on(async {
            proxy(&self.connection)
                .await?
                .call(
                    "Notify",
                    &(
                        APP_NAME,
                        0u32,
                        "",
                        message.summary.as_str(),
                        message.body.as_str(),
                        actions,
                        message.hints(),
                        message.expire_timeout(),
                    ),
                )
                .await
        })
    }
}

fn listen(connection: &Connection, shown: &Shown, retries: &Sender<()>) {
    let listened = zbus::block_on(async {
        let mut invoked = proxy(connection)
            .await?
            .receive_signal("ActionInvoked")
            .await?;
        while let Some(signal) = poll_fn(|context| Pin::new(&mut invoked).poll_next(context)).await
        {
            if let Ok((id, action)) = signal.body().deserialize::<(u32, String)>() {
                on_action(shown, id, &action, retries);
            }
        }
        zbus::Result::Ok(())
    });
    if let Err(error) = listened {
        log::eprint(format_args!(
            "the retry action of desktop notifications does not work: {error}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::path::Path;
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use ureq::http::Uri;
    use zbus::wire::Variant;

    use super::{
        Desktop, Message, Notifications, RETRY, Shown, on_action, run, server_name, start_with,
    };
    use crate::daemon::config::NotificationConfig;
    use crate::dictation::ServerFailure;
    use crate::platform::shortcuts::desktop_entry_path;
    use crate::session::{Busy, Failure, NoPaste, NotPasted, Notifier, Refusal};
    use crate::test_support::wait_until;

    fn kept(failure: ServerFailure) -> Failure {
        Failure::FinalServer {
            failure,
            kept: Ok(()),
        }
    }

    fn endpoint() -> Uri {
        "http://whisper.lan:8000/v1/audio/transcriptions"
            .parse()
            .unwrap()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Show(Message),
        Close(u32),
    }

    /// Numbers the notifications it shows from 101.
    #[derive(Clone, Default)]
    struct FakeDesktop {
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl Desktop for FakeDesktop {
        fn show(&mut self, message: &Message) -> zbus::Result<u32> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(Call::Show(message.clone()));
            let shown = calls
                .iter()
                .filter(|call| matches!(call, Call::Show(_)))
                .count();
            Ok(u32::try_from(shown).unwrap() + 100)
        }

        fn close(&mut self, id: u32) -> zbus::Result<()> {
            self.calls.lock().unwrap().push(Call::Close(id));
            Ok(())
        }
    }

    struct Shows {
        notifications: Notifications,
        desktop: FakeDesktop,
        shown: Shown,
    }

    impl Shows {
        fn new() -> Self {
            let (commands, received) = mpsc::channel();
            let desktop = FakeDesktop::default();
            let shown = Shown::default();
            thread::spawn({
                let desktop = desktop.clone();
                let shown = shown.clone();
                move || run(desktop, &received, &shown)
            });
            Self {
                notifications: Notifications::new(Some(&endpoint()), commands),
                desktop,
                shown,
            }
        }

        fn calls(&self, count: usize) -> Vec<Call> {
            wait_until(|| self.desktop.calls.lock().unwrap().len() >= count);
            self.desktop.calls.lock().unwrap().clone()
        }

        fn messages(&self, count: usize) -> Vec<Message> {
            wait_until(|| self.messages_now().len() >= count);
            self.messages_now()
        }

        fn messages_now(&self) -> Vec<Message> {
            self.desktop
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter_map(|call| match call {
                    Call::Show(message) => Some(message.clone()),
                    Call::Close(_) => None,
                })
                .collect()
        }

        fn failed(&self, failure: ServerFailure) -> Message {
            self.notifications.failed(&kept(failure));
            self.messages(1).pop().unwrap()
        }

        fn server_failed(&self) {
            self.notifications
                .failed(&kept(ServerFailure::Unreachable("down".to_owned())));
        }

        /// Waits until every command sent so far has been handled.
        fn settled(&self) {
            let marker = Refusal::CannotStart("marker".to_owned());
            self.notifications.refused(&marker);
            wait_until(|| {
                self.messages_now()
                    .last()
                    .is_some_and(|message| message.body.ends_with("marker"))
            });
        }
    }

    fn retries_after(shown: &Shown, id: u32, action: &str) -> Receiver<()> {
        let (retries, requested) = mpsc::channel();
        on_action(shown, id, action, &retries);
        requested
    }

    #[test]
    fn an_unreachable_final_server_is_named_by_host_and_port_with_the_reason_and_offers_a_retry() {
        let message =
            Shows::new().failed(ServerFailure::Unreachable("Connection refused".to_owned()));

        assert_eq!(message.summary, "Dictation failed");
        assert!(
            message.body.starts_with(
                "The final server whisper.lan:8000 cannot be reached: Connection refused."
            ),
            "{}",
            message.body
        );
        assert!(message.retry);
    }

    #[test]
    fn an_http_error_names_the_server_and_the_status_and_offers_a_retry() {
        let message = Shows::new().failed(ServerFailure::Status {
            status: 503,
            answer: "<busy>".to_owned(),
        });

        assert!(
            message.body.starts_with(
                "The final server whisper.lan:8000 answered with HTTP status 503: &lt;busy&gt;."
            ),
            "{}",
            message.body
        );
        assert!(message.retry);
    }

    #[test]
    fn every_failure_of_the_final_server_offers_a_retry() {
        for failure in [
            ServerFailure::NoAnswer { seconds: 32 },
            ServerFailure::NoText("missing field `text`".to_owned()),
        ] {
            let message = Shows::new().failed(failure.clone());

            assert!(message.retry, "{failure:?}");
            assert!(message.body.contains("whisper.lan:8000"), "{failure:?}");
        }
    }

    #[test]
    fn a_failure_whose_recording_was_not_kept_says_why_and_offers_no_retry() {
        let shows = Shows::new();

        shows.notifications.failed(&Failure::FinalServer {
            failure: ServerFailure::Unreachable("Connection refused".to_owned()),
            kept: Err("/state/failed-recording.wav: No space left on device".to_owned()),
        });

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(
            message.body,
            "The final server whisper.lan:8000 cannot be reached: Connection refused. The recording \
             could not be kept for a retry: /state/failed-recording.wav: No space left on device."
        );
        assert!(!message.retry);
    }

    #[test]
    fn a_failure_whose_recording_was_not_kept_closes_the_notification_that_offered_the_retry() {
        let shows = Shows::new();
        shows.server_failed();

        shows.notifications.failed(&Failure::FinalServer {
            failure: ServerFailure::NoAnswer { seconds: 32 },
            kept: Err("no room".to_owned()),
        });

        let calls = shows.calls(3);
        assert_eq!(calls[1], Call::Close(101));
        assert!(matches!(&calls[2], Call::Show(message) if !message.retry));
        assert!(!shows.shown.offers_retry(101));
        assert!(!shows.shown.offers_retry(102));
    }

    #[test]
    fn a_kept_recording_a_retry_cannot_read_is_notified_with_the_reason_and_without_the_retry() {
        let shows = Shows::new();

        shows
            .notifications
            .unreadable("the kept recording /state/failed-recording.wav is not a recording copper-dictate wrote");

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Retry failed");
        assert_eq!(
            message.body,
            "Nothing was sent: the kept recording /state/failed-recording.wav is not a recording \
             copper-dictate wrote."
        );
        assert!(!message.retry);
    }

    #[test]
    fn a_retried_text_on_the_clipboard_is_notified_with_ctrl_v_and_without_the_retry() {
        let shows = Shows::new();
        shows.server_failed();
        shows.notifications.retrying();

        shows.notifications.copied();

        let calls = shows.calls(3);
        assert_eq!(calls[1], Call::Close(101));
        let Call::Show(message) = &calls[2] else {
            panic!("{calls:?}");
        };
        assert_eq!(message.summary, "Final text copied");
        assert_eq!(
            message.body,
            "The retried final text is on the clipboard: paste it with Ctrl+V."
        );
        assert!(!message.retry);
        assert!(!shows.shown.offers_retry(102));
    }

    #[test]
    fn a_text_not_pasted_says_why_and_where_it_is() {
        let shows = Shows::new();
        let seconds = 3;

        shows
            .notifications
            .not_pasted(NotPasted::Whole(NoPaste::ModifierHeld { seconds }), Ok(()));
        shows.notifications.not_pasted(
            NotPasted::Whole(NoPaste::ModifierHeld { seconds }),
            Err("the compositor ended the clipboard device"),
        );
        shows
            .notifications
            .not_pasted(NotPasted::Whole(NoPaste::NoAnswer { seconds }), Ok(()));
        shows
            .notifications
            .not_pasted(NotPasted::Whole(NoPaste::KeysUnknown), Ok(()));

        let messages = shows.messages(4);
        let summaries: Vec<_> = messages
            .iter()
            .map(|message| &message.summary[..])
            .collect();
        assert_eq!(
            summaries,
            [
                "Final text not pasted",
                "Final text not inserted",
                "Final text not pasted",
                "Final text not pasted"
            ]
        );
        assert_eq!(
            messages[0].body,
            "A modifier key such as Meta was still held 3 seconds after the final text was ready, \
             so it was not pasted. It is on the clipboard: paste it with Ctrl+V."
        );
        assert_eq!(
            messages[1].body,
            "A modifier key such as Meta was still held 3 seconds after the final text was ready, \
             so it was not pasted, and it could not be put on the clipboard: the compositor ended \
             the clipboard device."
        );
        assert_eq!(
            messages[2].body,
            "The desktop did not say within 3 seconds whether a modifier key such as Meta was \
             held, so the final text was not pasted. It is on the clipboard: paste it with Ctrl+V."
        );
        assert_eq!(
            messages[3].body,
            "Whether a modifier key such as Meta was held was unknown, as the remote control \
             connected only once the final text was ready, so it was not pasted. It is on the \
             clipboard: paste it with Ctrl+V."
        );
        assert!(messages.iter().all(|message| !message.retry));
    }

    #[test]
    fn a_text_whose_first_piece_no_window_read_is_not_pasted_and_on_the_clipboard() {
        let shows = Shows::new();

        shows
            .notifications
            .not_pasted(NotPasted::WholeUnread { millis: 1000 }, Ok(()));

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Final text not pasted");
        assert_eq!(
            message.body,
            "No window read the first piece of the final text within 1000 ms of its paste key, so \
             it was not pasted. It is on the clipboard: paste it with Ctrl+V."
        );
    }

    #[test]
    fn a_text_pasted_in_part_says_so_why_and_that_the_rest_is_on_the_clipboard() {
        let shows = Shows::new();
        let seconds = 3;

        shows
            .notifications
            .not_pasted(NotPasted::Rest(NoPaste::ModifierHeld { seconds }), Ok(()));
        shows
            .notifications
            .not_pasted(NotPasted::Rest(NoPaste::NoAnswer { seconds }), Ok(()));
        shows
            .notifications
            .not_pasted(NotPasted::RestAfterAFailure, Ok(()));
        shows.notifications.not_pasted(
            NotPasted::RestAfterAFailure,
            Err("the compositor ended the clipboard device"),
        );
        shows
            .notifications
            .not_pasted(NotPasted::RestAfterTheClipboardChanged, Ok(()));

        let messages = shows.messages(5);
        assert!(
            messages
                .iter()
                .all(|message| message.summary == "Final text pasted in part" && !message.retry),
            "{messages:?}"
        );
        assert_eq!(
            messages[0].body,
            "A modifier key such as Meta was still held 3 seconds after a piece of the final text \
             was pasted, so the rest of it was not pasted. The rest is on the clipboard: paste it \
             with Ctrl+V."
        );
        assert_eq!(
            messages[1].body,
            "The desktop did not say within 3 seconds whether a modifier key such as Meta was \
             held, so the rest of the final text was not pasted. The rest is on the clipboard: \
             paste it with Ctrl+V."
        );
        assert_eq!(
            messages[2].body,
            "Pasting a piece of the final text failed, as the daemon's log says, so the rest of it \
             was not pasted. The rest is on the clipboard: paste it with Ctrl+V."
        );
        assert_eq!(
            messages[3].body,
            "Pasting a piece of the final text failed, as the daemon's log says, so the rest of it \
             was not pasted, and it could not be put on the clipboard: the compositor ended the \
             clipboard device."
        );
        assert_eq!(
            messages[4].body,
            "Another application set the clipboard while the final text was pasted in pieces, so \
             the rest of it was not pasted. The rest is on the clipboard: paste it with Ctrl+V."
        );
    }

    #[test]
    fn a_retried_text_not_copied_gives_the_reason_says_the_recording_is_kept_and_offers_the_retry()
    {
        let shows = Shows::new();
        shows.server_failed();
        shows.notifications.retrying();

        shows
            .notifications
            .not_copied("the compositor ended the clipboard device", true);

        let message = shows.messages(2).pop().unwrap();
        assert_eq!(message.summary, "Final text not copied");
        assert_eq!(
            message.body,
            "The retried final text could not be put on the clipboard: the compositor ended the \
             clipboard device. The recording is kept: Retry, or `copper-dictate retry`, sends it \
             again."
        );
        assert!(message.retry);
        wait_until(|| shows.shown.offers_retry(102));
        assert_eq!(retries_after(&shows.shown, 102, RETRY).try_recv(), Ok(()));
        shows.notifications.retrying();
        assert_eq!(shows.calls(4)[3], Call::Close(102));
    }

    #[test]
    fn a_retried_text_not_copied_closes_a_notification_that_still_offers_the_retry() {
        let shows = Shows::new();
        shows.server_failed();

        shows.notifications.not_copied("no seat", true);

        let calls = shows.calls(3);
        assert_eq!(calls[1], Call::Close(101));
        assert!(matches!(&calls[2], Call::Show(message) if message.retry));
        wait_until(|| shows.shown.offers_retry(102));
    }

    #[test]
    fn a_retried_text_not_copied_whose_recording_is_no_longer_kept_says_it_is_lost_without_the_retry()
     {
        let shows = Shows::new();
        shows.server_failed();

        shows.notifications.not_copied("no seat", false);

        shows.settled();
        let calls = shows.calls(3);
        assert!(
            !calls.iter().any(|call| matches!(call, Call::Close(_))),
            "{calls:?}"
        );
        let Call::Show(message) = &calls[1] else {
            panic!("{calls:?}");
        };
        assert_eq!(message.summary, "Final text not copied");
        assert_eq!(
            message.body,
            "The retried final text could not be put on the clipboard: no seat. The text could \
             not be kept: its recording is no longer the one kept for a retry."
        );
        assert!(!message.retry);
        assert!(
            shows.shown.offers_retry(101),
            "the newer recording's retry stays"
        );
    }

    #[test]
    fn a_retry_that_gave_no_text_says_the_recording_is_deleted_without_the_retry() {
        let shows = Shows::new();

        shows.notifications.blank();

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Retry gave no text");
        assert_eq!(
            message.body,
            "The final server answered the retry without any text, so nothing was copied and the \
             recording is deleted."
        );
        assert!(!message.retry);
    }

    #[test]
    fn a_text_left_uncorrected_is_notified_with_the_reason_and_without_the_retry() {
        let shows = Shows::new();

        shows
            .notifications
            .uncorrected("the correction server did not answer within 3000 ms");

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Final text not corrected");
        assert_eq!(
            message.body,
            "The final text is as it was heard, without the correction: the correction server did \
             not answer within 3000 ms."
        );
        assert!(!message.retry);
    }

    #[test]
    fn a_live_server_that_gave_no_text_is_notified_without_the_retry() {
        let shows = Shows::new();

        shows.notifications.failed(&Failure::NoLiveText(None));
        shows.notifications.failed(&Failure::NoLiveText(Some(
            "it answered 500: down".to_owned(),
        )));

        let messages = shows.messages(2);
        assert_eq!(
            messages
                .iter()
                .map(|message| (
                    message.summary.as_str(),
                    message.body.as_str(),
                    message.retry
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "Dictation failed",
                    "The live server gave no text, so nothing was inserted.",
                    false
                ),
                (
                    "Dictation failed",
                    "The live server gave no text, so nothing was inserted: it answered 500: down.",
                    false
                ),
            ]
        );
    }

    #[test]
    fn a_live_text_that_may_miss_words_is_notified_with_the_reason_and_without_the_retry() {
        let shows = Shows::new();

        shows.notifications.incomplete("it answered 500: down");

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Text may miss words");
        assert_eq!(
            message.body,
            "The live server failed during the dictation, so the inserted text may miss words: it \
             answered 500: down."
        );
        assert!(!message.retry);
    }

    #[test]
    fn a_long_answer_is_cut_short() {
        let message = Shows::new().failed(ServerFailure::Status {
            status: 500,
            answer: "x".repeat(1000),
        });

        assert!(
            message
                .body
                .contains(&format!("500: {}…. ", "x".repeat(200))),
            "{}",
            message.body
        );
    }

    #[test]
    fn a_refusal_and_a_failed_recording_notify_without_the_retry() {
        let shows = Shows::new();

        shows
            .notifications
            .refused(&Refusal::CannotStart("no input device".to_owned()));
        shows
            .notifications
            .refused(&Refusal::Busy(Busy::Transcribing));
        shows.notifications.refused(&Refusal::Busy(Busy::Recording));
        shows
            .notifications
            .failed(&Failure::Recording("the device is gone".to_owned()));
        shows.notifications.failed(&Failure::NoAudio);

        let messages = shows.messages(5);
        assert_eq!(messages.len(), 5);
        assert!(
            messages.iter().all(|message| !message.retry),
            "{messages:?}"
        );
        assert_eq!(
            messages[0].body,
            "The microphone does not start: no input device"
        );
        assert_eq!(messages[3].body, "The recording failed: the device is gone");
    }

    #[test]
    fn with_the_notifications_turned_off_nothing_connects_to_the_desktop_or_asks_for_a_retry() {
        let connected = Cell::new(false);

        let (_notifier, retries) = start_with(
            &NotificationConfig { enabled: false },
            Some(&endpoint()),
            || {
                connected.set(true);
                Err(zbus::Error::Unsupported)
            },
        );

        assert!(!connected.get());
        assert_eq!(retries.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn the_retry_action_of_the_notification_that_offers_it_asks_for_a_retry() {
        let shows = Shows::new();
        shows.server_failed();
        wait_until(|| shows.shown.offers_retry(101));

        assert_eq!(retries_after(&shows.shown, 101, RETRY).try_recv(), Ok(()));
    }

    #[test]
    fn the_retry_action_of_a_notification_that_does_not_offer_it_asks_for_nothing() {
        let shows = Shows::new();
        shows.server_failed();
        wait_until(|| shows.shown.offers_retry(101));

        assert!(
            retries_after(&shows.shown, 7, RETRY).try_recv().is_err(),
            "one this daemon did not show"
        );
    }

    #[test]
    fn a_recording_kept_at_the_start_is_notified_with_the_retry() {
        let shows = Shows::new();

        shows.notifications.kept();

        let message = shows.messages(1).pop().unwrap();
        assert_eq!(message.summary, "Dictation kept for a retry");
        assert_eq!(
            message.body,
            "A dictation was kept for a retry before copper-dictate started. The recording is \
             kept: Retry, or `copper-dictate retry`, sends it again."
        );
        assert!(message.retry);
        wait_until(|| shows.shown.offers_retry(101));
        assert_eq!(retries_after(&shows.shown, 101, RETRY).try_recv(), Ok(()));
        shows.notifications.retrying();
        assert_eq!(shows.calls(2)[1], Call::Close(101));
    }

    #[test]
    fn every_notification_names_the_desktop_entry_install_desktop_writes() {
        let shows = Shows::new();
        shows.server_failed();
        shows.notifications.failed(&Failure::NoAudio);
        shows.notifications.refused(&Refusal::Busy(Busy::Recording));
        shows.notifications.kept();
        shows.notifications.copied();

        let messages = shows.messages(5);

        let written = desktop_entry_path(Path::new("/data"));
        assert_eq!(
            written.file_name(),
            Some(OsStr::new("copper-dictate.desktop"))
        );
        for message in &messages {
            assert_eq!(
                message.hints().get("desktop-entry"),
                Some(&Variant::from("copper-dictate")),
                "{message:?}"
            );
        }
    }

    #[test]
    fn a_notification_that_offers_the_retry_does_not_expire_and_is_resident() {
        let shows = Shows::new();
        shows.server_failed();
        shows.notifications.not_copied("no seat", true);
        shows.notifications.kept();

        let messages = shows.messages(3);

        for message in &messages {
            assert!(message.retry, "{message:?}");
            assert_eq!(message.expire_timeout(), 0, "{message:?}");
            assert_eq!(
                message.hints(),
                HashMap::from([
                    ("desktop-entry", Variant::from("copper-dictate")),
                    ("resident", Variant::from(true)),
                ]),
                "{message:?}"
            );
        }
    }

    #[test]
    fn a_notification_without_the_retry_expires_as_the_desktop_decides() {
        let shows = Shows::new();
        shows.notifications.refused(&Refusal::Busy(Busy::Recording));
        shows.notifications.failed(&Failure::NoAudio);
        shows.notifications.failed(&Failure::FinalServer {
            failure: ServerFailure::NoAnswer { seconds: 32 },
            kept: Err("no room".to_owned()),
        });
        shows.notifications.unreadable("permission denied");
        shows.notifications.copied();
        shows.notifications.not_copied("no seat", false);
        shows.notifications.blank();

        let messages = shows.messages(7);

        for message in &messages {
            assert!(!message.retry, "{message:?}");
            assert_eq!(message.expire_timeout(), -1, "{message:?}");
            assert_eq!(
                message.hints(),
                HashMap::from([("desktop-entry", Variant::from("copper-dictate"))]),
                "{message:?}"
            );
        }
    }

    #[test]
    fn no_other_action_or_notification_asks_for_a_retry() {
        let shows = Shows::new();
        shows.server_failed();
        wait_until(|| shows.shown.offers_retry(101));

        assert!(
            retries_after(&shows.shown, 7, "retry").try_recv().is_err(),
            "another application's action"
        );
        assert!(
            retries_after(&shows.shown, 101, "default")
                .try_recv()
                .is_err()
        );

        shows.notifications.failed(&Failure::NoAudio);
        shows.settled();
        assert!(
            retries_after(&shows.shown, 102, RETRY).try_recv().is_err(),
            "a notification without the action"
        );
    }

    #[test]
    fn a_retry_closes_the_notification_that_offered_it() {
        let shows = Shows::new();
        shows.server_failed();

        shows.notifications.retrying();

        let calls = shows.calls(2);
        assert_eq!(calls[1], Call::Close(101));
        assert!(
            retries_after(&shows.shown, 101, RETRY).try_recv().is_err(),
            "its action asks for nothing any more"
        );
    }

    #[test]
    fn the_next_failure_of_the_final_server_closes_the_notification_that_offered_the_retry() {
        let shows = Shows::new();
        shows.server_failed();
        shows.server_failed();

        let calls = shows.calls(3);

        assert!(matches!(&calls[0], Call::Show(message) if message.retry));
        assert_eq!(calls[1], Call::Close(101));
        assert!(matches!(&calls[2], Call::Show(message) if message.retry));
        wait_until(|| shows.shown.offers_retry(102));
    }

    #[test]
    fn a_notification_without_the_retry_closes_none() {
        let shows = Shows::new();
        shows.server_failed();

        shows.notifications.failed(&Failure::NoAudio);
        shows
            .notifications
            .refused(&Refusal::Busy(Busy::Transcribing));
        shows.settled();

        assert!(
            !shows
                .desktop
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| matches!(call, Call::Close(_))),
            "nothing closed"
        );
        assert!(shows.shown.offers_retry(101));
    }

    #[test]
    fn a_retry_with_no_notification_offering_it_closes_none() {
        let shows = Shows::new();

        shows.notifications.retrying();
        shows.settled();

        assert_eq!(shows.calls(1).len(), 1, "only the marker was shown");
    }

    #[test]
    fn the_server_is_named_by_host_and_port_with_the_schemes_port_when_none_is_given() {
        let name = |endpoint: &str| server_name(&endpoint.parse().unwrap());

        assert_eq!(
            name("http://whisper.lan:8000/v1/audio/transcriptions"),
            "whisper.lan:8000"
        );
        assert_eq!(
            name("https://whisper.example/v1/audio/transcriptions"),
            "whisper.example:443"
        );
        assert_eq!(name("http://10.0.0.5/v1"), "10.0.0.5:80");
    }
}
