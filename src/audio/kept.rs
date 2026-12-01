use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::log;
use crate::servers::wav;
use crate::session::{KeptRecording, Recording};
use crate::xdg::{self, Env};

const FILE: &str = "failed-recording.wav";

pub(crate) fn path(env: Env<'_>) -> Option<PathBuf> {
    xdg::state_home(env).map(|state| xdg::app_dir(&state).join(FILE))
}

/// Keeps the recording as a WAV file only the user can read, so that it outlives a restart of
/// the daemon.
pub(crate) struct KeptFile {
    path: Option<PathBuf>,
}

impl KeptFile {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }
}

impl KeptRecording for KeptFile {
    fn keep(&self, recording: &Recording) {
        let Some(path) = &self.path else {
            log::eprint(
                "cannot keep the recording for a retry: neither XDG_STATE_HOME nor HOME is set to an absolute path",
            );
            return;
        };
        if let Err(error) = write(path, recording) {
            log::eprint(format_args!(
                "cannot keep the recording for a retry in {}: {error}",
                path.display()
            ));
            // An older recording left there would be what a retry sends.
            remove(path);
        }
    }

    fn recording(&self) -> Option<Recording> {
        let path = self.path.as_ref()?;
        let wav = match fs::read(path) {
            Ok(wav) => wav,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                log::eprint(format_args!(
                    "cannot read the kept recording {}: {error}",
                    path.display()
                ));
                return None;
            }
        };
        let Some(samples) = wav::decode(&wav) else {
            log::eprint(format_args!(
                "the kept recording {} is not a recording copper-dictate wrote",
                path.display()
            ));
            return None;
        };
        Some(Recording { samples })
    }

    fn discard(&self) {
        if let Some(path) = &self.path {
            remove(path);
        }
    }
}

fn write(path: &Path, recording: &Recording) -> io::Result<()> {
    let wav = wav::encode(&recording.samples).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        xdg::create_private_dir(dir)?;
    }
    let partial = path.with_extension("wav.part");
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?
        .write_all(&wav)?;
    fs::rename(&partial, path)
}

fn remove(path: &Path) {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => log::eprint(format_args!(
            "cannot delete the kept recording {}: {error}",
            path.display()
        )),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::{KeptFile, path};
    use crate::session::{KeptRecording, Recording};
    use crate::test_support::TempDir;

    fn recording(samples: &[i16]) -> Recording {
        Recording {
            samples: samples.to_vec(),
        }
    }

    fn in_dir(dir: &TempDir) -> KeptFile {
        KeptFile::new(Some(
            dir.path().join("state/copper-dictate/failed-recording.wav"),
        ))
    }

    #[test]
    fn the_recording_lies_in_xdg_state_home_or_dot_local_state() {
        let env = |name: &str| match name {
            "XDG_STATE_HOME" => Some(OsString::from("/state")),
            "HOME" => Some(OsString::from("/home/someone")),
            _ => None,
        };
        let home_only = |name: &str| (name == "HOME").then(|| OsString::from("/home/someone"));

        assert_eq!(
            path(&env).unwrap(),
            Path::new("/state/copper-dictate/failed-recording.wav")
        );
        assert_eq!(
            path(&home_only).unwrap(),
            Path::new("/home/someone/.local/state/copper-dictate/failed-recording.wav")
        );
        assert_eq!(path(&|_: &str| None), None);
    }

    #[test]
    fn a_kept_recording_reads_back_and_only_its_owner_can_read_it() {
        let dir = TempDir::new();
        let kept = in_dir(&dir);

        kept.keep(&recording(&[1, 2, 3, 4]));
        kept.keep(&recording(&[5, -6]));

        assert_eq!(kept.recording(), Some(recording(&[5, -6])));
        let file = dir.path().join("state/copper-dictate/failed-recording.wav");
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(
            fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1,
            "no partial file left"
        );
    }

    #[test]
    fn a_kept_recording_reads_back_in_another_keeper_of_the_same_file() {
        let dir = TempDir::new();
        in_dir(&dir).keep(&recording(&[7, 8]));

        assert_eq!(in_dir(&dir).recording(), Some(recording(&[7, 8])));
    }

    #[test]
    fn a_discarded_recording_is_gone_and_discarding_none_is_no_error() {
        let dir = TempDir::new();
        let kept = in_dir(&dir);
        kept.keep(&recording(&[1]));

        kept.discard();
        kept.discard();

        assert_eq!(kept.recording(), None);
        assert!(
            !dir.path()
                .join("state/copper-dictate/failed-recording.wav")
                .exists()
        );
    }

    #[test]
    fn without_a_file_or_a_state_directory_there_is_no_recording() {
        let dir = TempDir::new();

        assert_eq!(in_dir(&dir).recording(), None);
        let nowhere = KeptFile::new(None);
        nowhere.keep(&recording(&[1]));
        assert_eq!(nowhere.recording(), None);
    }

    #[test]
    fn a_file_that_is_no_recording_gives_none() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        fs::write(&file, "not audio").unwrap();

        assert_eq!(KeptFile::new(Some(file)).recording(), None);
    }

    #[test]
    fn a_recording_that_cannot_be_kept_leaves_no_older_one_behind() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        let kept = KeptFile::new(Some(file.clone()));
        kept.keep(&recording(&[1]));
        fs::create_dir(file.with_extension("wav.part")).unwrap();

        kept.keep(&recording(&[2]));

        assert_eq!(kept.recording(), None);
    }
}
