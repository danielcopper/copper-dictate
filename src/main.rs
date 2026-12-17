mod audio;
mod config;
#[cfg(feature = "desktop")]
mod daemon;
mod dictation;
mod gateway;
mod log;
#[cfg(feature = "desktop")]
mod platform;
mod servers;
#[cfg(feature = "desktop")]
mod session;
#[cfg(test)]
mod test_support;
mod text;
mod xdg;

use std::ffi::OsString;
#[cfg(feature = "desktop")]
use std::io;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use std::thread;

use clap::{Parser, Subcommand};

#[cfg(feature = "desktop")]
use crate::audio::kept::{self, KeptFile};
#[cfg(feature = "desktop")]
use crate::audio::microphone::Microphone;
use crate::audio::speech::EarshotDetector;
use crate::config::{FinalServerConfig, LiveServerConfig, LiveServerKind};
#[cfg(feature = "desktop")]
use crate::daemon::config::Config;
#[cfg(feature = "desktop")]
use crate::daemon::protocol::{self, Request};
#[cfg(feature = "desktop")]
use crate::dictation::Correction;
use crate::dictation::{BoxError, FinalServer, LiveServer, SpeechDetector};
use crate::gateway::config::GatewayConfig;
use crate::gateway::dictate::{DictateEndpoint, ModelCorrection};
use crate::gateway::{Gateway, GatewayLiveServer};
#[cfg(feature = "desktop")]
use crate::platform::SystemPrograms;
use crate::servers::correction::HttpCorrection;
use crate::servers::final_server::{HttpFinalServer, VocabularyPrompt};
use crate::servers::live_server::WindowedLiveServer;
#[cfg(feature = "desktop")]
use crate::session::{
    AudioSource, Copying, Insertion, KeptRecording, Notifier, Overlay, Parts, Session,
};
use crate::xdg::Env;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the daemon that records from the default microphone and inserts the dictation's text at the cursor
    /// on KDE Plasma (Wayland)
    #[cfg(feature = "desktop")]
    Daemon,
    /// Start a recording, or stop the running one and print its final text
    #[cfg(feature = "desktop")]
    Toggle {
        /// Do not print the final text; errors and warnings still go to stderr
        #[arg(long)]
        no_print: bool,
    },
    /// Discard the running dictation: its recording, or the final text its transcription returns
    #[cfg(feature = "desktop")]
    Cancel,
    /// Send the kept recording of the last dictation the final server failed to it again, insert the final text
    /// and print it
    #[cfg(feature = "desktop")]
    Retry {
        /// Do not print the final text; errors and warnings still go to stderr
        #[arg(long)]
        no_print: bool,
    },
    /// Set up the shortcuts on KDE Plasma and the start of the daemon with the desktop session: write the desktop
    /// entry and the systemd user unit, both naming this binary, enable and restart the unit, rebuild KDE's
    /// application database, and check that the daemon runs
    #[cfg(feature = "desktop")]
    InstallDesktop,
    /// Show the overlay of a running dictation on KDE Plasma (Wayland), as the events on standard input
    /// ask; the daemon starts it and writes them
    #[cfg(feature = "desktop")]
    Overlay,
    /// Serve the final text over OpenAI's realtime transcription WebSocket, and the correction over
    /// an OpenAI-compatible chat completions endpoint, to other clients, such as Dictate on Android,
    /// with the settings in gateway.toml
    Gateway {
        /// The configuration file to read instead of gateway.toml in copper-dictate's configuration
        /// directory
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = |name: &str| -> Option<OsString> { std::env::var_os(name) };
    let succeeded = match cli.command {
        #[cfg(feature = "desktop")]
        Command::Daemon => match run_daemon(&env) {
            Ok(()) => true,
            Err(error) => {
                log::eprint(error);
                false
            }
        },
        #[cfg(feature = "desktop")]
        Command::Toggle { no_print } => send(&env, &Request::Toggle, !no_print),
        #[cfg(feature = "desktop")]
        Command::Cancel => send(&env, &Request::Cancel, true),
        #[cfg(feature = "desktop")]
        Command::Retry { no_print } => send(&env, &Request::Retry, !no_print),
        #[cfg(feature = "desktop")]
        Command::InstallDesktop => match std::env::current_exe() {
            Ok(binary) => platform::install_desktop(
                &env,
                &binary,
                &SystemPrograms,
                &|| {
                    protocol::socket_path(&env)
                        .ok()
                        .filter(|socket| protocol::listens(socket))
                },
                &mut io::stderr().lock(),
            ),
            Err(error) => {
                log::eprint(format_args!("cannot find this binary's path: {error}"));
                false
            }
        },
        #[cfg(feature = "desktop")]
        Command::Overlay => platform::run_overlay(&env),
        Command::Gateway { config } => match run_gateway(&env, config) {
            Ok(()) => true,
            Err(error) => {
                log::eprint(error);
                false
            }
        },
    };
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(feature = "desktop")]
fn send(env: Env<'_>, request: &Request, print_text: bool) -> bool {
    let mut stdout = io::stdout().lock();
    let mut sink = io::sink();
    let out: &mut dyn io::Write = if print_text { &mut stdout } else { &mut sink };
    match protocol::socket_path(env) {
        Ok(socket) => daemon::client::run(&socket, request, out, &mut io::stderr().lock()),
        Err(error) => {
            log::eprint(error);
            false
        }
    }
}

