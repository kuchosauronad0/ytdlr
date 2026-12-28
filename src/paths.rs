//! Directory preparation with errors a person can act on.
//!
//! Permission failures on a container's bind mounts are the single most
//! common way this fails to start, and the underlying messages ("Permission
//! denied", or SQLite's "unable to open database file") name neither the uid
//! involved nor the host directory to fix. Everything here exists to turn
//! those into something that states the remedy.

use anyhow::{bail, Context, Result};
use std::path::Path;

/// The uid and gid this process actually runs as.
pub fn current_ids() -> (u32, u32) {
    // SAFETY: getuid and getgid cannot fail, take no arguments and touch no
    // memory. They are unsafe only because they are FFI.
    unsafe { (libc::getuid(), libc::getgid()) }
}

fn permission_help(dir: &Path, cause: &str) -> String {
    let (uid, gid) = current_ids();
    format!(
        "{} is not writable by this process (uid {uid}, gid {gid}): {cause}\n\
         If this is a container, the bind-mounted host directory must be owned by that \
         uid. On Unraid:\n    \
         chown -R {uid}:{gid} /mnt/user/appdata/ytdlr /mnt/user/media/ytdlr\n\
         Check that the `user:` line in docker-compose.yml matches the owner of those \
         directories.",
        dir.display()
    )
}

/// Create `dir` if needed and prove it is writable before anything depends on it.
///
/// `create_dir_all` succeeds on an existing directory whatever its permissions,
/// so creation alone proves nothing; the probe write is what catches a mount
/// owned by the wrong uid.
pub async fn prepare_dir(dir: &Path) -> Result<()> {
    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(permission_help(dir, &e.to_string()));
        }
        return Err(e).with_context(|| format!("creating {}", dir.display()));
    }
    ensure_writable(dir).await
}

/// Probe-write a file into `dir`, reporting the uid on failure.
pub async fn ensure_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(".ytdlr-write-probe");
    match tokio::fs::write(&probe, b"ok").await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(&probe).await;
            Ok(())
        }
        Err(e) => bail!(permission_help(dir, &e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writable_dir_passes() {
        let dir = std::env::temp_dir().join("ytdlr-ok-probe");
        prepare_dir(&dir)
            .await
            .expect("temp dir should be writable");
        // The probe must not be left behind.
        assert!(!dir.join(".ytdlr-write-probe").exists());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn unwritable_dir_names_the_uid_and_the_remedy() {
        // root ignores permission bits, so this is only meaningful unprivileged.
        if current_ids().0 == 0 {
            return;
        }
        let dir = std::env::temp_dir().join("ytdlr-ro-probe");
        let _ = tokio::fs::create_dir_all(&dir).await;
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        std::fs::set_permissions(&dir, perms).unwrap();

        let err = ensure_writable(&dir).await.unwrap_err().to_string();
        assert!(err.contains("not writable"), "{err}");
        assert!(err.contains("uid"), "{err}");
        assert!(err.contains("chown"), "{err}");
    }
}
