//! The local window's pass (#261): keeps each topic's window current from
//! its configs and removes local copies outside it
//! (`chronik_storage::object_store::local_window`).

use std::sync::Arc;
use std::time::Duration;

use chronik_common::metadata::MetadataStore;
use chronik_storage::object_store::local_window::LocalWindowStore;
use tracing::{info, warn};

/// Read the topics' windows now: at boot, before the first archive is
/// written, and on every pass.
pub async fn refresh(store: &LocalWindowStore, metadata: &dyn MetadataStore) {
    match metadata.list_topics().await {
        Ok(topics) => store
            .windows()
            .set_topics(topics.iter().map(|t| (t.name.as_str(), &t.config.config))),
        Err(e) => warn!("Local window: topics unreadable, windows unchanged: {}", e),
    }
}

/// Every `CHRONIK_LOCAL_WINDOW_INTERVAL_SECS` (60): read the windows again
/// and trim.
pub fn start(store: Arc<LocalWindowStore>, metadata: Arc<dyn MetadataStore>) {
    let interval = std::env::var("CHRONIK_LOCAL_WINDOW_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60)
        .max(1);
    info!("Local window: archived files of topics with local.retention.* also kept on local disk; checked every {}s", interval);
    tokio::spawn(async move {
        loop {
            refresh(&store, metadata.as_ref()).await;
            let t = store.trim().await;
            chronik_monitoring::MetricsRecorder::set_local_window_bytes(t.kept_bytes);
            tokio::time::sleep(Duration::from_secs(interval)).await;
        }
    });
}
