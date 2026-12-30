#![warn(clippy::disallowed_types)]

//! Meeting recording storage: SQLite for metadata, files on disk for audio.
//!
//! A recording owns an ordered list of audio chunks (≤50 s MediaRecorder
//! slices). The audio bytes live under the workspace
//! `users/<user_dir>/<recording_id>/chunks/`; SQLite holds only metadata and
//! the transcribed text, with `recording_chunks.file_path` holding a path
//! relative to the recording directory.

pub mod chunk_store;
pub mod error;
pub mod routes;
pub mod service;
pub mod state;
pub mod stt;
pub mod transcript;
pub mod workspace;

pub use chunk_store::ChunkStore;
pub use routes::meeting_recording_routes;
pub use service::MeetingRecordingService;
pub use state::MeetingRecordingRouterState;
pub use workspace::WorkspaceConfig;
