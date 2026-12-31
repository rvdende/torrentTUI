//! MCP (Model Context Protocol): lets an AI assistant list, add, pause, resume
//! and delete torrents.
//!
//! Two processes, and which one does what is the whole design:
//!
//! - **The session owner** — a window or a headless session — answers calls. It
//!   gets them through the control directory (see [`crate::instance`]) and
//!   passes them to the one engine it already runs ([`answer`]).
//! - **`torrenttui --mcp`** is what an MCP client starts. It speaks the protocol
//!   on *its own* stdio ([`server`]) and forwards each call to the owner
//!   ([`client`]). It never opens the session itself.
//!
//! The split is not a preference. MCP over stdio needs stdin and stdout to
//! itself, and a window's are the terminal: a server in the same process eats
//! the user's key presses and writes JSON over the screen. And an engine of its
//! own would be a second writer to the session files, which is how torrents get
//! lost.

pub mod client;
pub mod server;

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::engine::torrent::EngineCommand;
use crate::instance;
use crate::types::{NetworkHealth, TorrentInfo};

/// What a client can ask of the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "op")]
pub enum Call {
    List,
    Network,
    Add { source: String },
    Pause { id: usize },
    Resume { id: usize },
    Delete { id: usize, delete_files: bool },
}

/// What the client is told: text on success, the reason otherwise.
pub type Reply = std::result::Result<String, String>;

/// How long the engine gets to answer before the client is told something
/// anyway. Everything but an add answers at once; a `.torrent` add takes as long
/// as creating its files.
const ENGINE_WAIT: Duration = Duration::from_secs(10);

/// Owner side: have the engine carry out `call`, and leave the answer for the
/// client that sent it.
pub async fn answer(
    session_dir: PathBuf,
    id: String,
    call: Call,
    cmd_tx: mpsc::Sender<EngineCommand>,
) {
    let reply = ask_engine(call, &cmd_tx, ENGINE_WAIT).await;
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = instance::send_mcp_reply(&session_dir, &id, &reply) {
            tracing::warn!("MCP answer not written: {e:#}");
        }
    })
    .await;
}

async fn ask_engine(call: Call, cmd_tx: &mpsc::Sender<EngineCommand>, wait: Duration) -> Reply {
    if let Call::Add { ref source } = call {
        check_source(source)?;
    }
    let adding = matches!(call, Call::Add { .. });
    let (reply, answer) = oneshot::channel();
    let asked = async {
        let _ = cmd_tx.send(EngineCommand::Mcp { call, reply }).await;
        answer.await
    };
    match tokio::time::timeout(wait, asked).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Err("TorrentTUI is shutting down.".to_string()),
        // Not a failure: a magnet has no name, size or files until a peer
        // hands them over, and the engine keeps looking.
        Err(_) if adding => Ok(
            "Accepted, but still looking for a peer that has the torrent's metadata. It shows up \
             in list_torrents once one is found; until then get_network_status lists it under \
             pending_adds."
                .to_string(),
        ),
        Err(_) => Err("The TorrentTUI engine did not answer in time.".to_string()),
    }
}

/// Whether a source from a client may be added. Paths must be absolute for the
/// reason [`instance::handoff_folder`] gives: this process has a working
/// directory of its own. [`client`] resolves them before sending.
fn check_source(source: &str) -> std::result::Result<(), String> {
    if source.starts_with("magnet:?") {
        return instance::handoff_source(source).map(|_| ());
    }
    crate::ui::input::validate_torrent_source(source)?;
    if !std::path::Path::new(source).is_absolute() {
        return Err(format!("The path must be absolute (got \"{source}\")."));
    }
    Ok(())
}

/// The answer to a call about a torrent that is not there.
pub fn no_torrent(id: usize) -> String {
    format!("There is no torrent with id {id}. list_torrents shows the current ids.")
}

#[derive(Serialize)]
struct TorrentSummary<'a> {
    id: usize,
    name: &'a str,
    status: String,
    progress_percent: f64,
    size_bytes: u64,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    download_speed_bps: u64,
    upload_speed_bps: u64,
    eta_seconds: Option<u64>,
    peers_connected: u32,
    peers_total: u32,
    info_hash: &'a str,
    path: Option<&'a str>,
}

