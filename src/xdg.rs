use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(feature = "desktop")]
pub(crate) use desktop::*;

/// Looks up an environment variable; tests pass their own instead of the process's.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

pub(crate) fn app_dir(base: &Path) -> PathBuf {
    base.join("copper-dictate")
}

pub(crate) fn config_home(env: Env<'_>) -> Option<PathBuf> {
    absolute(env("XDG_CONFIG_HOME"))
        .or_else(|| absolute(env("HOME")).map(|home| home.join(".config")))
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

#[cfg(feature = "desktop")]
mod desktop {
    use std::fs::{self, DirBuilder, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    use super::{Env, absolute};

    /// Creates the directory and any missing parents so that only the user can open them.
    pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }

    /// Creates the file and its missing directories open only to the user; ones already there keep
    /// their mode.
    pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?
            .write_all(contents)
    }

    pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    pub(crate) fn data_home(env: Env<'_>) -> Option<PathBuf> {
        absolute(env("XDG_DATA_HOME"))
            .or_else(|| absolute(env("HOME")).map(|home| home.join(".local").join("share")))
    }

    pub(crate) fn state_home(env: Env<'_>) -> Option<PathBuf> {
        absolute(env("XDG_STATE_HOME"))
            .or_else(|| absolute(env("HOME")).map(|home| home.join(".local").join("state")))
    }

    pub(crate) fn runtime_dir(env: Env<'_>) -> Option<PathBuf> {
        absolute(env("XDG_RUNTIME_DIR"))
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        use super::{create_private_dir, remove_if_present, write_private};
        use crate::test_support::TempDir;

        #[test]
        fn a_private_dir_and_its_missing_parents_open_only_to_the_user() {
            let base = TempDir::new();
            let parent = base.path().join("state");
            let dir = parent.join("copper-dictate");

            create_private_dir(&dir).unwrap();
            create_private_dir(&dir).unwrap();

            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&parent), 0o700);
        }

        #[test]
        fn a_private_file_and_its_directory_open_only_to_the_user_and_a_rewrite_replaces_it() {
            let base = TempDir::new();
            let path = base.path().join("state/copper-dictate/file");

            write_private(&path, b"a longer first content").unwrap();
            write_private(&path, b"second").unwrap();

            assert_eq!(std::fs::read(&path).unwrap(), b"second");
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }

        #[test]
        fn a_removed_file_is_gone_and_removing_a_missing_one_is_no_error() {
            let base = TempDir::new();
            let path = base.path().join("file");
            std::fs::write(&path, "x").unwrap();

            remove_if_present(&path).unwrap();

            assert!(!path.exists());
            remove_if_present(&path).unwrap();
        }
    }
}
