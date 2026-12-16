use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::audio::wav;
use crate::dictation::Recording;
use crate::log;
use crate::session::KeptRecording;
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
    fn keep(&self, recording: &Recording) -> Result<(), String> {
        let kept = match &self.path {
            None => Err("neither XDG_STATE_HOME nor HOME is set to an absolute path".to_owned()),
            Some(path) => write(path, recording).map_err(|error| {
                let reason = format!("{}: {error}", path.display());
                match xdg::remove_if_present(path) {
                    Ok(()) => reason,
                    Err(removing) => format!(
                        "{reason}; the older recording there could not be deleted either, so a retry sends it: {removing}"
                    ),
                }
            }),
        };
        if let Err(reason) = &kept {
            log::eprint(format_args!(
                "cannot keep the recording for a retry: {reason}"
            ));
        }
        kept
    }

    fn recording(&self) -> Result<Option<Recording>, String> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let wav = match fs::read(path) {
            Ok(wav) => wav,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "cannot read the kept recording {}: {error}",
                    path.display()
                ));
            }
        };
        let samples = wav::decode(&wav).ok_or_else(|| {
            format!(
                "the kept recording {} is not a recording copper-dictate wrote",
                path.display()
            )
        })?;
        Ok(Some(Recording { samples }))
    }

    fn discard(&self) {
        if let Some(path) = &self.path {
            remove(path);
        }
    }

    fn place(&self) -> String {
        self.path
            .as_ref()
            .map_or_else(|| "no path".to_owned(), |path| path.display().to_string())
    }
}

fn write(path: &Path, recording: &Recording) -> io::Result<()> {
    let wav = wav::encode(&recording.samples).map_err(io::Error::other)?;
    let partial = path.with_extension("wav.part");
    let written = xdg::write_private(&partial, &wav).and_then(|()| fs::rename(&partial, path));
    if written.is_err() {
        remove(&partial);
    }
    written
}

fn remove(path: &Path) {
    if let Err(error) = xdg::remove_if_present(path) {
        log::eprint(format_args!(
            "cannot delete the kept recording {}: {error}",
            path.display()
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::{KeptFile, path};
    use crate::dictation::Recording;
    use crate::session::KeptRecording;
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
    fn its_place_is_the_files_path() {
        let dir = TempDir::new();

        assert_eq!(
            in_dir(&dir).place(),
            dir.path()
                .join("state/copper-dictate/failed-recording.wav")
                .display()
                .to_string()
        );
    }

    #[test]
    fn a_kept_recording_reads_back_and_only_its_owner_can_read_it() {
        let dir = TempDir::new();
        let kept = in_dir(&dir);

        kept.keep(&recording(&[1, 2, 3, 4])).unwrap();
        kept.keep(&recording(&[5, -6])).unwrap();

        assert_eq!(kept.recording(), Ok(Some(recording(&[5, -6]))));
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
        in_dir(&dir).keep(&recording(&[7, 8])).unwrap();

        assert_eq!(in_dir(&dir).recording(), Ok(Some(recording(&[7, 8]))));
    }

    #[test]
    fn a_discarded_recording_is_gone_and_discarding_none_is_no_error() {
        let dir = TempDir::new();
        let kept = in_dir(&dir);
        kept.keep(&recording(&[1])).unwrap();

        kept.discard();
        kept.discard();

        assert_eq!(kept.recording(), Ok(None));
        assert!(
            !dir.path()
                .join("state/copper-dictate/failed-recording.wav")
                .exists()
        );
    }

    #[test]
    fn without_a_file_there_is_no_recording_and_without_a_state_directory_none_is_kept() {
        let dir = TempDir::new();

        assert_eq!(in_dir(&dir).recording(), Ok(None));
        let nowhere = KeptFile::new(None);
        assert_eq!(
            nowhere.keep(&recording(&[1])),
            Err("neither XDG_STATE_HOME nor HOME is set to an absolute path".to_owned())
        );
        assert_eq!(nowhere.recording(), Ok(None));
    }

    #[test]
    fn a_file_that_is_no_recording_cannot_be_read_and_the_error_names_it() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        fs::write(&file, "not audio").unwrap();

        assert_eq!(
            KeptFile::new(Some(file.clone())).recording(),
            Err(format!(
                "the kept recording {} is not a recording copper-dictate wrote",
                file.display()
            ))
        );
        assert!(file.exists(), "left for the user to look at");
    }

    #[test]
    fn a_file_that_cannot_be_read_gives_its_path_and_the_reason() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        fs::create_dir(&file).unwrap();

        let error = KeptFile::new(Some(file.clone())).recording().unwrap_err();

        let prefix = format!("cannot read the kept recording {}: ", file.display());
        assert!(
            error.starts_with(&prefix) && error.len() > prefix.len(),
            "{error}"
        );
    }

    #[test]
    fn a_recording_that_cannot_be_kept_says_why_and_leaves_no_older_one_behind() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        let kept = KeptFile::new(Some(file.clone()));
        kept.keep(&recording(&[1])).unwrap();
        fs::create_dir(file.with_extension("wav.part")).unwrap();

        let error = kept.keep(&recording(&[2])).unwrap_err();

        assert!(
            error.starts_with(&format!("{}: ", file.display()))
                && !error.contains("could not be deleted"),
            "{error}"
        );
        assert_eq!(kept.recording(), Ok(None));
    }

    #[test]
    fn a_recording_that_cannot_be_kept_says_when_the_older_one_stays_for_a_retry() {
        let dir = TempDir::new();
        let file = dir.path().join("state/failed-recording.wav");
        let state = file.parent().unwrap();
        let kept = KeptFile::new(Some(file.clone()));
        kept.keep(&recording(&[1])).unwrap();

        fs::set_permissions(state, fs::Permissions::from_mode(0o500)).unwrap();
        let error = kept.keep(&recording(&[2])).unwrap_err();
        fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            error.starts_with(&format!("{}: ", file.display()))
                && error.contains(
                    "; the older recording there could not be deleted either, so a retry sends it: "
                ),
            "{error}"
        );
        assert_eq!(kept.recording(), Ok(Some(recording(&[1]))));
    }

    #[test]
    fn a_write_that_fails_after_the_partial_file_leaves_no_audio_behind() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        fs::create_dir_all(file.join("in the way")).unwrap();

        assert!(
            KeptFile::new(Some(file.clone()))
                .keep(&recording(&[3]))
                .is_err()
        );

        assert!(!file.with_extension("wav.part").exists());
    }
}