#[cfg(feature = "desktop")]
fn run_daemon(env: Env<'_>) -> Result<(), BoxError> {
    let config = daemon::config::load(&daemon::config::path(env)?, env)?;
    let socket = protocol::socket_path(env)?;
    let listener = daemon::bind(&socket)?;
    let (insertion, copying) = platform::insertion(env, &config.insertion);
    let (notifier, retries) = platform::notifications(
        &config.notifications,
        config.final_server.as_ref().map(|server| &server.endpoint),
    );
    let overlay = platform::overlay(env, std::env::current_exe());
    let session = session(
        config,
        Box::new(Microphone),
        insertion,
        copying,
        Box::new(KeptFile::new(kept::path(env))),
        notifier,
        overlay,
    );
    thread::spawn({
        let session = Arc::clone(&session);
        move || daemon::serve_retries(&retries, &session, &mut io::stderr())
    });
    log::eprint(format_args!("listening at {}", socket.display()));
    daemon::serve(&listener, &session);
    Ok(())
}

fn run_gateway(env: Env<'_>, config: Option<PathBuf>) -> Result<(), BoxError> {
    let path = match config {
        Some(path) => path,
        None => gateway::config::path(env)?,
    };
    let GatewayConfig {
        listen,
        key,
        final_server: final_server_config,
        live_server: live_server_config,
        correction,
        terms,
        replacements,
        max_recording,
    } = gateway::config::load(&path)?;
    gateway::exit_on_sigterm().map_err(|error| format!("cannot handle SIGTERM: {error}"))?;
    let listener =
        TcpListener::bind(listen).map_err(|error| format!("cannot listen at {listen}: {error}"))?;
    let gateway = Gateway::new(
        key,
        final_server(final_server_config, &terms),
        live_server_config.map(|config| GatewayLiveServer {
            interval: config.interval,
            server: live_server(config, WindowedLiveServer::unlogged),
        }),
        Box::new(EarshotDetector),
        max_recording,
        DictateEndpoint::new(
            correction.map(|correction| ModelCorrection {
                model: correction.model.clone(),
                correction: Box::new(HttpCorrection::unlogged(correction, terms.clone())),
            }),
            replacements,
        ),
    );
    log::eprint(format_args!("listening at {}", listener.local_addr()?));
    gateway.serve(&listener);
    Ok(())
}

fn final_server(config: FinalServerConfig, terms: &[String]) -> Box<dyn FinalServer> {
    let vocabulary_prompt = VocabularyPrompt::new(terms);
    if let Some(note) = vocabulary_prompt.left_out_note() {
        log::eprint(format_args!("{note}"));
    }
    Box::new(HttpFinalServer::new(config, vocabulary_prompt))
}

fn live_server(
    config: LiveServerConfig,
    windowed: fn(LiveServerConfig, Box<dyn SpeechDetector>) -> WindowedLiveServer,
) -> Box<dyn LiveServer> {
    match config.kind {
        LiveServerKind::Transcription => Box::new(windowed(config, Box::new(EarshotDetector))),
    }
}

