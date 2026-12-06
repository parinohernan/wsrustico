use std::fs::{self, File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};

#[derive(Debug)]
pub struct SessionOwner {
    _lock: File,
}

impl SessionOwner {
    pub const SESSION_DB: &'static str = "whatsapp-desktop-session/session.db";
    pub const INDEX: &'static str = "whatsapp-desktop-session/index.db";
    pub const CHAT_LIST: &'static str = "whatsapp-desktop-session/chats.txt";
    pub const CHAT_NAMES: &'static str = "whatsapp-desktop-session/chat_names.txt";

    pub fn acquire() -> Result<Self> {
        Self::acquire_in(Path::new("whatsapp-desktop-session"))
    }

    fn acquire_in(directory: &Path) -> Result<Self> {
        if let Ok(metadata) = fs::symlink_metadata(directory) {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "session directory must be a real directory"
            );
        }
        fs::create_dir_all(directory).context("create session directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .context("protect session directory")?;
        }
        let path = directory.join("owner.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            // Linux O_NOFOLLOW: refuse a replaced symlink at open time.
            #[cfg(target_os = "linux")]
            options.custom_flags(0o400000);
        }
        let lock = options.open(&path).context("open session owner lock")?;
        let metadata = lock.metadata().context("inspect session owner lock")?;
        anyhow::ensure!(
            metadata.is_file(),
            "session owner lock must be a regular file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            anyhow::ensure!(
                metadata.nlink() == 1 && metadata.permissions().mode() & 0o077 == 0,
                "session owner lock must be private and not hard-linked"
            );
        }
        lock.try_lock()
            .context("session already owned by another process")?;
        Ok(Self { _lock: lock })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wsrustico-owner-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn exclusive_and_released_on_drop_without_deleting_lock_file() {
        let temp = TempDir::new();
        let dir = temp.0.join("session");
        let first = SessionOwner::acquire_in(&dir).unwrap();
        assert!(
            SessionOwner::acquire_in(&dir)
                .unwrap_err()
                .to_string()
                .contains("session already owned")
        );
        drop(first);
        let second = SessionOwner::acquire_in(&dir).unwrap();
        assert!(dir.join("owner.lock").exists());
        drop(second);
    }

    #[test]
    fn other_process_cannot_own_same_session() {
        let temp = TempDir::new();
        let dir = temp.0.join("session");
        let owner = SessionOwner::acquire_in(&dir).unwrap();
        let child = |expected: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("application::session_owner::tests::child_lock_probe")
                .env("WSRUSTICO_TEST_OWNER_PATH", &dir)
                .env("WSRUSTICO_TEST_OWNER_EXPECT", expected)
                .status()
                .unwrap()
        };
        assert!(child("busy").success());
        drop(owner);
        assert!(child("free").success());
    }

    #[test]
    fn child_lock_probe() {
        let Ok(path) = std::env::var("WSRUSTICO_TEST_OWNER_PATH") else {
            return;
        };
        let expected = std::env::var("WSRUSTICO_TEST_OWNER_EXPECT").unwrap();
        let result = SessionOwner::acquire_in(Path::new(&path));
        assert_eq!(result.is_ok(), expected == "free");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_directory_and_lock() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new();
        let target = temp.0.join("target");
        fs::create_dir(&target).unwrap();
        let alias = temp.0.join("alias");
        symlink(&target, &alias).unwrap();
        assert!(SessionOwner::acquire_in(&alias).is_err());
        let lock = target.join("owner.lock");
        symlink(temp.0.join("other"), &lock).unwrap();
        assert!(SessionOwner::acquire_in(&target).is_err());
    }
}
