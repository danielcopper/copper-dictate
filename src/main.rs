mod audio;
mod config;
mod daemon;
mod log;
mod platform;
mod servers;
mod session;
#[cfg(test)]
mod test_support;
mod xdg;

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};

use crate::audio::microphone::Microphone;
use crate::audio::speech::EarshotDetector;
use crate::config::Config;
use crate::daemon::protocol::{self, Request};
use crate::platform::SystemPrograms;
use crate::servers::final_server::HttpFinalServer;
use crate::session::{AudioSource, BoxError, Insertion, Session};
use crate::xdg::Env;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the daemon that records from the default microphone and inserts the final server's text at the cursor
    /// on KDE Plasma (Wayland)
    Daemon,
    /// Start a recording, or stop the running one and print its final text
    Toggle {
        /// Do not print the final text; errors and warnings still go to stderr
        #[arg(long)]
        no_print: bool,
    },
    /// Discard the running dictation: its recording, or the final text its transcription returns
    Cancel,
    /// Set up the shortcuts on KDE Plasma and the start of the daemon with the desktop session: write the desktop
    /// entry and the systemd user unit, both naming this binary, enable and restart the unit, rebuild KDE's
    /// application database, and check that the daemon runs
    InstallDesktop,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = |name: &str| -> Option<OsString> { std::env::var_os(name) };
    let succeeded = match cli.command {
        Command::Daemon => match run_daemon(&env) {
            Ok(()) => true,
            Err(error) => {
                log::eprint(error);
                false
            }
        },
        Command::Toggle { no_print } => send(&env, &Request::Toggle, !no_print),
        Command::Cancel => send(&env, &Request::Cancel, true),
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
    };
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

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

fn run_daemon(env: Env<'_>) -> Result<(), BoxError> {
    let config = config::load(&config::path(env)?, env)?;
    let socket = protocol::socket_path(env)?;
    let listener = daemon::bind(&socket)?;
    let insertion = platform::insertion(env, &config.insertion);
    let session = session(config, Box::new(Microphone), insertion);
    log::eprint(format_args!("listening at {}", socket.display()));
    daemon::serve(&listener, &session);
    Ok(())
}

fn session(
    config: Config,
    audio: Box<dyn AudioSource>,
    insertion: Box<dyn Insertion>,
) -> Arc<Session> {
    Session::new(
        audio,
        Box::new(EarshotDetector),
        Box::new(HttpFinalServer::new(config.final_server)),
        config.replacements,
        insertion,
        config.max_recording,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use clap::CommandFactory;

    use super::{Cli, session};
    use crate::config::{Config, InsertionConfig};
    use crate::session::{NoText, Outcome, Replacement, SPEECH_MARGIN, Transcript};
    use crate::test_support::{
        DETECTION_SLACK, FakeHttpServer, FakeInsertion, FakeMicrophone, decode,
        final_server_config, quiet_noise, source_files, speech_clip, wait_until,
    };

    const ROLES: [&str; 4] = ["audio", "daemon", "platform", "servers"];
    const AT_THE_TOP: [&str; 6] = [
        "config.rs",
        "log.rs",
        "main.rs",
        "session.rs",
        "test_support.rs",
        "xdg.rs",
    ];

    #[test]
    fn the_daemons_session_stops_at_the_configured_limit_and_sends_to_the_configured_endpoint() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"at the limit"}"#.to_owned())]);
        let (microphone, events) = FakeMicrophone::new(speech_clip());
        let config = config(&fake.url, Duration::from_millis(300));
        let session = session(
            config,
            Box::new(microphone),
            Box::new(FakeInsertion::default()),
        );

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
            final_server: final_server_config(url, None),
            replacements: Vec::new(),
            max_recording,
            insertion: InsertionConfig {
                restore_timeout: Duration::from_secs(1),
            },
        }
    }

    #[test]
    fn the_daemons_session_sends_the_speech_without_the_silence_around_it() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"trimmed"}"#.to_owned())]);
        let clip = speech_clip();
        let silence = quiet_noise(5);
        let (microphone, _events) =
            FakeMicrophone::new([silence.clone(), clip.clone(), silence].concat());
        let session = session(
            config(&fake.url, Duration::from_secs(3600)),
            Box::new(microphone),
            Box::new(FakeInsertion::default()),
        );

        session.toggle();
        assert!(matches!(
            session.toggle(),
            Outcome::Done(Transcript {
                final_text: Ok(_),
                ..
            })
        ));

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
        let session = session(
            config,
            Box::new(microphone),
            Box::new(FakeInsertion::default()),
        );

        session.toggle();

        assert_eq!(
            session.toggle(),
            Outcome::Done(Transcript {
                final_text: Ok("Ich nutze Claude Code.".to_owned()),
                glitches: 0,
            })
        );
    }

    #[test]
    fn the_daemons_session_sends_nothing_for_a_recording_without_speech() {
        let fake = FakeHttpServer::start(Vec::new());
        let (microphone, _events) = FakeMicrophone::new(quiet_noise(5));
        let session = session(
            config(&fake.url, Duration::from_secs(3600)),
            Box::new(microphone),
            Box::new(FakeInsertion::default()),
        );

        session.toggle();

        assert_eq!(
            session.toggle(),
            Outcome::Done(Transcript {
                final_text: Err(NoText::NoSpeech),
                glitches: 0,
            })
        );
    }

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
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
