//! MCP (Model Context Protocol) server for TorrentTUI.
//!
//! Exposes torrent management operations as MCP tools that AI assistants
//! can call: list torrents, add torrents, pause/resume, delete, and
//! get detailed status.

pub mod server;

pub use server::TorrentTuiServer;