#[cfg(feature = "desktop")]
fn session(
    config: Config,
    audio: Box<dyn AudioSource>,
    insertion: Box<dyn Insertion>,
    copying: Box<dyn Copying>,
    kept: Box<dyn KeptRecording>,
    notifier: Box<dyn Notifier>,
    overlay: Box<dyn Overlay>,
) -> Arc<Session> {
    let session = Session::new(
        Parts {
            audio,
            speech_detector: Box::new(EarshotDetector),
            final_server: config
                .final_server
                .map(|server| final_server(server, &config.terms)),
            live_server: config
                .live_server
                .map(|config| live_server(config, WindowedLiveServer::new)),
            correction: config.correction.map(|correction| {
                Box::new(HttpCorrection::new(correction, config.terms.clone()))
                    as Box<dyn Correction>
            }),
            insertion,
            copying,
            kept,
            notifier,
            overlay,
        },
        config.replacements,
        config.max_recording,
    );
    if let Err(reason) = session.offer_kept_recording() {
        log::eprint(format_args!("no retry offered at start: {reason}"));
    }
    session
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::CommandFactory;

    use super::Cli;
    use crate::test_support::source_files;

    const ROLES: [&str; 5] = ["audio", "daemon", "gateway", "platform", "servers"];
    const AT_THE_TOP: [&str; 8] = [
        "config.rs",
        "dictation.rs",
        "log.rs",
        "main.rs",
        "session.rs",
        "test_support.rs",
        "text.rs",
        "xdg.rs",
    ];

    #[test]
    fn only_the_core_the_shared_modules_and_the_roles_sit_at_the_top() {
        let misplaced: Vec<String> = source_files()
            .into_keys()
            .filter(|name| !name.contains('/'))
            .filter(|name| {
                !AT_THE_TOP.contains(&name.as_str())
                    && !ROLES.iter().any(|role| *name == format!("{role}.rs"))
            })
            .collect();

        assert!(misplaced.is_empty(), "{misplaced:?}");
    }

    #[test]
    fn every_directory_is_a_role() {
        let unknown: BTreeSet<String> = source_files()
            .into_keys()
            .filter_map(|name| Some(name.split_once('/')?.0.to_owned()))
            .filter(|directory| !ROLES.contains(&directory.as_str()))
            .collect();

        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn a_directorys_module_is_the_file_beside_it() {
        let files = source_files();
        let misplaced: Vec<&String> = files
            .keys()
            .filter(|name| {
                name.rsplit_once('/').is_some_and(|(directory, file)| {
                    file == "mod.rs" || !files.contains_key(&format!("{directory}.rs"))
                })
            })
            .collect();

        assert!(misplaced.is_empty(), "{misplaced:?}");
    }

    #[test]
    fn only_a_build_with_the_desktop_feature_has_the_desktop_subcommands() {
        let subcommands: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|subcommand| subcommand.get_name().to_owned())
            .collect();

        let expected: &[&str] = if cfg!(feature = "desktop") {
            &[
                "daemon",
                "toggle",
                "cancel",
                "retry",
                "install-desktop",
                "overlay",
                "gateway",
            ]
        } else {
            &["gateway"]
        };
        assert_eq!(subcommands, expected);
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}

#[cfg(feature = "desktop")]
#[cfg(test)]
mod daemon_tests {
    use std::time::Duration;

    use std::fs;
    use std::io;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::Receiver;
    use std::thread;

    use super::session;
    use crate::audio::kept::KeptFile;
    use crate::config::CorrectionConfig;
    use crate::daemon::config::{self, Config, InsertionConfig, NotificationConfig};
    use crate::daemon::overlay::OverlayProcess;
    use crate::daemon::protocol::Request;
    use crate::daemon::{self, client};
    use crate::dictation::{SPEECH_MARGIN, ServerFailure};
    use crate::platform;
    use crate::session::{Failure, FinalText, NoText, Outcome, OverlayEvent, RetryBy, Session};
    use crate::test_support::{
        DETECTION_SLACK, FakeHttpServer, FakeInsertion, FakeKeptRecording, FakeMicrophone,
        FakeNotifier, FakeOverlay, HttpAnswer, Notice, TempDir, Watched, decode,
        final_server_config, live_server_config, quiet_noise, speech_clip, wait_until,
    };
    use crate::text::Replacement;

    fn with_fakes(config: Config, microphone: FakeMicrophone) -> Arc<Session> {
        session(
            config,
            Box::new(microphone),
            Box::new(FakeInsertion::default()),
            Box::new(FakeInsertion::default()),
            Box::new(FakeKeptRecording::default()),
            Box::new(FakeNotifier::default()),
            Box::new(FakeOverlay::default()),
        )
    }

    fn daemon_session(url: &str, state: &TempDir) -> (Watched, Receiver<&'static str>) {
        let (microphone, events) = FakeMicrophone::new(speech_clip());
        let watched = Watched::build(|insertion, copying, notifier| {
            session(
                config(url, Duration::from_secs(3600)),
                Box::new(microphone),
                insertion,
                copying,
                Box::new(KeptFile::new(Some(kept_file(state)))),
                notifier,
                Box::new(FakeOverlay::default()),
            )
        });
        (watched, events)
    }

    fn kept_file(state: &TempDir) -> PathBuf {
        state.path().join("copper-dictate/failed-recording.wav")
    }

    fn files_in(state: &TempDir) -> Vec<PathBuf> {
        fn collect(dir: &std::path::Path, files: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, files);
                } else {
                    files.push(path);
                }
            }
        }
        let mut files = Vec::new();
        collect(state.path(), &mut files);
        files
    }

    fn unreachable_url() -> String {
        let unused = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        format!("http://{unused}/v1/audio/transcriptions")
    }

    fn final_server_failed(failure: &Notice) -> Option<&ServerFailure> {
        match failure {
            Notice::Failed(Failure::FinalServer { failure, .. }) => Some(failure),
            Notice::Refused(_)
            | Notice::Failed(_)
            | Notice::Retrying
            | Notice::Unreadable(_)
            | Notice::Copied
            | Notice::NotCopied { .. }
            | Notice::Blank
            | Notice::Kept
            | Notice::Uncorrected(_)
            | Notice::Incomplete(_)
            | Notice::NotPasted { .. } => None,
        }
    }

    #[test]
    fn with_the_final_server_unreachable_nothing_is_inserted_and_the_notification_has_the_reason() {
        let state = TempDir::new();
        let (daemon, _events) = daemon_session(&unreachable_url(), &state);

        assert!(matches!(
            daemon.dictate(),
            Outcome::Done(Err(NoText::Failed(Failure::FinalServer {
                failure: ServerFailure::Unreachable(_),
                kept: Ok(()),
            })))
        ));

        assert_eq!(daemon.inserted(), Vec::<String>::new());
        let notices = daemon.notices();
        assert_eq!(notices.len(), 1);
        let Some(ServerFailure::Unreachable(reason)) = final_server_failed(&notices[0]) else {
            panic!("{notices:?}");
        };
        assert_ne!(reason, "");
        assert!(kept_file(&state).exists(), "the recording is kept");
    }

    #[test]
    fn with_an_http_error_nothing_is_inserted_and_the_notification_has_the_status() {
        let fake = FakeHttpServer::start(vec![(503, "overloaded".to_owned())]);
        let state = TempDir::new();
        let (daemon, _events) = daemon_session(&fake.url, &state);

        daemon.dictate();

        assert_eq!(daemon.inserted(), Vec::<String>::new());
        assert_eq!(
            daemon
                .notices()
                .iter()
                .map(final_server_failed)
                .collect::<Vec<_>>(),
            [Some(&ServerFailure::Status {
                status: 503,
                answer: "overloaded".to_owned()
            })]
        );
        assert!(kept_file(&state).exists(), "the recording is kept");
    }

    fn missing_overlay() -> Command {
        Command::new("/nonexistent/copper-dictate-overlay")
    }

    fn overlay_that_exits() -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 1");
        command
    }

    #[test]
    fn with_no_overlay_running_a_dictation_still_inserts_its_final_text() {
        for overlay in [missing_overlay as fn() -> Command, overlay_that_exits] {
            let fake = FakeHttpServer::start(vec![(200, r#"{"text":"fine"}"#.to_owned())]);
            let (microphone, _events) = FakeMicrophone::new(speech_clip());
            let insertion = FakeInsertion::default();
            let session = session(
                config(&fake.url, Duration::from_secs(3600)),
                Box::new(microphone),
                Box::new(insertion.clone()),
                Box::new(FakeInsertion::default()),
                Box::new(FakeKeptRecording::default()),
                Box::new(FakeNotifier::default()),
                Box::new(OverlayProcess::start(overlay)),
            );

            session.toggle();
            assert!(matches!(session.toggle(), Outcome::Done(Ok(_))));

            assert_eq!(*insertion.inserted.lock().unwrap(), ["fine"]);
        }
    }

    const LIVE_INTERVAL: Duration = Duration::from_millis(20);

    fn corrected_session(
        final_url: &str,
        correction: CorrectionConfig,
    ) -> (Watched, Receiver<&'static str>) {
        let (microphone, events) = FakeMicrophone::new(speech_clip());
        let mut config = config(final_url, Duration::from_secs(3600));
        config.correction = Some(correction);
        config.terms = vec!["Claude Code".to_owned(), "copper-dictate".to_owned()];
        let watched = Watched::build(|insertion, copying, notifier| {
            session(
                config,
                Box::new(microphone),
                insertion,
                copying,
                Box::new(FakeKeptRecording::default()),
                notifier,
                Box::new(FakeOverlay::default()),
            )
        });
        (watched, events)
    }

    fn correction_config(url: &str, timeout: Duration) -> CorrectionConfig {
        CorrectionConfig {
            endpoint: url.parse().unwrap(),
            model: "claude-haiku".to_owned(),
            api_key: None,
            timeout,
        }
    }

    #[test]
    fn with_a_correction_the_daemon_inserts_the_corrected_final_text_and_sends_the_term_list() {
        let final_server =
            FakeHttpServer::start(vec![(200, r#"{"text":"ich nutze cloud code"}"#.to_owned())]);
        let correction = FakeHttpServer::start(vec![(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"\"cloud code\" holds no cue.\n<text>Ich nutze Claude Code.</text>"},"finish_reason":"stop"}]}"#
                .to_owned(),
        )]);
        let (daemon, _events) = corrected_session(
            &final_server.url,
            correction_config(&correction.url, Duration::from_secs(3)),
        );

        daemon.dictate();

        assert_eq!(daemon.inserted(), ["Ich nutze Claude Code."]);
        let request: serde_json::Value =
            serde_json::from_slice(&correction.requests.recv().unwrap().body).unwrap();
        assert_eq!(
            request["messages"][1]["content"],
            "Term list: Claude Code, copper-dictate\n\nText:\nich nutze cloud code"
        );
    }

    #[test]
    fn when_the_correction_does_not_answer_within_its_time_limit_the_uncorrected_final_text_is_inserted()
     {
        let final_server = FakeHttpServer::start(vec![(200, r#"{"text":"as heard"}"#.to_owned())]);
        let silent = FakeHttpServer::answering(vec![HttpAnswer {
            before_headers: Duration::from_secs(30),
            ..HttpAnswer::default()
        }]);
        let (daemon, _events) = corrected_session(
            &final_server.url,
            correction_config(&silent.url, Duration::from_millis(200)),
        );

        daemon.dictate();

        assert_eq!(daemon.inserted(), ["as heard"]);
        assert_eq!(
            daemon.notices(),
            [Notice::Uncorrected(
                "the correction server did not answer within 200 ms".to_owned()
            )]
        );
    }

    #[test]
    fn when_the_correction_fails_the_uncorrected_final_text_is_inserted() {
        let final_server = FakeHttpServer::start(vec![(200, r#"{"text":"as heard"}"#.to_owned())]);
        let (daemon, _events) = corrected_session(
            &final_server.url,
            correction_config(&unreachable_url(), Duration::from_secs(3)),
        );

        daemon.dictate();

        assert_eq!(daemon.inserted(), ["as heard"]);
        assert!(
            matches!(
                daemon.notices().as_slice(),
                [Notice::Uncorrected(reason)] if reason.starts_with("the correction server cannot be reached: ")
            ),
            "{:?}",
            daemon.notices()
        );
    }

    #[test]
    fn with_only_a_live_server_the_daemon_inserts_the_live_text_at_stop() {
        let live_server = FakeHttpServer::start(vec![
            (
                200,
                r#"{"text":"live","words":[{"word":"live","start":0.1,"end":0.4}]}"#.to_owned(),
            );
            10
        ]);
        let mut config = config(&unreachable_url(), Duration::from_secs(3600));
        config.final_server = None;
        config.live_server = Some(live_server_config(&live_server.url, None, LIVE_INTERVAL));
        let (session, insertion, overlay, _events) = overlaid_session(config);

        session.toggle();
        wait_until(|| states(&overlay).len() > 1);
        assert_eq!(
            session.toggle(),
            Outcome::Done(Ok(FinalText {
                text: "live".to_owned(),
                glitches: 0,
                uncorrected: None,
                incomplete: None,
            }))
        );

        assert_eq!(*insertion.inserted.lock().unwrap(), ["live"]);
    }

    /// A session of the daemon whose final texts and overlay events the test sees.
    fn overlaid_session(
        config: Config,
    ) -> (
        Arc<Session>,
        FakeInsertion,
        FakeOverlay,
        Receiver<&'static str>,
    ) {
        let (microphone, events) = FakeMicrophone::new(speech_clip());
        let insertion = FakeInsertion::default();
        let overlay = FakeOverlay::default();
        let session = session(
            config,
            Box::new(microphone),
            Box::new(insertion.clone()),
            Box::new(FakeInsertion::default()),
            Box::new(FakeKeptRecording::default()),
            Box::new(FakeNotifier::default()),
            Box::new(overlay.clone()),
        );
        (session, insertion, overlay, events)
    }

    fn states(overlay: &FakeOverlay) -> Vec<OverlayEvent> {
        overlay
            .events()
            .into_iter()
            .filter(|event| !matches!(event, OverlayEvent::Level { .. }))
            .collect()
    }

    #[test]
    fn with_the_live_preview_on_the_overlay_shows_the_live_servers_text_before_the_final_text() {
        let final_server = FakeHttpServer::start(vec![(200, r#"{"text":"final"}"#.to_owned())]);
        let live_server = FakeHttpServer::start(vec![(
            200,
            r#"{"text":"live","words":[{"word":"live","start":0.1,"end":0.4}]}"#.to_owned(),
        )]);
        let mut config = config(&final_server.url, Duration::from_secs(3600));
        config.live_server = Some(live_server_config(&live_server.url, None, LIVE_INTERVAL));
        let (session, insertion, overlay, _events) = overlaid_session(config);

        session.toggle();
        wait_until(|| states(&overlay).len() > 1);
        assert_eq!(
            session.toggle(),
            Outcome::Done(Ok(FinalText {
                text: "final".to_owned(),
                glitches: 0,
                uncorrected: None,
                incomplete: None,
            }))
        );

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::LiveText {
                    agreed: String::new(),
                    tentative: "live".to_owned()
                },
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
        assert_eq!(*insertion.inserted.lock().unwrap(), ["final"]);
        assert_eq!(
            live_server.requests.recv().unwrap().path,
            "/v1/audio/transcriptions"
        );
    }

    #[test]
    fn with_the_live_server_unreachable_the_dictation_inserts_its_final_text_and_the_overlay_shows_only_the_recording_state()
     {
        let final_server = FakeHttpServer::start(vec![(200, r#"{"text":"final"}"#.to_owned())]);
        let live_server = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_url = format!(
            "http://{}/v1/audio/transcriptions",
            live_server.local_addr().unwrap()
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        thread::spawn(move || {
            for connection in live_server.incoming() {
                counted.fetch_add(1, Ordering::SeqCst);
                drop(connection);
            }
        });
        let mut config = config(&final_server.url, Duration::from_secs(3600));
        config.live_server = Some(live_server_config(&live_url, None, LIVE_INTERVAL));
        let (session, insertion, overlay, _events) = overlaid_session(config);

        session.toggle();
        thread::sleep(Duration::from_millis(300));
        session.toggle();

        assert!(
            attempts.load(Ordering::SeqCst) > 0,
            "the live client tried the live server"
        );
        assert_eq!(*insertion.inserted.lock().unwrap(), ["final"]);
        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn with_the_live_preview_turned_off_no_connection_to_the_live_server_is_opened() {
        let final_server = FakeHttpServer::start(vec![(200, r#"{"text":"final"}"#.to_owned())]);
        let live_server = TcpListener::bind("127.0.0.1:0").unwrap();
        live_server.set_nonblocking(true).unwrap();
        let dir = TempDir::new();
        let config_path = dir.path().join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[final]\nendpoint = {:?}\nmodel = \"whisper-large-v3\"\n\n\
                 [live]\nenabled = false\nkind = \"transcription\"\n\
                 endpoint = \"http://{}/v1/audio/transcriptions\"\nmodel = \"parakeet\"\n\
                 interval_ms = 20\n",
                final_server.url,
                live_server.local_addr().unwrap()
            ),
        )
        .unwrap();
        let config = config::load(&config_path, &|_: &str| None).unwrap();
        let (session, insertion, overlay, _events) = overlaid_session(config);

        session.toggle();
        thread::sleep(Duration::from_millis(300));
        session.toggle();

        assert_eq!(*insertion.inserted.lock().unwrap(), ["final"]);
        assert_eq!(
            live_server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "nothing connected to the live server"
        );
        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn a_successful_dictation_leaves_no_audio_file_behind() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"fine"}"#.to_owned())]);
        let state = TempDir::new();
        let (daemon, _events) = daemon_session(&fake.url, &state);

        daemon.dictate();

        assert_eq!(daemon.inserted(), ["fine"]);
        assert_eq!(files_in(&state), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_kept_recording_outlives_a_restart_and_a_retry_after_it_inserts_its_text_and_deletes_it() {
        let fake = FakeHttpServer::start(vec![
            (503, "down".to_owned()),
            (200, r#"{"text":"after the restart"}"#.to_owned()),
        ]);
        let state = TempDir::new();
        let (before, _before_events) = daemon_session(&fake.url, &state);
        before.dictate();
        let sent = decode(
            &fake
                .requests
                .recv()
                .unwrap()
                .multipart()
                .pop()
                .unwrap()
                .data,
        );
        drop(before);

        let (after, _after_events) = daemon_session(&fake.url, &state);
        assert_eq!(
            after.notices(),
            [Notice::Kept],
            "the daemon offers the retry"
        );
        assert_eq!(
            after.session.retry(RetryBy::Command),
            Outcome::Done(Ok(FinalText {
                text: "after the restart".to_owned(),
                glitches: 0,
                uncorrected: None,
                incomplete: None,
            }))
        );

        let resent = decode(
            &fake
                .requests
                .recv()
                .unwrap()
                .multipart()
                .pop()
                .unwrap()
                .data,
        );
        assert!(resent == sent, "the same audio is sent again");
        assert_eq!(after.inserted(), ["after the restart"]);
        assert_eq!(files_in(&state), Vec::<PathBuf>::new());
    }

    #[test]
    fn with_the_notifications_turned_off_retry_still_inserts_and_prints_the_final_text() {
        let fake = FakeHttpServer::start(vec![
            (503, "down".to_owned()),
            (200, r#"{"text":"retried"}"#.to_owned()),
        ]);
        let state = TempDir::new();
        let runtime = TempDir::new();
        let mut config = config(&fake.url, Duration::from_secs(3600));
        config.notifications = NotificationConfig { enabled: false };
        let (notifications, _retries) = platform::notifications(
            &config.notifications,
            config.final_server.as_ref().map(|server| &server.endpoint),
        );
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let (microphone, _events) = FakeMicrophone::new(speech_clip());
        let session = session(
            config,
            Box::new(microphone),
            Box::new(insertion.clone()),
            Box::new(insertion),
            Box::new(KeptFile::new(Some(kept_file(&state)))),
            notifications,
            Box::new(FakeOverlay::default()),
        );
        let socket = runtime.path().join("daemon.sock");
        let listener = daemon::bind(&socket).unwrap();
        thread::spawn({
            let session = Arc::clone(&session);
            move || daemon::serve(&listener, &session)
        });
        session.toggle();
        session.toggle();

        let mut out = Vec::new();
        let succeeded = client::run(&socket, &Request::Retry, &mut out, &mut Vec::new());

        assert!(succeeded);
        assert_eq!(out, b"retried\n");
        assert_eq!(*inserted.lock().unwrap(), ["retried"]);
    }

    #[test]
    fn the_daemons_session_stops_at_the_configured_limit_and_sends_to_the_configured_endpoint() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"at the limit"}"#.to_owned())]);
        let (microphone, events) = FakeMicrophone::new(speech_clip());
        let config = config(&fake.url, Duration::from_millis(300));
        let session = with_fakes(config, microphone);

        assert_eq!(session.toggle(), Outcome::Started);
        assert_eq!(events.recv_timeout(Duration::from_secs(10)), Ok("start"));
        assert_eq!(events.recv_timeout(Duration::from_secs(10)), Ok("stop"));
        wait_until(|| session.waits_at_the_limit());
        session.toggle();

        let request = fake.requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(request.path, "/v1/audio/transcriptions");
    }

    fn config(url: &str, max_recording: Duration) -> Config {
        Config {
            final_server: Some(final_server_config(url, None)),
            live_server: None,
            correction: None,
            terms: Vec::new(),
            replacements: Vec::new(),
            max_recording,
            insertion: InsertionConfig {
                restore_timeout: Duration::from_secs(1),
                piece_max_chars: 800,
            },
            notifications: NotificationConfig { enabled: true },
        }
    }

    #[test]
    fn the_daemons_session_sends_the_speech_without_the_silence_around_it() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"trimmed"}"#.to_owned())]);
        let clip = speech_clip();
        let silence = quiet_noise(5);
        let (microphone, _events) =
            FakeMicrophone::new([silence.clone(), clip.clone(), silence].concat());
        let session = with_fakes(config(&fake.url, Duration::from_secs(3600)), microphone);

        session.toggle();
        assert!(matches!(session.toggle(), Outcome::Done(Ok(_))));

        let request = fake.requests.recv_timeout(Duration::from_secs(10)).unwrap();
        let sent = decode(&request.multipart().pop().unwrap().data).samples;
        assert!(
            (clip.len()..=clip.len() + 2 * (SPEECH_MARGIN + DETECTION_SLACK)).contains(&sent.len()),
            "{} samples sent for a clip of {}",
            sent.len(),
            clip.len()
        );
        assert!(
            sent.windows(clip.len()).any(|window| window == clip),
            "the clip is sent whole"
        );
    }

    #[test]
    fn the_daemons_session_applies_the_configured_replacements_to_the_final_text() {
        let fake = FakeHttpServer::start(vec![(
            200,
            r#"{"text":"Ich nutze Cloud Code."}"#.to_owned(),
        )]);
        let (microphone, _events) = FakeMicrophone::new(speech_clip());
        let mut config = config(&fake.url, Duration::from_secs(3600));
        config.replacements = vec![Replacement::new("Cloud Code", "Claude Code").unwrap()];
        let session = with_fakes(config, microphone);

        session.toggle();

        assert_eq!(
            session.toggle(),
            Outcome::Done(Ok(FinalText {
                text: "Ich nutze Claude Code.".to_owned(),
                glitches: 0,
                uncorrected: None,
                incomplete: None,
            }))
        );
    }

    #[test]
    fn the_daemons_session_sends_nothing_for_a_recording_without_speech() {
        let fake = FakeHttpServer::start(Vec::new());
        let (microphone, _events) = FakeMicrophone::new(quiet_noise(5));
        let session = with_fakes(config(&fake.url, Duration::from_secs(3600)), microphone);

        session.toggle();

        assert_eq!(session.toggle(), Outcome::Done(Err(NoText::NoSpeech)));
    }
}
