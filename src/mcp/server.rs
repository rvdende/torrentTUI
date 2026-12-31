//! MCP server implementation exposing TorrentTUI operations as tools.

use crate::types::TorrentInfo;
use rmcp::{
    handler::server::tool::ToolRouter,
    model::{
        CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo,
    },
    tool, tool_handler, tool_router, ErrorData, RmcpError, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Parameters for the add_torrent tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddTorrentParams {
    /// Magnet link or path to .torrent file
    pub source: String,
}

/// Parameters for the delete_torrent tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteTorrentParams {
    /// Torrent ID (index in the list)
    pub id: usize,
    /// Whether to delete the downloaded files (default: false)
    #[serde(default)]
    pub delete_files: bool,
}

/// Parameters for the pause_torrent tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PauseTorrentParams {
    /// Torrent ID (index in the list)
    pub id: usize,
}

/// Parameters for the unpause_torrent tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UnpauseTorrentParams {
    /// Torrent ID (index in the list)
    pub id: usize,
}

/// Torrent status summary for MCP responses.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TorrentSummary {
    pub id: usize,
    pub name: String,
    pub progress_percent: f64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub peers_connected: usize,
    pub peers_total: usize,
    pub status: String,
    pub total_bytes: u64,
    pub progress_bytes: u64,
}

/// Network status summary for MCP responses.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NetworkStatus {
    pub dht_nodes: usize,
    pub listening: bool,
    pub proxy_active: bool,
}

/// The MCP server for TorrentTUI.
#[derive(Clone)]
pub struct TorrentTuiServer {
    tool_router: ToolRouter<Self>,
    /// Channel sender to communicate with the engine.
    engine_cmd_tx: mpsc::Sender<McpEngineCommand>,
}

/// Commands sent from MCP to the engine.
#[derive(Debug, Clone)]
pub enum McpEngineCommand {
    /// Get all torrents.
    GetTorrents {
        respond_to: mpsc::Sender<Vec<TorrentInfo>>,
    },
    /// Add a torrent.
    AddTorrent {
        source: String,
        respond_to: mpsc::Sender<Result<usize, String>>,
    },
    /// Pause a torrent.
    PauseTorrent {
        id: usize,
        respond_to: mpsc::Sender<Result<(), String>>,
    },
    /// Unpause a torrent.
    UnpauseTorrent {
        id: usize,
        respond_to: mpsc::Sender<Result<(), String>>,
    },
    /// Delete a torrent.
    DeleteTorrent {
        id: usize,
        delete_files: bool,
        respond_to: mpsc::Sender<Result<(), String>>,
    },
    /// Get network status.
    GetNetworkStatus {
        respond_to: mpsc::Sender<NetworkStatus>,
    },
}

impl TorrentTuiServer {
    /// Create a new MCP server.
    pub fn new(engine_cmd_tx: mpsc::Sender<McpEngineCommand>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            engine_cmd_tx,
        }
    }
}

#[tool_router]
impl TorrentTuiServer {
    /// List all torrents with their current status.
    #[tool(description = "List all torrents with their current status, progress, speeds, and peer counts")]
    async fn list_torrents(&self) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::GetTorrents { respond_to: tx })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        let torrents = rx.recv().await.unwrap_or_default();
        
        let summaries: Vec<TorrentSummary> = torrents
            .iter()
            .map(|t| TorrentSummary {
                id: t.id,
                name: t.name.clone(),
                progress_percent: t.progress_percent(),
                download_speed_bps: t.download_speed,
                upload_speed_bps: t.upload_speed,
                peers_connected: t.peers_connected as usize,
                peers_total: t.peers_total as usize,
                status: format!("{:?}", t.status),
                total_bytes: t.size_bytes,
                progress_bytes: t.downloaded_bytes,
            })
            .collect();
        
        let json = serde_json::to_string_pretty(&summaries)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        Ok(json)
    }

    /// Add a torrent by magnet link or .torrent file path.
    #[tool(description = "Add a new torrent by magnet link or path to .torrent file")]
    async fn add_torrent(
        &self,
        rmcp::handler::server::wrapper::Parameters(AddTorrentParams { source }): rmcp::handler::server::wrapper::Parameters<AddTorrentParams>,
    ) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::AddTorrent {
                source,
                respond_to: tx,
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        match rx.recv().await {
            Some(Ok(id)) => {
                let msg = format!("Torrent added successfully with ID: {}", id);
                Ok(msg)
            }
            Some(Err(e)) => Err(ErrorData::internal_error(e, None)),
            None => Err(ErrorData::internal_error("No response from engine", None)),
        }
    }

    /// Pause a torrent.
    #[tool(description = "Pause a torrent by ID")]
    async fn pause_torrent(
        &self,
        rmcp::handler::server::wrapper::Parameters(PauseTorrentParams { id }): rmcp::handler::server::wrapper::Parameters<PauseTorrentParams>,
    ) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::PauseTorrent {
                id,
                respond_to: tx,
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        match rx.recv().await {
            Some(Ok(())) => {
                let msg = format!("Torrent {} paused", id);
                Ok(msg)
            }
            Some(Err(e)) => Err(ErrorData::internal_error(e, None)),
            None => Err(ErrorData::internal_error("No response from engine", None)),
        }
    }

    /// Resume a paused torrent.
    #[tool(description = "Resume a paused torrent by ID")]
    async fn unpause_torrent(
        &self,
        rmcp::handler::server::wrapper::Parameters(UnpauseTorrentParams { id }): rmcp::handler::server::wrapper::Parameters<UnpauseTorrentParams>,
    ) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::UnpauseTorrent {
                id,
                respond_to: tx,
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        match rx.recv().await {
            Some(Ok(())) => {
                let msg = format!("Torrent {} unpaused", id);
                Ok(msg)
            }
            Some(Err(e)) => Err(ErrorData::internal_error(e, None)),
            None => Err(ErrorData::internal_error("No response from engine", None)),
        }
    }

    /// Delete a torrent.
    #[tool(description = "Delete a torrent by ID, optionally deleting the downloaded files")]
    async fn delete_torrent(
        &self,
        rmcp::handler::server::wrapper::Parameters(DeleteTorrentParams { id, delete_files }): rmcp::handler::server::wrapper::Parameters<DeleteTorrentParams>,
    ) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::DeleteTorrent {
                id,
                delete_files,
                respond_to: tx,
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        match rx.recv().await {
            Some(Ok(())) => {
                let msg = format!("Torrent {} deleted", id);
                Ok(msg)
            }
            Some(Err(e)) => Err(ErrorData::internal_error(e, None)),
            None => Err(ErrorData::internal_error("No response from engine", None)),
        }
    }

    /// Get network status including DHT and proxy info.
    #[tool(description = "Get network status including DHT nodes, listening state, and proxy status")]
    async fn get_network_status(&self) -> Result<String, ErrorData> {
        let (tx, mut rx) = mpsc::channel(1);
        
        self.engine_cmd_tx
            .send(McpEngineCommand::GetNetworkStatus { respond_to: tx })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        let status = rx.recv().await.unwrap_or(NetworkStatus {
            dht_nodes: 0,
            listening: false,
            proxy_active: false,
        });
        
        let json = serde_json::to_string_pretty(&status)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        
        Ok(json)
    }
}

#[tool_handler]
impl ServerHandler for TorrentTuiServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions("TorrentTUI MCP server for managing BitTorrent downloads.")
    }
}