/// The `list_torrents` answer, as JSON.
pub fn describe_torrents(torrents: &[TorrentInfo]) -> Reply {
    let list: Vec<TorrentSummary> = torrents
        .iter()
        .map(|t| TorrentSummary {
            id: t.id,
            name: &t.name,
            status: t.status.to_string(),
            progress_percent: (t.progress_percent() * 10.0).round() / 10.0,
            size_bytes: t.size_bytes,
            downloaded_bytes: t.downloaded_bytes,
            uploaded_bytes: t.uploaded_bytes,
            download_speed_bps: t.download_speed,
            upload_speed_bps: t.upload_speed,
            eta_seconds: t.eta_seconds,
            peers_connected: t.peers_connected,
            peers_total: t.peers_total,
            info_hash: &t.info_hash,
            path: t.content_path.as_deref(),
        })
        .collect();
    serde_json::to_string_pretty(&list).map_err(|e| e.to_string())
}

/// The `get_network_status` answer, as JSON.
pub fn describe_network(net: &NetworkHealth, proxy_active: bool) -> Reply {
    let pending: Vec<_> = net
        .pending_adds
        .iter()
        .map(|p| serde_json::json!({ "name": p.label, "waiting_seconds": p.secs }))
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "listen_port": net.listen_port,
        "dht_enabled": net.dht.is_some(),
        "dht_nodes": net
            .dht
            .as_ref()
            .map_or(0, |d| d.routing_table_size + d.routing_table_size_v6),
        "proxy_active": proxy_active,
        "uptime_seconds": net.uptime_secs,
        "pending_adds": pending,
        "failed_adds": net.failed_adds,
    }))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_a_magnet_or_an_absolute_torrent_file_is_added() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.torrent");
        std::fs::write(&file, b"x").unwrap();

        assert!(check_source(MAGNET).is_ok());
        assert!(check_source(file.to_str().unwrap()).is_ok());
        // Reported as added before: anything at all.
        assert!(check_source("not a torrent").is_err());
        assert!(check_source("https://example.org/a.torrent").is_err());
        assert!(check_source("magnet:?xt=urn:btih:short").is_err());
        assert!(check_source(dir.path().join("gone.torrent").to_str().unwrap()).is_err());
        // Exists from the crate root, where tests run, but is not absolute.
        assert!(check_source("Cargo.toml").is_err());
    }

    #[tokio::test]
    async fn the_client_hears_what_the_engine_said() {
        let (tx, mut rx) = mpsc::channel(1);
        tokio::spawn(async move {
            while let Some(EngineCommand::Mcp { call, reply }) = rx.recv().await {
                let Call::Pause { id } = call else {
                    panic!("unexpected {call:?}")
                };
                let _ = reply.send(Err(no_torrent(id)));
            }
        });
        let said = ask_engine(Call::Pause { id: 7 }, &tx, ENGINE_WAIT).await;
        assert_eq!(said, Err(no_torrent(7)));
    }

    #[tokio::test]
    async fn a_bad_source_never_reaches_the_engine() {
        let (tx, mut rx) = mpsc::channel(1);
        let source = "not a torrent".to_string();
        let said = ask_engine(Call::Add { source }, &tx, ENGINE_WAIT).await;
        assert!(said.is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_magnet_still_resolving_is_not_reported_as_added() {
        // Held, never answered: what a magnet without peers looks like.
        let (tx, mut rx) = mpsc::channel(1);
        let held = tokio::spawn(async move { (rx.recv().await, rx) });
        let source = MAGNET.to_string();
        let wait = Duration::from_millis(20);
        let said = ask_engine(Call::Add { source }, &tx, wait).await.unwrap();
        assert!(said.starts_with("Accepted, but still looking"), "{said}");
        drop(held);
    }

    #[tokio::test]
    async fn an_engine_that_is_gone_is_an_error_not_a_hang() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        assert!(ask_engine(Call::List, &tx, ENGINE_WAIT).await.is_err());
    }
}
