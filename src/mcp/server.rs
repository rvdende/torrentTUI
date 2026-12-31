//! The MCP tools, served on this process's stdio.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::stdio,
    ServerHandler, ServiceExt,
};
use schemars::JsonSchema;
use serde::Deserialize;

use super::client::SessionClient;
use super::{Call, Reply};

const INSTRUCTIONS: &str = "\
Manages the user's BitTorrent downloads in TorrentTUI. Calls act on the session the user already \
has open, in its window or in the background. When there is none, the first call starts one that \
ends with this connection: downloads then stop and resume with the next session, so tell the user \
to open torrenttui if they should carry on.";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddParams {
    /// Magnet link, or path to a .torrent file
    source: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TorrentParams {
    /// Torrent id, as shown by list_torrents
    id: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteParams {
    /// Torrent id, as shown by list_torrents
    id: usize,
    /// Also delete the downloaded files (default: false)
    #[serde(default)]
    delete_files: bool,
}

#[derive(Clone)]
struct TorrentTuiServer {
    session: Arc<SessionClient>,
}

impl TorrentTuiServer {
    async fn call(&self, call: Call) -> Reply {
        let session = self.session.clone();
        tokio::task::spawn_blocking(move || session.call(call))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
    }
}

#[tool_router]
impl TorrentTuiServer {
    #[tool(
        description = "List all torrents with their id, status, progress, speeds, peers and path",
        annotations(read_only_hint = true)
    )]
    async fn list_torrents(&self) -> Reply {
        self.call(Call::List).await
    }

    #[tool(
        description = "Get the network status: listen port, DHT, proxy, and magnets still being resolved",
        annotations(read_only_hint = true)
    )]
    async fn get_network_status(&self) -> Reply {
        self.call(Call::Network).await
    }

    #[tool(description = "Add a torrent by magnet link or path to a .torrent file")]
    async fn add_torrent(&self, Parameters(AddParams { source }): Parameters<AddParams>) -> Reply {
        self.call(Call::Add { source }).await
    }

    #[tool(description = "Pause a torrent by id")]
    async fn pause_torrent(
        &self,
        Parameters(TorrentParams { id }): Parameters<TorrentParams>,
    ) -> Reply {
        self.call(Call::Pause { id }).await
    }

    #[tool(description = "Resume a paused torrent by id")]
    async fn unpause_torrent(
        &self,
        Parameters(TorrentParams { id }): Parameters<TorrentParams>,
    ) -> Reply {
        self.call(Call::Resume { id }).await
    }

    #[tool(description = "Remove a torrent by id, optionally deleting the downloaded files")]
    async fn delete_torrent(
        &self,
        Parameters(DeleteParams { id, delete_files }): Parameters<DeleteParams>,
    ) -> Reply {
        self.call(Call::Delete { id, delete_files }).await
    }
}

#[tool_handler]
impl ServerHandler for TorrentTuiServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("torrenttui", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serve MCP on stdio until the client hangs up.
///
/// No signal handling, on purpose: there is no state here to lose, and a
/// session this process started notices it is gone by itself.
pub async fn run(session_dir: PathBuf, forwarded: Vec<String>) -> Result<()> {
    let server = TorrentTuiServer {
        session: Arc::new(SessionClient::new(session_dir, forwarded)),
    };
    let service = server
        .serve(stdio())
        .await
        .context("starting the MCP server")?;
    service.waiting().await.context("running the MCP server")?;
    // Not a return: that waits for calls still in flight, whose answers nobody
    // is left to read, and keeps a session of ours running meanwhile.
    std::process::exit(0);
}
