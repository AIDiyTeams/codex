//! Cross-process copy of reusable MCP tool catalogs.
//!
//! The model-visible tool list leads every inference request, so providers cache a
//! conversation's prompt only while that list stays byte-identical. A new Codex process starts
//! with an empty in-memory catalog cache: an optional server that is still starting is omitted
//! from the first request and added to a later one, and the whole conversation prefix is paid for
//! again. Keeping the last accepted catalog on disk lets a new process advertise the same tools
//! from its first request; calls still wait for the live server.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;
use tracing::debug;

use crate::ToolInfo;

const STORE_DIR: &str = "cache/mcp_tool_catalog";
/// Older catalogs are ignored: the live server republishes on every startup anyway.
const STORE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Catalogs written by another build may not deserialize to the same model-visible tools.
const STORE_VERSION: &str = env!("CARGO_PKG_VERSION");

static NEXT_WRITE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
struct StoredCatalog {
    version: String,
    tools: Vec<ToolInfo>,
}

pub(crate) struct ToolCatalogStore {
    path: PathBuf,
}

impl ToolCatalogStore {
    /// `key` already identifies the server's transport, credentials and working directory.
    pub(crate) fn new(codex_home: &Path, key: &[u8; 20]) -> Self {
        let name = key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Self {
            path: codex_home.join(STORE_DIR).join(format!("{name}.json")),
        }
    }

    pub(crate) fn load(&self) -> Option<Vec<ToolInfo>> {
        let age = std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())?;
        if age > STORE_MAX_AGE {
            return None;
        }
        let bytes = std::fs::read(&self.path).ok()?;
        let stored = serde_json::from_slice::<StoredCatalog>(&bytes)
            .inspect_err(|error| debug!(path = %self.path.display(), %error, "ignoring stored MCP tool catalog"))
            .ok()?;
        (stored.version == STORE_VERSION && !stored.tools.is_empty()).then_some(stored.tools)
    }

    pub(crate) fn save(&self, tools: &[ToolInfo]) {
        if tools.is_empty() {
            self.remove();
            return;
        }
        let stored = StoredCatalog {
            version: STORE_VERSION.to_string(),
            tools: tools.to_vec(),
        };
        let result = (|| -> std::io::Result<()> {
            let dir = self.path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(dir)?;
            let bytes = serde_json::to_vec(&stored).map_err(std::io::Error::other)?;
            // Concurrent processes may publish the same server; the rename keeps readers whole.
            let writer = NEXT_WRITE.fetch_add(1, Ordering::Relaxed);
            let temp = self
                .path
                .with_extension(format!("{}-{writer}.tmp", std::process::id()));
            std::fs::write(&temp, bytes)?;
            std::fs::rename(&temp, &self.path).inspect_err(|_| {
                let _ = std::fs::remove_file(&temp);
            })
        })();
        if let Err(error) = result {
            debug!(path = %self.path.display(), %error, "failed to store MCP tool catalog");
        }
    }

    pub(crate) fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
