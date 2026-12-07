use std::path::{Path, PathBuf};

use crate::error::MeetingRecordingError;

/// Sub-directory holding the audio slices of one recording.
const CHUNKS_SUBDIR: &str = "chunks";

/// Resolved absolute paths for the meeting-recording workspace.
///
/// Layout:
/// ```text
/// <root>/users/<user_dir>/<recording_id>/chunks/000.webm
/// ```
///
/// The workspace root is expected to be `<data_dir>/recordings` — the caller
/// supplies it, so the same resolution logic works for the real backend and
/// for tests.
#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
}

impl WorkspaceConfig {
    /// Resolve the workspace under an explicit root, creating it if needed.
    pub fn resolve(root: &Path) -> Result<Self, MeetingRecordingError> {
        let root = root.to_path_buf();
        std::fs::create_dir_all(&root)
            .map_err(|e| MeetingRecordingError::WorkspaceInit(format!("failed to create {}: {e}", root.display())))?;
        Ok(Self { root })
    }

    /// Resolve the default workspace root.
    ///
    /// Resolution order:
    /// 1. `AIONUI_WORK_DIR` environment variable.
    /// 2. `dirs::data_dir()/aionui`.
    /// 3. `$HOME/.aionui`.
    pub fn resolve_default() -> Result<Self, MeetingRecordingError> {
        let root = match std::env::var_os("AIONUI_WORK_DIR") {
            Some(work_dir) if !work_dir.is_empty() => PathBuf::from(work_dir),
            _ => Self::default_root_from_data_dir()?,
        };
        Self::resolve(&root)
    }

    fn default_root_from_data_dir() -> Result<PathBuf, MeetingRecordingError> {
        if let Some(data_dir) = dirs::data_dir() {
            return Ok(data_dir.join("aionui"));
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| {
                MeetingRecordingError::WorkspaceInit(
                    "could not resolve a workspace directory (no AIONUI_WORK_DIR, no dirs::data_dir, no HOME)".into(),
                )
            })?;
        Ok(PathBuf::from(home).join(".aionui"))
    }

    /// One account's recording root: `<root>/users/<user_dir>`.
    pub fn user_recordings_dir(&self, user_id: &str) -> PathBuf {
        let dir = aionui_common::user_dir_name(user_id).unwrap_or_else(|_| user_id.to_owned());
        self.root.join("users").join(dir)
    }

    /// One recording's directory: `<root>/users/<user_dir>/<recording_id>`.
    pub fn recording_dir(&self, user_id: &str, recording_id: &str) -> PathBuf {
        self.user_recordings_dir(user_id).join(recording_id)
    }

    /// One recording's chunk directory: `.../<recording_id>/chunks`.
    pub fn chunks_dir(&self, user_id: &str, recording_id: &str) -> PathBuf {
        self.recording_dir(user_id, recording_id).join(CHUNKS_SUBDIR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_creates_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        let cfg = WorkspaceConfig::resolve(&root).unwrap();
        assert!(cfg.root.is_dir());
    }

    #[test]
    fn user_dirs_are_separated() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = WorkspaceConfig::resolve(tmp.path()).unwrap();
        let alice = cfg.user_recordings_dir("user_alice");
        let bob = cfg.user_recordings_dir("user_bob");
        assert_ne!(alice, bob);
        assert!(alice.to_string_lossy().contains("users"));
    }

    #[test]
    fn chunks_dir_lives_under_the_recording_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = WorkspaceConfig::resolve(tmp.path()).unwrap();
        let chunks = cfg.chunks_dir("user_alice", "mr_1");
        assert!(chunks.ends_with("chunks"));
        assert!(chunks.starts_with(cfg.recording_dir("user_alice", "mr_1")));
    }

    /// The recorded path must stay inside the workspace root.
    #[test]
    fn recording_dir_stays_under_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = WorkspaceConfig::resolve(tmp.path()).unwrap();
        let dir = cfg.chunks_dir("user_alice", "mr_1");
        assert!(dir.starts_with(cfg.root));
    }
}
