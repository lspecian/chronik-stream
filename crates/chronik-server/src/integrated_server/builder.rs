//! Builder pattern for IntegratedKafkaServer construction
//!
//! This module provides a staged initialization pattern to reduce complexity
//! of the main IntegratedKafkaServer::new() constructor (was 764 → target < 25).
//!
//! ## Design Goals
//! 1. Each initialization stage is a separate function with complexity < 20
//! 2. Clear separation of concerns (directories, Raft, metadata, handlers, replication)
//! 3. Testable stages (each stage can be unit tested independently)
//! 4. Backward compatible (existing code can gradually migrate)

use anyhow::{Result, Context};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, debug, warn};

use crate::IntegratedServerConfig;
use crate::IntegratedKafkaServer;
use chronik_common::metadata::traits::MetadataStore;
use chronik_storage::{
    WalIndexer, WalIndexerConfig, ObjectStoreFactory, ObjectStoreTrait, ObjectStoreConfig,
    SegmentWriterConfig,
};
use crate::storage::StorageConfig as IngestStorageConfig;
use chronik_wal::{
    WalConfig, WalManager, CompressionType, CheckpointConfig,
    RecoveryConfig, RotationConfig, FsyncConfig,
    config::AsyncIoConfig,
};
use crate::produce_handler::{ProduceHandler, ProduceHandlerConfig, ProduceFlushProfile};
use crate::wal_integration::WalProduceHandler;
use crate::fetch_handler::FetchHandler;
use crate::kafka_handler::KafkaProtocolHandler;

/// Builder for IntegratedKafkaServer with staged initialization
///
/// # Example
/// ```ignore
/// let server = IntegratedKafkaServerBuilder::new(config)
///     .with_raft_cluster(cluster)
///     .build()
///     .await?;
/// ```
pub struct IntegratedKafkaServerBuilder {
    // Configuration
    config: IntegratedServerConfig,
    /// The cluster catalog (topics, assignments, brokers, ACLs, SCRAM).
    cluster_catalog: Option<Arc<crate::cluster_catalog::ClusterCatalog>>,
    catalog_store: Option<Arc<crate::catalog_metadata_store::CatalogMetadataStore>>,

    // Initialized paths (Stage 1)
    data_dir: Option<PathBuf>,
    segments_dir: Option<PathBuf>,

    // Raft and metadata (Stage 2)
    metadata_wal: Option<Arc<crate::metadata_wal::MetadataWal>>,
    metadata_event_bus: Option<Arc<crate::metadata_events::MetadataEventBus>>,
    wal_metadata_store: Option<Arc<chronik_common::metadata::WalMetadataStore>>,
    metadata_store: Option<Arc<dyn MetadataStore>>,

    // Storage and handlers (Stage 3)
    object_store: Option<Arc<dyn chronik_storage::ObjectStoreTrait>>,
    /// The store at the shared prefix, for what every node reads (disaster-recovery
    /// images). Equal to `object_store` except for cluster nodes on a remote store,
    /// whose data lives in their own namespace (`object_store_layout`).
    dr_object_store: Option<Arc<dyn chronik_storage::ObjectStoreTrait>>,
    dr_uploader: Option<Arc<crate::metadata_dr::Uploader>>,
    storage_config: Option<IngestStorageConfig>,
    wal_manager: Option<Arc<WalManager>>,
    produce_handler_base: Option<Arc<ProduceHandler>>,

    /// Shared by the produce path and the fetch long poll, so an append wakes a
    /// parked follower instead of it noticing on a timer (RP-9). Created here
    /// because the two handlers are built in different stages and neither can be
    /// mutated once it is inside an `Arc`.
    append_notify: Arc<dashmap::DashMap<(String, i32), Arc<tokio::sync::Notify>>>,
    wal_produce_handler: Option<Arc<WalProduceHandler>>,
    fetch_handler: Option<Arc<FetchHandler>>,
    isr_ack_tracker: Option<Arc<crate::isr_ack_tracker::IsrAckTracker>>,
    isr_tracker: Option<Arc<crate::isr_tracker::IsrTracker>>,
    kafka_handler: Option<Arc<KafkaProtocolHandler>>,
    wal_indexer: Option<Arc<WalIndexer>>,
    // HP-1.2: In-memory hot text index (NRT search). None = feature disabled.
    hot_text_index: Option<Arc<chronik_search::hot_text_index::HotTextIndex>>,
    // HP-2.x: In-memory hot vector index + shared batcher-handle slot.
    hot_vector_index: Option<Arc<chronik_columnar::hot_vector_index::HotVectorIndex>>,
    hot_vector_batcher_slot:
        Option<Arc<std::sync::OnceLock<chronik_columnar::hot_vector_batcher::MicroBatcherHandle>>>,


    // Metadata DR (Stage 5)

    // Follower-pull replication (Stage 16, RP-2.4). Held so the fetcher lives
    // as long as the server rather than being dropped at the end of build().
    replica_fetcher: Option<Arc<crate::replication::replica_fetcher::ReplicaFetcher>>,

    // Partition leader failover (Stage 17, RP-5). Held for the same reason.
    partition_failover: Option<Arc<crate::partition_failover::PartitionFailoverController>>,

    // Publishes the in-sync set that Stage 17 elects from (Stage 18).
    isr_publisher: Option<Arc<crate::isr_publisher::IsrPublisher>>,
    assignment_repair: Option<Arc<crate::assignment_repair::AssignmentRepair>>,

}

impl IntegratedKafkaServerBuilder {
    /// Create a new builder with configuration
    pub fn new(config: IntegratedServerConfig) -> Self {
        Self {
            config,
            cluster_catalog: None,
            catalog_store: None,
            data_dir: None,
            segments_dir: None,
            metadata_wal: None,
            metadata_event_bus: None,
            wal_metadata_store: None,
            metadata_store: None,
            object_store: None,
            dr_object_store: None,
            dr_uploader: None,
            storage_config: None,
            wal_manager: None,
            produce_handler_base: None,
            append_notify: Arc::new(dashmap::DashMap::new()),
            wal_produce_handler: None,
            fetch_handler: None,
            isr_ack_tracker: None,
            isr_tracker: None,
            kafka_handler: None,
            wal_indexer: None,
            hot_text_index: None,
            hot_vector_index: None,
            hot_vector_batcher_slot: None,
            replica_fetcher: None,
            partition_failover: None,
            isr_publisher: None,
            assignment_repair: None,
        }
    }

    /// Use a running cluster catalog (cluster mode).
    pub fn with_cluster_catalog(mut self, catalog: Arc<crate::cluster_catalog::ClusterCatalog>) -> Self {
        self.cluster_catalog = Some(catalog);
        self
    }

    /// Stage 1: Initialize directories
    /// Complexity: < 10 (simple directory creation)
    async fn init_directories(&mut self) -> Result<()> {
        info!("Stage 1: Initializing directories");

        // Create main data directory
        let data_dir = PathBuf::from(&self.config.data_dir);
        std::fs::create_dir_all(&data_dir)
            .context("Failed to create data directory")?;
        debug!("Created data directory: {}", data_dir.display());

        // Create segments directory
        let segments_dir = data_dir.join("segments");
        std::fs::create_dir_all(&segments_dir)
            .context("Failed to create segments directory")?;
        debug!("Created segments directory: {}", segments_dir.display());

        // Archive builds, merges and unpacks write their temporary files on
        // the data disk, not the system /tmp (see chronik_storage::scratch).
        chronik_storage::scratch::init(chronik_storage::scratch::dir_for(&data_dir))
            .context("Failed to prepare the scratch directory")?;

        self.data_dir = Some(data_dir);
        self.segments_dir = Some(segments_dir);

        info!("✅ Directories initialized");
        Ok(())
    }

    /// Stage 2: Start (or adopt) the cluster catalog.
    ///
    /// Cluster mode hands in a running catalog; single-node mode starts a
    /// one-voter catalog with no network: its raft group commits locally.
    async fn init_cluster_catalog(&mut self) -> Result<()> {
        info!("Stage 2: Initializing the cluster catalog");
        let data_dir = self.data_dir.as_ref()
            .context("data_dir not initialized - call init_directories() first")?;
        if self.cluster_catalog.is_none() {
            let node_id = self.config.node_id as u64;
            let mut config = crate::cluster_catalog::ClusterCatalogConfig::new(
                node_id,
                data_dir.join("catalog-raft"),
                vec![(node_id, "127.0.0.1:0".to_string())],
                vec![node_id],
            );
            // A blank single node restores its metadata from the object store
            // (disaster recovery), before the catalog starts.
            config.bootstrap = crate::metadata_dr::restore_if_blank(
                data_dir,
                node_id,
                None,
                self.config.object_store_config.as_ref(),
            )
            .await
            .context("restoring metadata from the object store")?;
            let catalog = crate::cluster_catalog::ClusterCatalog::start(
                config,
                crate::cluster::catalog_setup::catalog_runtime().handle().clone(),
            )
            .context("Failed to start the single-node catalog")?;
            self.cluster_catalog = Some(Arc::new(catalog));
        }
        info!("✅ Cluster catalog ready");
        Ok(())
    }

    /// Stage 3: Initialize metadata WAL
    /// Complexity: < 10 (simple WAL creation)
    async fn init_metadata_wal(&mut self) -> Result<()> {
        info!("Stage 3: Initializing Metadata WAL");

        let data_dir = self.data_dir.as_ref()
            .context("data_dir not initialized")?;

        let metadata_wal = Arc::new(
            crate::metadata_wal::MetadataWal::new(data_dir.clone())
                .await
                .context("Failed to create metadata WAL")?
        );

        info!("✅ Metadata WAL created (topic='__chronik_metadata', partition=0)");

        self.metadata_wal = Some(metadata_wal);
        Ok(())
    }

    /// Stage 4: Initialize event bus
    /// Complexity: < 5 (trivial creation)
    async fn init_event_bus(&mut self) -> Result<()> {
        info!("Stage 4: Initializing event bus");

        let metadata_event_bus = Arc::new(crate::metadata_events::MetadataEventBus::default());

        info!("✅ Metadata event bus created (buffer_size=1000)");

        self.metadata_event_bus = Some(metadata_event_bus);
        Ok(())
    }

    /// Stage 5: Initialize WalMetadataStore with callbacks and recovery
    /// Complexity: < 20 (callback creation + event bus wiring + recovery)
    async fn init_metadata_store(&mut self) -> Result<()> {
        info!("Stage 5: Initializing WalMetadataStore");

        let metadata_wal = self.metadata_wal.as_ref()
            .context("metadata_wal not initialized")?;
        let metadata_event_bus = self.metadata_event_bus.as_ref()
            .context("metadata_event_bus not initialized")?;

        // Create WalAppendFn callback for metadata WAL writes
        let metadata_wal_for_callback = metadata_wal.clone();
        let wal_append_fn: chronik_common::metadata::WalAppendFn = Arc::new(move |bytes: Vec<u8>| {
            let wal = metadata_wal_for_callback.clone();
            Box::pin(async move {
                let offset = wal.append_bytes(bytes).await
                    .map_err(|e| format!("WAL append failed: {}", e))?;
                Ok(offset)
            })
        });

        // Create WalMetadataStore
        let mut wal_metadata_store = chronik_common::metadata::WalMetadataStore::new(
            self.config.node_id as u64,
            wal_append_fn,
        );

        // Wire up event bus for metadata replication
        let event_bus_for_store = metadata_event_bus.clone();
        let event_bus_publish_fn: chronik_common::metadata::EventBusPublishFn =
            Arc::new(move |common_event| {
                Self::convert_and_publish_metadata_event(&event_bus_for_store, common_event)
            });

        wal_metadata_store.set_event_bus(event_bus_publish_fn);

        info!("✅ WalMetadataStore created with event bus wiring");

        // Start from the last checkpoint of the metadata WAL (it includes a
        // restored base state); without one, from the state a restore from the
        // object store wrote (its metadata WAL starts empty). The WAL then
        // replays what came after.
        let covered = match metadata_wal.load_checkpoint().context("reading the metadata checkpoint")? {
            Some((covered, image)) => {
                wal_metadata_store
                    .import_state(&image)
                    .await
                    .map_err(|e| anyhow::anyhow!("loading the metadata checkpoint: {e}"))?;
                info!("Loaded the metadata checkpoint (covers WAL offsets up to {covered})");
                Some(covered)
            }
            None => {
                crate::metadata_dr::load_local_base_state(self.data_dir.as_ref().context("data_dir not initialized")?, &wal_metadata_store)
                    .await
                    .context("loading restored node-local metadata")?;
                None
            }
        };

        // Recover metadata state from WAL before wrapping in Arc
        info!("Recovering metadata state from WAL...");
        let recovered_events = metadata_wal.recover(covered).await
            .context("Failed to recover metadata WAL")?;

        if !recovered_events.is_empty() {
            info!("Replaying {} metadata events", recovered_events.len());
            wal_metadata_store.replay_events(recovered_events).await
                .context("Failed to replay metadata events")?;
            info!("✅ Successfully recovered metadata state from WAL");
        } else {
            info!("No metadata events to recover - starting with fresh state");
        }

        // Wrap in Arc now that recovery is complete
        let wal_metadata_store = Arc::new(wal_metadata_store);
        metadata_wal.spawn_compaction(wal_metadata_store.clone());

        self.wal_metadata_store = Some(wal_metadata_store.clone());
        let catalog = self.cluster_catalog.clone().context("cluster catalog not initialized")?;
        let catalog_store = Arc::new(crate::catalog_metadata_store::CatalogMetadataStore::new(
            catalog,
            wal_metadata_store,
        ));
        self.catalog_store = Some(catalog_store.clone());
        self.metadata_store = Some(catalog_store);
        Ok(())
    }

    /// Helper: Convert and publish metadata event to event bus
    /// Complexity: < 15 (event type conversion)
    fn convert_and_publish_metadata_event(
        event_bus: &Arc<crate::metadata_events::MetadataEventBus>,
        common_event: chronik_common::metadata::MetadataEvent,
    ) -> usize {
        use chronik_common::metadata::MetadataEventPayload;
        use crate::metadata_events::MetadataEvent as ServerEvent;

        // Convert common MetadataEvent to server MetadataEvent
        let server_event = match &common_event.payload {
            MetadataEventPayload::TopicCreated { .. } => Some(ServerEvent::TopicCreated),
            MetadataEventPayload::TopicDeleted { .. } => Some(ServerEvent::TopicDeleted),
            MetadataEventPayload::PartitionAssigned { assignment } => {
                Some(ServerEvent::PartitionAssigned {
                    topic: assignment.topic.clone(),
                    partition: assignment.partition as i32,
                    replicas: assignment.replicas.clone(),
                    leader: assignment.leader_id,
                    leader_epoch: assignment.leader_epoch,
                })
            }
            MetadataEventPayload::HighWatermarkUpdated { topic, partition, new_watermark } => {
                Some(ServerEvent::HighWatermarkUpdated {
                    topic: topic.clone(),
                    partition: *partition,
                    offset: *new_watermark,
                })
            }
            MetadataEventPayload::BrokerRegistered { .. } => Some(ServerEvent::BrokerRegistered),
            // A config change replicates by the same route as a creation: the
            // replicator re-reads the topic and ships its current config, so
            // `TopicCreated` is simply "here is this topic's config now", and
            // the apply side treats a newer one as an update.
            //
            // Without this arm `TopicUpdated` fell into the `_ => None` below
            // and was dropped as a "non-replication event" — it had never
            // replicated at all. So every per-topic switch set on a running
            // cluster (`vector.enabled`, `columnar.enabled`, `searchable`,
            // retention) took effect only on the broker that served the
            // request, with the client told it had succeeded.
            MetadataEventPayload::TopicUpdated { .. } => Some(ServerEvent::TopicCreated),
            // Security state must be the same on every broker: a credential or
            // rule revoked through one broker has to stop working on all of
            // them. These used to fall into `_ => None` below, so they never
            // left the broker that served the request.
            MetadataEventPayload::AclCreated { .. }
            | MetadataEventPayload::AclDeleted { .. }
            | MetadataEventPayload::ScramCredentialUpserted { .. }
            | MetadataEventPayload::ScramCredentialDeleted { .. } => {
                Some(ServerEvent::SecurityChanged)
            }
            _ => None, // Skip other event types (e.g., OffsetUpdated)
        };

        // Publish to event bus if relevant
        match server_event {
            Some(event) => event_bus.publish(event),
            None => {
                debug!("Skipping non-replication event: {:?}", common_event.payload);
                0
            }
        }
    }

    /// Stage 6: Wire catalog changes into this node.
    ///
    /// Every applied catalog change, on every node: local state for deleted
    /// topics is purged, security caches reload, and the metadata event bus
    /// carries the change to the listeners that re-plan on it (the replica
    /// fetcher). Brokers listed in the config are registered once the catalog
    /// has caught up (cluster mode does this from `main`).
    async fn init_catalog_bridge(&mut self) -> Result<()> {
        info!("Stage 6: Wiring catalog changes into this node");
        let catalog = self.cluster_catalog.clone().context("cluster catalog not initialized")?;
        let store = self.catalog_store.clone().context("catalog store not initialized")?;
        let bus = self.metadata_event_bus.clone().context("metadata_event_bus not initialized")?;
        let mut changes = catalog.subscribe();
        // Subscribed first: every deletion held from here on reaches the loop
        // below, which releases it (see `topic_purges`).
        let purges = catalog.topic_purges();
        purges.listening();
        tokio::spawn(async move {
            use chronik_common::metadata::catalog::CatalogChange;
            use crate::metadata_events::MetadataEvent as ServerEvent;
            loop {
                let change = match changes.recv().await {
                    Ok(c) => c,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        // Missed changes: tell listeners to re-read everything.
                        warn!("Catalog change listener lagged by {}; re-announcing the catalog", n);
                        purges.announcements_lost();
                        CatalogChange::Reset
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                store.handle_change(&change).await;
                if let CatalogChange::TopicDeleted(name) = &change {
                    // Its purge, started by that, holds the name itself now.
                    purges.deletion_handled(name);
                }
                let events: Vec<ServerEvent> = {
                    let state = catalog.read();
                    let assignment_event = |topic: &str, partition: u32| {
                        state.assignment(topic, partition).map(|a| ServerEvent::PartitionAssigned {
                            topic: a.topic.clone(),
                            partition: a.partition as i32,
                            replicas: a.replicas.clone(),
                            leader: a.leader_id,
                            leader_epoch: a.leader_epoch,
                        })
                    };
                    let topic_event = |topic: &str| {
                        state.topic(topic).map(|_| ServerEvent::TopicCreated)
                    };
                    match &change {
                        CatalogChange::TopicCreated(t) | CatalogChange::TopicConfigChanged(t) => {
                            let mut v: Vec<ServerEvent> = topic_event(t).into_iter().collect();
                            v.extend(state.assignments_for(t).iter().filter_map(|a| assignment_event(t, a.partition)));
                            v
                        }
                        CatalogChange::PartitionsAdded { topic, from, to } => {
                            let mut v: Vec<ServerEvent> = topic_event(topic).into_iter().collect();
                            v.extend((*from..*to).filter_map(|p| assignment_event(topic, p)));
                            v
                        }
                        CatalogChange::TopicDeleted(_) => vec![ServerEvent::TopicDeleted],
                        CatalogChange::AssignmentChanged { topic, partition } => {
                            assignment_event(topic, *partition).into_iter().collect()
                        }
                        CatalogChange::BrokersChanged => state
                            .brokers()
                            .map(|_| ServerEvent::BrokerRegistered)
                            .collect(),
                        CatalogChange::Reset => state.topics().filter_map(|t| topic_event(&t.name)).collect(),
                        CatalogChange::AclsChanged
                        | CatalogChange::ScramChanged
                        | CatalogChange::NodeAddressChanged(_) => Vec::new(),
                    }
                };
                for e in events {
                    bus.publish(e);
                }
            }
        });

        // Single-node mode has no config listing brokers: register this one, so
        // the catalog can place partitions (it refuses to with no brokers).
        if self.config.cluster_config.is_none() {
            let store = self.catalog_store.clone().context("catalog store not initialized")?;
            let catalog = self.cluster_catalog.clone().context("cluster catalog not initialized")?;
            let broker = chronik_common::metadata::BrokerMetadata {
                broker_id: self.config.node_id,
                host: self.config.advertised_host.clone(),
                port: self.config.advertised_port,
                rack: None,
                status: chronik_common::metadata::BrokerStatus::Online,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            if !catalog.wait_caught_up(std::time::Duration::from_secs(30)).await {
                anyhow::bail!("single-node catalog did not elect itself within 30s");
            }
            store.register_broker(broker).await.context("registering this broker in the catalog")?;
        }
        info!("✅ Catalog changes wired");
        Ok(())
    }

    /// Stage 7: Initialize storage layer (ObjectStore)
    /// Complexity: < 20 (configuration and component creation)
    async fn init_storage(&mut self) -> Result<()> {
        info!("Stage 7: Initializing storage layer");

        let segments_dir = self.segments_dir.as_ref()
            .context("segments_dir not initialized")?
            .to_string_lossy()
            .to_string();

        // Create object store configuration (use custom config if provided, otherwise default to local)
        let object_store_config = if let Some(custom_config) = self.config.object_store_config.clone() {
            info!("Using custom object store configuration from environment/config");
            custom_config
        } else {
            info!("Using default local filesystem object store at {}", segments_dir);
            ObjectStoreConfig {
                backend: chronik_storage::object_store::StorageBackend::Local {
                    path: segments_dir.clone(),
                },
                bucket: "chronik".to_string(),
                prefix: None,
                connection: Default::default(),
                performance: Default::default(),
                retry: Default::default(),
                auth: chronik_storage::object_store::AuthConfig::None,
                default_metadata: None,
                encryption: None,
            }
        };

        // Cluster nodes sharing a remote store keep their data apart: each in
        // `<prefix>/node-<id>/`, which only it writes and deletes. Images every
        // node reads (disaster recovery) stay at the shared prefix.
        let shared_config = object_store_config.clone();
        let per_node = self.config.cluster_config.is_some() && crate::metadata_dr::is_remote(&shared_config);
        let object_store_config = if per_node {
            let mut scoped = shared_config.clone();
            scoped.prefix = Some(crate::object_store_layout::node_prefix(
                shared_config.prefix.as_deref(),
                self.config.node_id as u64,
            ));
            info!("Object store: this node's data under {:?} (cluster on a shared remote store)", scoped.prefix);
            scoped
        } else {
            shared_config.clone()
        };

        // Create object store
        let object_store = ObjectStoreFactory::create(object_store_config.clone()).await?;
        let object_store_arc: Arc<dyn ObjectStoreTrait> = Arc::from(object_store);
        let (object_store_arc, shared_store) = if per_node {
            let shared: Arc<dyn ObjectStoreTrait> = Arc::from(ObjectStoreFactory::create(shared_config).await?);
            (object_store_arc, shared)
        } else {
            (object_store_arc.clone(), object_store_arc)
        };
        self.dr_object_store = Some(shared_store);

        // A remote store gets the local window in front of it: archived files
        // of topics with `local.retention.*` (or the node's default) are kept
        // on local disk as well, and read from there (#261).
        let object_store_arc = if crate::metadata_dr::is_remote(&object_store_config) {
            let data_dir = self.data_dir.as_ref().context("data_dir not initialized")?;
            let windows = Arc::new(chronik_storage::object_store::local_window::LocalWindows::from_env());
            let store = Arc::new(
                chronik_storage::object_store::local_window::LocalWindowStore::new(
                    object_store_arc,
                    data_dir.join("local-window"),
                    windows,
                )
                .await?,
            );
            if let Some(metadata) = self.metadata_store.clone() {
                crate::local_window::refresh(&store, metadata.as_ref()).await;
                crate::local_window::start(store.clone(), metadata);
            }
            store as Arc<dyn ObjectStoreTrait>
        } else {
            object_store_arc
        };

        // Storage configuration (segment writer settings for the produce path)
        let storage_config = IngestStorageConfig {
            object_store_config: object_store_config.clone(),
            segment_writer_config: SegmentWriterConfig {
                data_dir: PathBuf::from(&segments_dir),
                compression_codec: if self.config.enable_compression {
                    "snappy".to_string()
                } else {
                    "none".to_string()
                },
                max_segment_size: 256 * 1024 * 1024, // 256MB
                max_segment_age_secs: 30, // 30 seconds - flush on produce for immediate availability
                retention_period_secs: 7 * 24 * 3600, // 7 days
                enable_cleanup: true,
            },
        };

        self.object_store = Some(object_store_arc);
        self.storage_config = Some(storage_config);

        // First boot after a disaster-recovery restore: drop restored records of
        // files that did not survive, before anything reads them.
        if let (Some(data_dir), Some(metadata), Some(store)) =
            (self.data_dir.as_ref(), self.metadata_store.as_ref(), self.object_store.as_ref())
        {
            crate::metadata_dr::reconcile_after_restore(data_dir, metadata.as_ref(), store)
                .await
                .context("reconciling restored metadata")?;
        }

        info!("✅ Storage layer initialized (ObjectStore)");
        Ok(())
    }

    /// Stage 8: Initialize WAL Manager with recovery
    /// Complexity: < 15 (configuration and recovery)
    async fn init_wal_manager(&mut self) -> Result<()> {
        info!("Stage 8: Initializing WAL Manager with recovery");

        let data_dir = self.data_dir.as_ref()
            .context("data_dir not initialized")?;

        // Create WAL configuration with default settings
        let wal_config = WalConfig {
            enabled: true,  // WAL is always enabled now as the default durability mechanism
            data_dir: data_dir.join("wal"),
            segment_size: 128 * 1024 * 1024, // 128MB segments
            flush_interval_ms: 100, // Sync to disk every 100ms for durability
            flush_threshold: 1024 * 1024, // 1MB buffer threshold
            compression: CompressionType::None,
            checkpointing: CheckpointConfig::default(),
            recovery: RecoveryConfig::default(),
            rotation: RotationConfig {
                max_segment_age_ms: 30 * 60 * 1000, // 30 minutes
                max_segment_size: 128 * 1024 * 1024, // 128MB
                coordinate_with_storage: true,
            },
            fsync: FsyncConfig {
                enabled: true,
                batch_size: 8,     // Batch up to 8 writes for efficiency
                batch_timeout_ms: 50, // Max 50ms latency for fsync batching
            },
            async_io: AsyncIoConfig::default(),
        };

        info!(
            "Skipping segment clearing - segments contain valid flushed data (v1.3.47+)"
        );

        // Initialize WAL manager with recovery (v2.2.7: Always use direct WAL recovery)
        let wal_manager = Arc::new(
            WalManager::recover(&wal_config)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to recover WAL: {}", e))?
        );

        info!("WAL recovery complete - {} partitions loaded", wal_manager.get_partitions().len());

        self.wal_manager = Some(wal_manager);

        info!("✅ WAL Manager initialized with recovery");
        Ok(())
    }

    /// Stage 9: Initialize ProduceHandler with all dependencies and wiring
    /// Complexity: < 25 (orchestrates initialization using extracted helpers)
    async fn init_produce_handler(&mut self) -> Result<()> {
        info!("Stage 9: Initializing ProduceHandler with dependencies");

        let object_store = self.object_store.as_ref().context("object_store not initialized")?;
        let metadata_store = self.metadata_store.as_ref().context("metadata_store not initialized")?;
        let wal_manager = self.wal_manager.as_ref().context("wal_manager not initialized")?;
        let metadata_event_bus = self.metadata_event_bus.as_ref().context("metadata_event_bus not initialized")?;
        let storage_config = self.storage_config.as_ref().context("storage_config not initialized")?;

        // Step 1: Build configuration
        let produce_config = self.create_produce_handler_config(storage_config);

        // Step 2: Create ProduceHandler with WAL support
        let mut produce_handler_inner = ProduceHandler::new_with_wal(
            produce_config,
            object_store.clone(),
            metadata_store.clone(),
            wal_manager.clone(),
        ).await?;

        // Step 3: Wire event bus and ISR trackers
        produce_handler_inner.set_event_bus(metadata_event_bus.clone());
        produce_handler_inner.set_append_notify(Arc::clone(&self.append_notify));
        let isr_ack_tracker = crate::isr_ack_tracker::IsrAckTracker::new();
        let isr_tracker = Arc::new(crate::isr_tracker::IsrTracker::from_env());
        produce_handler_inner.set_isr_ack_tracker(isr_ack_tracker.clone());
        // Reap `acks=all` waits that never reach quorum. The producer's own
        // timeout releases the caller but leaves the registration behind, so
        // without this the map grows for the life of the process — which it did,
        // once per acks=all produce, for as long as replication was silently not
        // running.
        isr_ack_tracker.start_cleanup_task();
        info!("✅ EventBus, IsrAckTracker, and IsrTracker wired");

        // Step 4: Wire Raft dependencies (cluster mode only)
        self.wire_raft_dependencies(&mut produce_handler_inner, &isr_ack_tracker, &isr_tracker, metadata_store);

        // Step 5: WAL commit and failure callbacks
        self.setup_commit_callbacks(&produce_handler_inner, wal_manager);

        // Step 5b (HP-1.2): Attach hot text index if enabled
        if let Some(hot_idx) = self.init_hot_text_index() {
            produce_handler_inner.set_hot_text_index(hot_idx.clone());
            self.hot_text_index = Some(hot_idx);
        }

        // Step 5c (HP-2.x): Create the hot vector index + shared batcher-handle
        // slot. The slot is empty for now — main.rs populates it once the
        // embedder has been constructed from env vars.
        if let Some((hot_vec_idx, slot)) = self.init_hot_vector_slot() {
            produce_handler_inner.set_hot_vector_batcher_slot(slot.clone());
            self.hot_vector_index = Some(hot_vec_idx);
            self.hot_vector_batcher_slot = Some(slot);
        }

        // Step 6: Finalize and start background tasks
        let (produce_handler_base, wal_handler) = self.finalize_produce_handler(produce_handler_inner, wal_manager).await;

        // A topic's cached settings (searchable, throttle, what the hot vector
        // path embeds) follow each catalog change of a topic at once.
        if let Some(catalog) = &self.cluster_catalog {
            let mut changes = catalog.subscribe();
            let handler = produce_handler_base.clone();
            tokio::spawn(async move {
                use chronik_common::metadata::catalog::CatalogChange;
                loop {
                    match changes.recv().await {
                        Ok(CatalogChange::TopicCreated(_))
                        | Ok(CatalogChange::TopicConfigChanged(_))
                        | Ok(CatalogChange::TopicDeleted(_))
                        | Ok(CatalogChange::Reset)
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            handler.topic_configs_changed()
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                }
            });
        }

        // Store all components
        self.produce_handler_base = Some(produce_handler_base);
        self.wal_produce_handler = Some(wal_handler);
        self.isr_ack_tracker = Some(isr_ack_tracker);
        self.isr_tracker = Some(isr_tracker);

        info!("✅ ProduceHandler initialized with all dependencies and wiring");
        Ok(())
    }

    /// HP-1.2: Initialize the hot text index if enabled by env.
    ///
    /// Controlled by `CHRONIK_HOT_TEXT_ENABLED` (default: true). When enabled,
    /// spawns a background commit timer that flips in-memory buffer visibility
    /// on `CHRONIK_HOT_TEXT_COMMIT_INTERVAL_MS` (default: 100ms).
    ///
    /// No disk I/O — Tantivy RAMDirectory only.
    fn init_hot_text_index(
        &self,
    ) -> Option<Arc<chronik_search::hot_text_index::HotTextIndex>> {
        use chronik_search::hot_text_index::{HotTextConfig, HotTextIndex};

        let enabled = std::env::var("CHRONIK_HOT_TEXT_ENABLED")
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true);
        if !enabled {
            info!("HotTextIndex disabled via CHRONIK_HOT_TEXT_ENABLED=false");
            return None;
        }

        let commit_interval_ms = std::env::var("CHRONIK_HOT_TEXT_COMMIT_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(100);
        let max_docs = std::env::var("CHRONIK_HOT_TEXT_MAX_DOCS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100_000);
        let heap_bytes = std::env::var("CHRONIK_HOT_TEXT_WRITER_HEAP_BYTES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(15_000_000);

        // Records no archive covers yet are kept past `max_docs` (the hot index
        // is the only place they can be searched) up to this memory bound.
        let hard_max_docs = std::env::var("CHRONIK_HOT_TEXT_HARD_MAX_DOCS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| HotTextConfig::default_hard_max(max_docs))
            .max(max_docs);

        let burst_threads = std::env::var("CHRONIK_HOT_TEXT_BURST_WRITER_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(HotTextConfig::default().burst_writer_threads);
        let idx = Arc::new(HotTextIndex::new(HotTextConfig {
            writer_heap_bytes: heap_bytes,
            max_docs_per_partition: max_docs,
            hard_max_docs_per_partition: hard_max_docs,
            burst_writer_heap_bytes: std::env::var("CHRONIK_HOT_TEXT_BURST_WRITER_HEAP_BYTES")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(HotTextConfig::default().burst_writer_heap_bytes),
            max_burst_writers: std::env::var("CHRONIK_HOT_TEXT_MAX_BURST_WRITERS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or_else(|| HotTextConfig::default_max_burst_writers(burst_threads)),
            burst_writer_threads: burst_threads,
            busy_commit_ticks: std::env::var("CHRONIK_HOT_TEXT_BUSY_COMMIT_TICKS")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(HotTextConfig::default().busy_commit_ticks),
            busy_docs_per_tick: std::env::var("CHRONIK_HOT_TEXT_BUSY_DOCS_PER_TICK")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(HotTextConfig::default().busy_docs_per_tick),
            merge_max_docs: std::env::var("CHRONIK_HOT_TEXT_MERGE_MAX_DOCS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(HotTextConfig::default().merge_max_docs),
            commit_interval_ms,
            ..HotTextConfig::default()
        }));

        // Background commit timer — in-memory visibility flip, no disk writes.
        let _handle = Arc::clone(&idx)
            .start_commit_timer(std::time::Duration::from_millis(commit_interval_ms));

        info!(
            "✅ HotTextIndex enabled — commit_interval={}ms, max_docs/partition={} (unarchived kept up to {}), heap={}B",
            commit_interval_ms, max_docs, hard_max_docs, heap_bytes
        );
        Some(idx)
    }

    /// HP-2.x: Initialize the hot vector index and shared batcher-handle slot.
    ///
    /// The index itself is created here so it can be wired into the
    /// `ProduceHandler` (for later enqueue via the `OnceLock` slot),
    /// `WalIndexer` (to reuse its vectors, and evict them once its vector
    /// index holds them), and the unified API (for query-time hot+cold
    /// merge). The batcher is started in `main.rs`, which sets the
    /// `OnceLock` once it has the handle.
    ///
    /// Controlled by `CHRONIK_HOT_VECTOR_ENABLED` (default: true).
    fn init_hot_vector_slot(
        &self,
    ) -> Option<(
        Arc<chronik_columnar::hot_vector_index::HotVectorIndex>,
        Arc<std::sync::OnceLock<chronik_columnar::hot_vector_batcher::MicroBatcherHandle>>,
    )> {
        use chronik_columnar::hot_vector_index::{
            HotDistanceMetric, HotVectorConfig, HotVectorIndex,
        };

        let enabled = std::env::var("CHRONIK_HOT_VECTOR_ENABLED")
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true);
        if !enabled {
            info!("HotVectorIndex disabled via CHRONIK_HOT_VECTOR_ENABLED=false");
            return None;
        }

        let max_vectors = std::env::var("CHRONIK_HOT_VECTOR_MAX_VECTORS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50_000);
        let hard_max_vectors = std::env::var("CHRONIK_HOT_VECTOR_HARD_MAX_VECTORS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_vectors.saturating_mul(10))
            .max(max_vectors);
        // Metric is fixed to Cosine for Phase 2 first pass — matches OpenAI
        // text-embedding-3-* and the default VectorIndexConfig.
        let config = HotVectorConfig {
            max_vectors_per_partition: max_vectors,
            hard_max_vectors_per_partition: hard_max_vectors,
            metric: HotDistanceMetric::Cosine,
        };
        let idx = Arc::new(HotVectorIndex::new(config));
        // A partition holding as many vectors as the vector index lacks
        // asks the indexer to archive it now (as the hot text index does), so
        // the hard cap rarely has to drop one.
        idx.set_pressure_hook(Box::new(chronik_storage::wal_indexer::request_indexing));

        // Background trim timer: the hard cap, the memory bound.
        // Already spawned; dropping the handle detaches it.
        drop(Arc::clone(&idx).start_trim_timer(std::time::Duration::from_millis(250)));

        let slot = Arc::new(std::sync::OnceLock::new());
        info!(
            "✅ HotVectorIndex enabled — max_vectors/partition={}, hard max={}",
            max_vectors, hard_max_vectors
        );
        Some((idx, slot))
    }

    /// HP-1.5: Populate the hot text index from the WAL tail so it is not
    /// blind for the ~30s between server start and the first cold-path
    /// Tantivy commit.
    ///
    /// Reads up to `CHRONIK_HOT_TEXT_MAX_DOCS` recent WAL records per
    /// (searchable topic, partition) and inserts their entries. No disk I/O
    /// writes — only WAL reads. Errors are logged but non-fatal; startup
    /// continues even if warm-up fails.
    /// RP-3: rebuild each partition's leader-epoch history from the WAL.
    ///
    /// The history is derived from the log, so it lives only in memory and is
    /// empty after a restart — which would make this node answer every
    /// `OffsetForLeaderEpoch` with UNDEFINED and leave a returning replica no
    /// way to find its divergence point. Rebuilding it is therefore part of
    /// coming back up, not an optimisation.
    ///
    /// This scans each partition's WAL. It is bounded (indexed segments are
    /// reclaimed) but not free; Kafka keeps a `leader-epoch-checkpoint` file to
    /// avoid the scan entirely, which is the eventual answer if startup time
    /// becomes a problem.
    async fn warm_up_leader_epochs(&self) -> Result<()> {
        let Some(produce_handler) = self.produce_handler_base.as_ref() else {
            return Ok(());
        };
        let Some(wal_manager) = self.wal_manager.as_ref() else {
            return Ok(());
        };
        let Some(metadata_store) = self.metadata_store.as_ref() else {
            return Ok(());
        };

        use chronik_storage::CanonicalRecord;
        use chronik_wal::record::WalRecord;

        let epochs = produce_handler.leader_epochs();
        let start = std::time::Instant::now();

        // Enumerate from the WAL directory, not from metadata.
        //
        // This used to iterate `list_topics()`, which races metadata recovery:
        // if a topic was not in the catalog yet at this moment, its partition
        // was skipped, the epoch history stayed empty, and the follower then
        // skipped the RP-3.3 handshake entirely — silently, because the
        // completion line only printed when it warmed at least one partition.
        // Observed on a cluster: a returning node warmed nothing and never sent
        // an epoch query. The log on disk is what we are rebuilding from, so it
        // is also the right thing to enumerate.
        let _ = metadata_store; // kept for signature stability; no longer read here
        let mut partitions_warmed = 0usize;
        let mut transitions = 0usize;

        {
            for tp in wal_manager.get_partitions() {
                let (topic_name, partition) = (tp.topic.clone(), tp.partition);
                if topic_name.starts_with("__") {
                    continue; // Raft's own topics carry no partition epochs
                }
                let records = match wal_manager
                    .read_from(&topic_name, partition, 0, usize::MAX)
                    .await
                {
                    Ok(r) if !r.is_empty() => r,
                    _ => continue,
                };
                let before = epochs.snapshot(&topic_name, partition).len();
                let mut unstamped = 0usize;
                for wal_record in &records {
                    let WalRecord::V2 { flags, canonical_data, base_offset, .. } = wal_record;
                    let leader_epoch =
                        match CanonicalRecord::wal_payload_leader_epoch(*flags, canonical_data) {
                            Ok(e) => e,
                            Err(_) => continue,
                        };
                    // A batch without a leader epoch carries -1; observe_append
                    // ignores those rather than inventing an epoch 0 at their
                    // offset.
                    if leader_epoch < 0 {
                        unstamped += 1;
                    }
                    epochs.observe_append(&topic_name, partition, leader_epoch, *base_offset);
                }

                let after = epochs.snapshot(&topic_name, partition).len();
                if after > 0 {
                    partitions_warmed += 1;
                    transitions += after - before;
                } else if unstamped > 0 {
                    // Worth naming: a partition whose log carries no epochs
                    // cannot take part in truncation, so it will silently skip
                    // the RP-3.3 handshake for as long as that remains true.
                    debug!(
                        "leader-epoch warm-up: {}-{} has {} unstamped batch(es) and no epoch history",
                        topic_name, partition, unstamped
                    );
                }
            }
        }

        // Logged unconditionally. The previous version printed only when it
        // warmed something, so "warmed nothing" and "never ran" were the same
        // observation — which is how a returning replica silently skipped
        // truncation on a real cluster.
        info!(
            "Leader-epoch history rebuilt for {} partition(s), {} leadership transition(s), in {:?}",
            partitions_warmed, transitions, start.elapsed()
        );
        Ok(())
    }

    async fn warm_up_hot_text_index(&self) -> Result<()> {
        let Some(hot_idx) = self.hot_text_index.as_ref() else {
            return Ok(());
        };
        let wal_manager = self
            .wal_manager
            .as_ref()
            .context("wal_manager not initialized before warm-up")?;
        let metadata_store = self
            .metadata_store
            .as_ref()
            .context("metadata_store not initialized before warm-up")?;

        use chronik_common::txn::Fate;
        use chronik_search::hot_text_index::HotDoc;
        use chronik_storage::CanonicalRecord;
        use chronik_wal::record::WalRecord;

        let produce = self.produce_handler_base.clone();

        let max_docs = std::env::var("CHRONIK_HOT_TEXT_MAX_DOCS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100_000);

        let start = std::time::Instant::now();
        // What the archive covers decides what must be reloaded: every record
        // after it is searchable nowhere else. The catalogue loads in the
        // background; wait for it rather than take "no archive" for the truth
        // (which would reload up to the hard cap on every partition).
        let segment_index = self.wal_indexer.as_ref().map(|ix| ix.segment_index().clone());
        let catalogue_known = match &segment_index {
            Some(ix) => ix.wait_loaded(std::time::Duration::from_secs(60)).await,
            None => false,
        };
        if !catalogue_known {
            warn!("warm-up: archive catalogue not loaded; reloading the newest {} records per partition only", max_docs);
        }
        let topics = match metadata_store.list_topics().await {
            Ok(t) => t,
            Err(e) => {
                warn!("warm-up: failed to list topics: {}", e);
                return Ok(());
            }
        };

        let mut total_docs = 0usize;
        let mut partitions_warmed = 0usize;

        for topic_meta in topics {
            if !topic_meta.config.is_searchable() {
                continue;
            }
            let partition_count = topic_meta.config.partition_count as i32;
            for partition in 0..partition_count {
                let max_offset = match wal_manager
                    .get_max_offset_for_partition(&topic_meta.name, partition)
                    .await
                {
                    Ok(Some(m)) if m >= 0 => m,
                    Ok(_) => continue,
                    Err(e) => {
                        debug!(
                            topic = %topic_meta.name, partition,
                            "warm-up: get_max_offset failed: {}", e
                        );
                        continue;
                    }
                };

                // The newest `max_docs`, and everything no archive covers yet
                // (bounded by the hard cap, as at runtime).
                let archived_through = match (&segment_index, catalogue_known) {
                    (Some(ix), true) => ix
                        .get_segments_for_partition(&topic_meta.name, partition)
                        .await
                        .ok()
                        .and_then(|segs| segs.iter().map(|s| s.max_offset).max()),
                    _ => None,
                };
                let start_offset = hot_warm_up_start(
                    max_offset,
                    max_docs,
                    hot_idx.hard_max_docs(),
                    catalogue_known.then_some(archived_through),
                );
                let limit = (max_offset + 1 - start_offset).max(0) as usize;
                let records = match wal_manager
                    .read_from(&topic_meta.name, partition, start_offset, limit)
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        debug!(
                            topic = %topic_meta.name, partition,
                            "warm-up: read_from failed: {}", e
                        );
                        continue;
                    }
                };

                // The index holds what a `read_committed` consumer is given
                // (`committed_gate`): no transaction marker, no record of an
                // aborted transaction, and from the first open transaction on
                // the batches wait for it to end, as those produced now do.
                let mut docs: Vec<HotDoc> = Vec::new();
                let mut hidden: Vec<(i64, i64)> = Vec::new();
                let mut waiting: Vec<CanonicalRecord> = Vec::new();
                for wal_record in &records {
                    match wal_record {
                        WalRecord::V2 { flags, canonical_data, .. } => {
                            let mut canonical = match CanonicalRecord::from_wal_payload(*flags, canonical_data) {
                                Ok(c) => c,
                                Err(_) => continue,
                            };
                            // A batch straddling the start brings records before it.
                            canonical.records.retain(|r| r.offset >= start_offset);
                            let Some(first) = canonical.records.first().map(|r| r.offset) else { continue };
                            let fate = match (&produce, waiting.is_empty()) {
                                (_, false) => Fate::Undecided,
                                (Some(produce), true) => produce.transaction_index().fate_at(
                                    &topic_meta.name,
                                    partition,
                                    canonical.producer_id,
                                    canonical.is_transactional,
                                    canonical.is_control,
                                    first,
                                ),
                                (None, true) if canonical.is_control => Fate::Hidden,
                                (None, true) => Fate::Visible,
                            };
                            match fate {
                                Fate::Visible => docs.extend(HotDoc::of_batch(canonical)),
                                Fate::Hidden => hidden.push((first, canonical.last_offset())),
                                Fate::Undecided => waiting.push(canonical),
                            }
                        }
                    }
                }

                let doc_count = docs.len();
                hot_idx.set_value_text_indexed(&topic_meta.name, topic_meta.config.is_value_text_indexed());
                if !docs.is_empty() {
                    if let Err(e) = hot_idx
                        .add_batch(&topic_meta.name, partition, &docs)
                        .await
                    {
                        warn!(
                            topic = %topic_meta.name, partition,
                            "warm-up: hot add_batch failed: {}", e
                        );
                        continue;
                    }
                }
                // After the add: a reloaded record below the watermark would
                // otherwise read as a stale watermark and erase it.
                if let Some(archived) = archived_through {
                    hot_idx.note_archived(&topic_meta.name, partition, archived);
                }
                for (first, last) in hidden {
                    if archived_through.is_none_or(|archived| last > archived) {
                        hot_idx.note_hidden(&topic_meta.name, partition, first, last);
                    }
                }
                if !docs.is_empty() {
                    if let Err(e) = hot_idx.commit(&topic_meta.name, partition).await {
                        warn!(
                            topic = %topic_meta.name, partition,
                            "warm-up: hot commit failed: {}", e
                        );
                        continue;
                    }
                }
                if let Some(produce) = &produce {
                    for batch in waiting {
                        produce.shadow_recovered_batch(&topic_meta.name, partition, batch);
                    }
                }
                if doc_count == 0 {
                    continue;
                }

                total_docs += doc_count;
                partitions_warmed += 1;
            }
        }

        info!(
            docs = total_docs,
            partitions = partitions_warmed,
            duration_ms = start.elapsed().as_millis() as u64,
            "✅ HotTextIndex warm-up complete (HP-1.5)"
        );
        Ok(())
    }

    /// Helper: Build ProduceHandler configuration
    fn create_produce_handler_config(&self, storage_config: &IngestStorageConfig) -> ProduceHandlerConfig {
        let flush_profile = ProduceFlushProfile::auto_select();

        ProduceHandlerConfig {
            node_id: self.config.node_id,
            storage_config: storage_config.clone(),
            enable_idempotence: true,
            request_timeout_ms: 120000,
            buffer_memory: flush_profile.buffer_memory(),
            auto_create_topics_enable: self.config.auto_create_topics,
            num_partitions: self.config.num_partitions,
            default_replication_factor: self.config.replication_factor,
            // RP-1.3: how many ACKs `acks=all` waits for, the leader's included.
            // Single-node has no cluster config and no followers, so 1 is both
            // correct and unchanged behaviour there.
            min_insync_replicas: self
                .config
                .cluster_config
                .as_ref()
                .map(|c| c.min_insync_replicas)
                .unwrap_or(1),
            flush_profile,
        }
    }

    /// Helper: Wire Raft-related dependencies to ProduceHandler
    ///
    /// RP-4: there is no data-push manager to wire any more. Followers fetch
    /// (RP-2.4); the leader does not push. Metadata keeps its own manager from
    /// stage 6 and is unaffected.
    fn wire_raft_dependencies(
        &self,
        produce_handler: &mut crate::produce_handler::ProduceHandler,
        _isr_ack_tracker: &Arc<crate::isr_ack_tracker::IsrAckTracker>,
        _isr_tracker: &Arc<crate::isr_tracker::IsrTracker>,
        _metadata_store: &Arc<dyn MetadataStore>,
    ) {
        if let Some(catalog) = self.cluster_catalog.as_ref() {
            produce_handler.set_raft_cluster(Arc::clone(catalog));
        }
        info!("✅ Pull replication: followers fetch from the leader; nothing is pushed");
    }

    /// Helper: the WAL commit and failure callbacks. A commit wakes parked
    /// follower fetches and raises the partition's watermark; producers wait
    /// for their own commit receipt, so nothing here answers a client.
    fn setup_commit_callbacks(
        &self,
        produce_handler: &crate::produce_handler::ProduceHandler,
        wal_manager: &Arc<WalManager>,
    ) {
        let partition_states = produce_handler.partition_states.clone();
        let commit_notify = Arc::clone(&self.append_notify);
        let commit_callback: chronik_wal::group_commit::CommitCallback = Arc::new(
            move |topic: &str, partition: i32, _min_offset: i64, max_offset: i64| {
                // A parked follower fetch is waiting for exactly this moment.
                //
                // The produce path signals on append, which is when the record
                // gets its offset — but a follower is served from the durable
                // end (`readable_end_offset`), so waking it before the commit
                // only has it look, find nothing new, and park again. This is
                // the wake that has something behind it.
                if let Some(notify) = commit_notify.get(&(topic.to_string(), partition)) {
                    notify.notify_waiters();
                }

                // Update in-memory high watermark (fast, O(1), stays synchronous)
                let new_watermark = max_offset + 1;
                if let Some(state) = partition_states.get(&(topic.to_string(), partition)) {
                    // Raises the log end with it. On a follower this callback is
                    // the *only* thing that moved the watermark, and it ran
                    // ahead of the replication path that moves the log end —
                    // which then found the watermark already high enough and
                    // skipped. See `PartitionState::raise_watermark`.
                    state.raise_watermark(new_watermark.max(0) as u64);
                    debug!("✅ WAL_CALLBACK: Updated high watermark {}-{} = {}", topic, partition, new_watermark);
                }
            }
        );

        wal_manager.group_commit_wal().set_commit_callback(commit_callback);
        wal_manager
            .group_commit_wal()
            .set_failure_callback(crate::wal_integration::halt_on_wal_failure("message"));
    }

    /// Helper: Finalize ProduceHandler - wrap in Arc and start background tasks
    async fn finalize_produce_handler(
        &self,
        produce_handler_inner: crate::produce_handler::ProduceHandler,
        wal_manager: &Arc<WalManager>,
    ) -> (Arc<crate::produce_handler::ProduceHandler>, Arc<WalProduceHandler>) {
        let produce_handler_base = Arc::new(produce_handler_inner);

        // Start background tasks
        produce_handler_base.clone().start_metadata_event_listener();
        produce_handler_base.start_background_tasks().await;
        info!("✅ ProduceHandler background tasks started");

        // Wrap with WalProduceHandler for backward compatibility
        let wal_handler = Arc::new(WalProduceHandler::new_passthrough(
            wal_manager.clone(),
            produce_handler_base.clone(),
        ));

        (produce_handler_base, wal_handler)
    }

    /// Stage 10: WAL recovery and watermark restoration
    /// Complexity: < 25 (orchestrates recovery using extracted helpers)
    async fn recover_wal_watermarks(&mut self) -> Result<()> {
        info!("Stage 10: Recovering WAL watermarks");

        let produce_handler_base = self.produce_handler_base.as_ref()
            .context("produce_handler_base not initialized")?;
        let wal_manager = self.wal_manager.as_ref()
            .context("wal_manager not initialized")?;
        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;

        // Leader-epoch history first: the WAL warm-up later adds only what the
        // WAL still holds, and records the indexer archived took their epochs
        // with them. The checkpoint is what remembers those.
        let epoch_dir = PathBuf::from(format!("{}/leader-epochs", self.config.data_dir));
        match produce_handler_base.leader_epochs().enable_checkpoints(epoch_dir.clone()) {
            Ok(loaded) => info!("Leader-epoch checkpoints loaded for {} partition(s) from {:?}", loaded, epoch_dir),
            Err(e) => warn!(
                "Leader-epoch checkpoints unavailable at {:?}: {}. Epoch history will be rebuilt from \
                 the WAL only, and lost for archived records on every restart.",
                epoch_dir, e
            ),
        }

        // Transactions of the archived log first; the WAL replay below adds
        // what the WAL still holds.
        let seeded = produce_handler_base.seed_archived_transactions().await;
        if seeded > 0 {
            info!("Transaction state of the archived log loaded for {} partition(s)", seeded);
        }

        // First boot after a restore from the object store: where each
        // partition continues, before anything reads its offsets.
        let data_dir = PathBuf::from(&self.config.data_dir);
        if let Some(floors) = crate::offset_reserve::restored_floors(&data_dir).context("restored offset reserves")? {
            produce_handler_base
                .continue_after_restore(&floors)
                .await
                .map_err(|e| anyhow::anyhow!("continuing the partitions after the restore: {e}"))?;
            crate::offset_reserve::clear_restored_floors(&data_dir)?;
        }

        // Replay WAL to restore high watermarks after crash
        let recovered_partitions = wal_manager.get_partitions();
        if !recovered_partitions.is_empty() {
            Self::recover_partitions_from_wal(produce_handler_base, wal_manager, &recovered_partitions).await;
            // Rebuild the read_committed transaction index from the WAL tail so an
            // open (produced-but-not-committed) transaction that was interrupted by a
            // crash keeps its records below the Last Stable Offset — i.e. invisible to
            // read_committed — instead of leaking as if committed. Bounded + best-effort.
            Self::rebuild_transaction_index_from_wal(produce_handler_base, wal_manager, &recovered_partitions).await;
        } else {
            // WAL is empty - restore from metadata store instead
            Self::recover_partitions_from_metadata(produce_handler_base, metadata_store).await;
        }

        info!("✅ WAL watermark recovery complete");
        Ok(())
    }

    /// Helper: Recover partitions from WAL records
    /// v2.4.1: Uses get_max_offset_for_partition instead of loading all records with usize::MAX.
    /// This reduces memory from ~1.5GB per partition to ~120MB (reads only last segment file,
    /// skips canonical_data). Critical for large datasets (43.9M+ records) where loading
    /// all WAL records caused OOM during startup.
    async fn recover_partitions_from_wal(
        produce_handler: &Arc<crate::produce_handler::ProduceHandler>,
        wal_manager: &Arc<WalManager>,
        partitions: &[chronik_wal::manager::TopicPartition],
    ) {
        info!("Replaying WAL to restore high watermarks for {} partitions...", partitions.len());

        for tp in partitions {
            match wal_manager.get_max_offset_for_partition(&tp.topic, tp.partition).await {
                Ok(Some(max_offset)) => {
                    let high_watermark = (max_offset + 1) as u64;
                    match produce_handler.restore_partition_state(&tp.topic, tp.partition, high_watermark).await {
                        Ok(_) => info!("Restored {}-{}: high watermark = {}",
                                      tp.topic, tp.partition, high_watermark),
                        Err(e) => warn!("Failed to restore partition state for {}-{}: {}", tp.topic, tp.partition, e),
                    }
                }
                Ok(None) => {} // No records, nothing to restore
                Err(e) => warn!("Failed to read WAL for {}-{}: {}", tp.topic, tp.partition, e),
            }
        }
        info!("WAL replay complete");
    }

    /// Rebuild the per-partition `read_committed` transaction index by replaying the
    /// tail of each partition's WAL.
    ///
    /// The transaction index (open transactions → LSO cap, aborted transactions →
    /// aborted list) is in-memory, so a crash would otherwise reset it to "nothing
    /// open" and a transaction that was produced-but-never-committed before the crash
    /// would leak to `read_committed` consumers as if committed. Replaying the WAL
    /// reconstructs the state deterministically from the log: a transactional data
    /// batch opens a transaction (records its first offset), a COMMIT marker closes
    /// it, an ABORT marker closes and records it. What remains open after replay caps
    /// the LSO exactly as Kafka does.
    ///
    /// Bounded: only the trailing `CHRONIK_TXN_INDEX_REBUILD_WINDOW` offsets (default
    /// 1,000,000) per partition are scanned. Realistic open transactions live at the
    /// very tail, so this recovers them while keeping startup cost proportional. A
    /// transaction left open for longer than the window is not reconstructed (a full
    /// coordinator would have timed it out and written an ABORT); this is a
    /// best-effort safety net, not a substitute for transaction-timeout recovery.
    /// A partition of a topic with a store derived from the log is the exception:
    /// its WAL keeps the segments an open transaction has records in, so it is
    /// read from where the archived state ends (`replay_transactions_before`).
    ///
    /// The same pass rebuilds each producer's last sequence per partition, so a
    /// resend of a batch written before the restart is answered as a duplicate
    /// instead of being written twice. A producer whose last batch lies before
    /// the window is unknown, as after Kafka's producer expiry.
    async fn rebuild_transaction_index_from_wal(
        produce_handler: &Arc<crate::produce_handler::ProduceHandler>,
        wal_manager: &Arc<WalManager>,
        partitions: &[chronik_wal::manager::TopicPartition],
    ) {
        let window = crate::produce_handler::log_state_rebuild_window();

        let txn_index = produce_handler.transaction_index();
        let mut open_total = 0usize;
        let mut aborted_total = 0usize;

        for tp in partitions {
            let max_offset = match wal_manager.get_max_offset_for_partition(&tp.topic, tp.partition).await {
                Ok(Some(m)) if m >= 0 => m,
                _ => continue,
            };
            let start_offset = (max_offset + 1).saturating_sub(window as i64).max(0);
            // A WAL that reaches back further than the window (segments kept
            // for an open transaction): its transactions first.
            produce_handler.replay_transactions_before(&tp.topic, tp.partition, start_offset).await;
            let records = match wal_manager.read_from(&tp.topic, tp.partition, start_offset, window).await {
                Ok(r) => r,
                Err(e) => {
                    debug!(topic = %tp.topic, partition = tp.partition,
                           "txn-index rebuild: read_from failed: {}", e);
                    continue;
                }
            };

            for wal_record in &records {
                // Producer sequences, so a resend of a batch already in the
                // log is recognised after the restart.
                if let Some(batch) = crate::produce_handler::LogProducerBatch::from_wal_record(wal_record) {
                    produce_handler.observe_producer_batch(&tp.topic, tp.partition, batch).await;
                }
                txn_index.apply_wal_record(&tp.topic, tp.partition, wal_record);
            }

            let hwm = (max_offset + 1) as i64;
            let lso = txn_index.last_stable_offset(&tp.topic, tp.partition, hwm);
            if lso < hwm {
                open_total += 1;
                info!("txn-index rebuild: {}-{} has open transaction(s), LSO={} (HWM={})",
                      tp.topic, tp.partition, lso, hwm);
            }
            aborted_total += txn_index.aborted_below(&tp.topic, tp.partition, hwm).len();
        }

        if open_total > 0 || aborted_total > 0 {
            info!("Transaction index rebuilt from WAL: {} partition(s) with open transactions, {} aborted transaction(s) recorded",
                  open_total, aborted_total);
        } else {
            debug!("Transaction index rebuild: no open/aborted transactions found in WAL tail");
        }
    }

    /// Helper: Recover partitions from metadata store (fallback when WAL is empty)
    async fn recover_partitions_from_metadata(
        produce_handler: &Arc<crate::produce_handler::ProduceHandler>,
        metadata_store: &Arc<dyn MetadataStore>,
    ) {
        info!("WAL is empty, attempting to restore partition states from metadata store...");

        let topics = match metadata_store.list_topics().await {
            Ok(t) => t,
            Err(e) => {
                warn!("Failed to list topics from metadata store: {}", e);
                return;
            }
        };

        for topic_meta in topics {
            let partition_count = topic_meta.config.partition_count as i32;
            for partition_id in 0..partition_count {
                Self::restore_partition_from_metadata(produce_handler, metadata_store, &topic_meta.name, partition_id).await;
            }
        }
        info!("Metadata store recovery complete");
    }

    /// Helper: Restore single partition from metadata store
    async fn restore_partition_from_metadata(
        produce_handler: &Arc<crate::produce_handler::ProduceHandler>,
        metadata_store: &Arc<dyn MetadataStore>,
        topic: &str,
        partition_id: i32,
    ) {
        match metadata_store.get_partition_offset(topic, partition_id as u32).await {
            Ok(Some((high_watermark, _log_start_offset))) if high_watermark > 0 => {
                match produce_handler.restore_partition_state(topic, partition_id, high_watermark as u64).await {
                    Ok(_) => info!("Restored {}-{} from metadata store: high watermark = {}", topic, partition_id, high_watermark),
                    Err(e) => warn!("Failed to restore partition state from metadata for {}-{}: {}", topic, partition_id, e),
                }
            }
            Ok(_) => {} // No offset data or hwm=0, nothing to restore
            Err(e) => warn!("Failed to get partition offset from metadata for {}-{}: {}", topic, partition_id, e),
        }
    }

    /// Stage 11: Initialize FetchHandler
    /// Complexity: < 10 (simple creation with dependencies)
    async fn init_fetch_handler(&mut self) -> Result<()> {
        info!("Stage 11: Initializing FetchHandler");

        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let object_store = self.object_store.as_ref()
            .context("object_store not initialized")?;
        let wal_manager = self.wal_manager.as_ref()
            .context("wal_manager not initialized")?;
        let produce_handler_base = self.produce_handler_base.as_ref()
            .context("produce_handler_base not initialized")?;

        // Create FetchHandler with WAL and ProduceHandler integration
        // FetchHandler needs ProduceHandler to get the real-time high watermark
        let mut fetch_handler = FetchHandler::new_with_wal(
            metadata_store.clone(),
            object_store.clone(),
            wal_manager.clone(),
            produce_handler_base.clone(),
        );

        // RP-2.1: follower fetches report replication progress. Cluster mode only
        // — there is no ISR tracker in single-node, and no followers to report.
        if let Some(ref isr_tracker) = self.isr_tracker {
            fetch_handler.set_isr_tracker(isr_tracker.clone());
        }

        // RP-2.3: under pull, a follower's fetch offset is what releases an
        // `acks=all` producer — there is no ACK frame to do it.
        if let Some(ref isr_ack_tracker) = self.isr_ack_tracker {
            fetch_handler.set_isr_ack_tracker(isr_ack_tracker.clone());
        }
        fetch_handler.set_append_notify(Arc::clone(&self.append_notify));

        // RP-2.3: consumers see only what the in-sync set holds. Unconditional
        // since RP-4 — follower positions are their own fetch offsets, which
        // cannot be stale without the follower having stopped, in which case it
        // leaves ISR and stops constraining the watermark.
        fetch_handler.set_hw_from_isr(true);

        self.fetch_handler = Some(Arc::new(fetch_handler));

        info!("✅ FetchHandler initialized");
        Ok(())
    }

    /// Stage 12: Initialize KafkaProtocolHandler
    /// Complexity: < 15 (final assembly of all handlers)
    async fn init_kafka_handler(&mut self) -> Result<()> {
        info!("Stage 12: Initializing KafkaProtocolHandler");

        let produce_handler_base = self.produce_handler_base.as_ref()
            .context("produce_handler_base not initialized")?;
        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let object_store = self.object_store.as_ref()
            .context("object_store not initialized")?;
        let fetch_handler = self.fetch_handler.as_ref()
            .context("fetch_handler not initialized")?;
        let wal_handler = self.wal_produce_handler.as_ref()
            .context("wal_produce_handler not initialized")?;

        // Initialize Kafka protocol handler with all components
        // WAL is MANDATORY - no longer optional
        let kafka_handler = Arc::new(KafkaProtocolHandler::new(
            produce_handler_base.clone(),
            metadata_store.clone(),
            object_store.clone(),
            fetch_handler.clone(),
            wal_handler.clone(),  // WAL is mandatory, not optional
            self.config.node_id,
            self.config.advertised_host.clone(),
            self.config.advertised_port,
            self.config.num_partitions,  // Pass default partition count from config
            self.config.replication_factor,
        ).await?);

        // Groups and transactional ids are coordinated by the catalog leader once
        // every node supports catalog offsets.
        if let Some(catalog) = self.cluster_catalog.as_ref() {
            kafka_handler.set_group_coordination(Arc::new(
                crate::catalog_metadata_store::CatalogCoordination::new(catalog.clone()),
            ));
        }
        self.kafka_handler = Some(kafka_handler);

        info!("✅ KafkaProtocolHandler initialized");
        Ok(())
    }

    /// Stage 13: Initialize WalIndexer background task
    /// Complexity: < 15 (configuration and task startup)
    async fn init_wal_indexer(&mut self) -> Result<()> {
        info!("Stage 13: Initializing WAL Indexer for background indexing");

        let object_store = self.object_store.as_ref()
            .context("object_store not initialized")?;
        let wal_handler = self.wal_produce_handler.as_ref()
            .context("wal_produce_handler not initialized")?;
        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let storage_config = self.storage_config.as_ref()
            .context("storage_config not initialized")?;

        // v2.2.23: Read S3 upload configuration from environment variables
        // These follow the local-first design: S3 upload is opt-in
        let columnar_use_object_store = std::env::var("CHRONIK_COLUMNAR_USE_OBJECT_STORE")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);
        let columnar_s3_prefix = std::env::var("CHRONIK_COLUMNAR_S3_PREFIX")
            .unwrap_or_else(|_| "columnar".to_string());
        let columnar_keep_local = std::env::var("CHRONIK_COLUMNAR_KEEP_LOCAL")
            .map(|v| v.to_lowercase() != "false")
            .unwrap_or(true); // Default: keep local copies

        // If object storage is enabled for columnar, use the same config as Tantivy indexes
        // but with a different prefix. Users can override with separate bucket via
        // CHRONIK_COLUMNAR_S3_BUCKET environment variable in the future if needed.
        let columnar_object_store = if columnar_use_object_store {
            Some(storage_config.object_store_config.clone())
        } else {
            None
        };

        let indexer_config = WalIndexerConfig {
            interval_secs: self.config.wal_indexing_interval_secs,
            min_segment_age_secs: 10,
            max_segments_per_run: 100,
            segment_pause_ms: std::env::var("CHRONIK_WAL_INDEXER_SEGMENT_PAUSE_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0),
            // Reclaiming WAL space after indexing. Off by env for tests that
            // need the WAL to stay put — RP-3.3's divergence test cannot observe
            // a truncation of records the indexer has already archived away.
            delete_after_index: std::env::var("CHRONIK_WAL_DELETE_AFTER_INDEX")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true),
            object_store: storage_config.object_store_config.clone(),
            // A relative key: the data directory used to be prefixed, which put
            // this node's local path into every archive key (in a bucket too,
            // and nested under the local segments root).
            index_base_path: crate::metadata_dr::SEARCH_ARCHIVES.to_string(),
            parallel_indexing: false, // Start with serial processing
            max_concurrent_tasks: 4,
            segment_index_path: Some(PathBuf::from(&self.config.data_dir).join(crate::metadata_dr::SEARCH_CATALOGUE_FILE)),
            segment_index_auto_save: true,
            stale_segment_seal_secs: 30, // v2.2.16: Seal stale segments after 30s idle
            columnar_base_path: format!("{}/columnar", self.config.data_dir), // v2.2.21: Parquet files
            columnar_use_object_store, // v2.2.23: Enable S3 upload for Parquet files
            columnar_object_store, // v2.2.23: Object store config for Parquet files
            columnar_s3_prefix, // v2.2.23: Prefix for Parquet files in object storage
            columnar_keep_local, // v2.2.23: Keep local copy of Parquet files
            vector_base_path: format!("{}/vectors", self.config.data_dir), // v2.2.22: Vector embeddings
            vector_snapshot_interval_secs: 300, // v2.2.22: Snapshot vector indexes every 5 minutes
        };

        let wal_manager = wal_handler.wal_manager().clone();

        // Segment records are this node's own state (its local metadata WAL), so
        // every node persists them; nothing is gated on catalog leadership.
        let is_leader_flag: Option<Arc<std::sync::atomic::AtomicBool>> = None;

        let wal_indexer = Arc::new(WalIndexer::new(
            indexer_config,
            wal_manager,
            object_store.clone(),
            metadata_store.clone(),
            is_leader_flag,
        ));

        // Wired before the first run, which starts at once: an archive it
        // built unannounced was counted again from the hot index until the
        // next archive of the partition, and its WAL segment could be deleted
        // before the followers had fetched it.
        if let Some(tracker) = self.isr_tracker.clone() {
            wal_indexer.set_replication_progress(tracker).await;
        }
        // The archives hold what a `read_committed` consumer is given: the
        // indexer asks the log's transaction index (restored in stage 10).
        if let Some(produce) = &self.produce_handler_base {
            wal_indexer.set_transaction_index(produce.transaction_index().clone());
        }
        if let Some(hot) = self.hot_text_index.clone() {
            wal_indexer
                .set_hot_archive_source(chronik_search::hot_text_index::HotTextArchiveSource::new(hot.clone()))
                .await;
            wal_indexer
                .set_cold_flush_listener(chronik_search::hot_text_index::HotTextColdFlushAdapter::new(hot))
                .await;
        }

        // Start the background indexing task
        wal_indexer.start().await
            .map_err(|e| anyhow::anyhow!("Failed to start WAL indexer: {}", e))?;

        info!("WAL Indexer started successfully (interval: {}s)", self.config.wal_indexing_interval_secs);
        info!("  Segment index will track Tantivy segments for future query optimization");

        // Embed archived records the vector indexes are missing: failed
        // seal-time embeds, and partitions this node received by repair.
        if let Some(fetch_handler) = self.fetch_handler.clone() {
            crate::vector_catchup::spawn(metadata_store.clone(), wal_indexer.clone(), fetch_handler.clone());
            // Write archived records Parquet is missing: ranges the pre-2.18.2
            // flush dropped as out of order, history from before columnar.enabled.
            crate::columnar_catchup::spawn(metadata_store.clone(), wal_indexer.clone(), fetch_handler);
        }

        // Topic retention over the archive (retention.ms / retention.bytes),
        // and archive cleanup below a DeleteRecords' log start.
        if let Some(produce) = self.produce_handler_base.clone() {
            let hot = crate::retention::HotIndexes { text: self.hot_text_index.clone(), vector: self.hot_vector_index.clone() };
            crate::retention::spawn(metadata_store.clone(), wal_indexer.clone(), produce.clone(), hot);
            // Every acknowledged record searchable: a gauge and a warning per gap.
            crate::search_coverage::spawn(crate::search_coverage::Coverage {
                metadata_store: metadata_store.clone(),
                wal_indexer: wal_indexer.clone(),
                produce: produce.clone(),
                hot: self.hot_text_index.clone(),
                node_id: self.config.node_id,
            });
            // Stored bytes per topic and layer (metrics, /_stats/topics,
            // DescribeLogDirs).
            let collector = Arc::new(crate::storage_stats::Collector {
                metadata_store: metadata_store.clone(),
                wal_indexer: wal_indexer.clone(),
                produce,
                wal_dir: PathBuf::from(&self.config.data_dir).join("wal"),
                node_id: self.config.node_id,
            });
            if let Some(kafka_handler) = self.kafka_handler.as_ref() {
                kafka_handler.set_log_dirs(crate::storage_stats::log_dirs_source(
                    collector.clone(),
                    PathBuf::from(&self.config.data_dir),
                ));
            }
            crate::storage_stats::spawn(collector);
        }

        // So a node counts its Tantivy archives as held (fetch falls back to them).
        if let Some(produce) = self.produce_handler_base.as_ref() {
            produce.attach_archive_index(wal_indexer.segment_index().clone());
        }
        // ... and serves them from there.
        if let Some(fetch_handler) = self.fetch_handler.as_ref() {
            fetch_handler.attach_archive_index(wal_indexer.segment_index().clone());
        }

        // Merge runs of small archives into larger ones, in the background
        // (CHRONIK_ARCHIVE_MERGE=false turns it off).
        chronik_storage::archive_merge::spawn(wal_indexer.object_store(), wal_indexer.segment_index().clone(), |pass| {
            chronik_monitoring::MetricsRecorder::record_archive_merge_pass(pass.runs() as u64)
        });
        // Merge each partition's small Parquet files, per time partition
        // (CHRONIK_COLUMNAR_MERGE=false turns it off).
        chronik_storage::parquet_merge::spawn(wal_indexer.clone(), |merges, files, bytes, backfilled| {
            chronik_monitoring::MetricsRecorder::record_columnar_merge(merges, files, bytes);
            chronik_monitoring::MetricsRecorder::record_columnar_backfill(backfilled);
        });
        // Rebuild archives found damaged (checksums), and scrub the local ones.
        chronik_storage::archive_health::spawn(wal_indexer.clone());

        self.wal_indexer = Some(wal_indexer);

        info!("✅ WAL Indexer initialized");
        Ok(())
    }

    /// Stage 14: Start disaster-recovery uploads (remote object stores only):
    /// this node's catalog and local metadata images, whenever they change.
    async fn init_metadata_uploader(&mut self) -> Result<()> {
        info!("Stage 14: Disaster-recovery metadata uploads");
        let storage_config = self.storage_config.as_ref()
            .context("storage_config not initialized")?;
        if !self.config.enable_metadata_dr {
            info!("Disaster-recovery uploads disabled by configuration");
            return Ok(());
        }
        if !crate::metadata_dr::is_remote(&storage_config.object_store_config) {
            info!("Disaster-recovery uploads off: the object store is local, on the same disk as the data");
            return Ok(());
        }
        // The shared prefix: a restore reads every node's images from there.
        let object_store = self.dr_object_store.clone().context("object_store not initialized")?;
        let catalog = self.cluster_catalog.clone().context("cluster catalog not initialized")?;
        let local = self.wal_metadata_store.clone().context("metadata store not initialized")?;
        let interval = std::time::Duration::from_secs(self.config.metadata_upload_interval_secs.max(1));
        let data_dir = self.data_dir.as_ref().context("data_dir not initialized")?;
        let incarnation = crate::metadata_dr::incarnation(data_dir).context("disaster-recovery incarnation")?;
        let uploader = crate::metadata_dr::spawn_uploader(
            Arc::clone(&object_store),
            catalog,
            local,
            self.config.node_id as u64,
            incarnation.clone(),
            interval,
        );
        // Single node: see `offset_reserve`.
        if let Some(produce_handler) = self.produce_handler_base.as_ref().filter(|_| self.config.cluster_config.is_none()) {
            let log_ends = Arc::clone(produce_handler);
            let reserve = crate::offset_reserve::OffsetReserve::spawn(
                object_store,
                self.config.node_id as u64,
                incarnation,
                Box::new(move |topic, partition| log_ends.log_end_if_held(topic, partition)),
            );
            produce_handler.attach_offset_reserve(Arc::clone(&reserve));
            uploader.attach_offset_reserve(reserve);
        }
        self.dr_uploader = Some(uploader);
        info!(
            "Disaster-recovery uploads every {}s to dr/catalog/ and dr/local/ in the object store; offset reserves in dr/offsets/",
            interval.as_secs()
        );
        Ok(())
    }

    /// Stage 16: Start follower-pull replication (RP-2.4).
    ///
    /// Cluster mode only. This is the sole data-replication mechanism as of
    /// RP-4 — there is no push path left to choose between.
    async fn init_replica_fetcher(&mut self) -> Result<()> {
        let Some(ref cluster_config) = self.config.cluster_config else {
            info!("Stage 16: single-node mode, nothing to replicate");
            return Ok(());
        };

        info!("Stage 16: Starting follower-pull replication");

        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let wal_manager = self.wal_manager.as_ref()
            .context("wal_manager not initialized")?;
        let produce_handler = self.produce_handler_base.as_ref()
            .context("produce_handler not initialized")?;

        // A follower fetches over the leader's *Kafka* port, not the WAL
        // replication port — the whole point of pull is that replication is an
        // ordinary Fetch.
        //
        // `replication` overrides which address that Fetch goes to, defaulting
        // to `kafka`. The two cannot be the same field: `kafka` is what the
        // cluster publishes to clients in Metadata responses, so using it for a
        // dedicated replication fabric advertises an address clients cannot
        // reach (RP-10).
        let peers: std::collections::HashMap<u64, String> = cluster_config
            .peers
            .iter()
            .filter(|peer| peer.id != cluster_config.node_id)
            .map(|peer| {
                let addr = peer.replication.clone().unwrap_or_else(|| peer.kafka.clone());
                if peer.replication.is_some() {
                    info!(
                        "Replicating from node {} over {} (clients use {})",
                        peer.id, addr, peer.kafka
                    );
                }
                (peer.id, addr)
            })
            .collect();

        if peers.is_empty() {
            warn!("Pull replication requested but no peers are configured — nothing to fetch from");
            return Ok(());
        }

        let fetcher = crate::replication::replica_fetcher::ReplicaFetcher::new(
            cluster_config.node_id,
            crate::replication::replica_fetcher::ReplicaFetcherConfig::from_env(),
            metadata_store.clone(),
            wal_manager.clone(),
            peers,
        )
        .with_produce_handler(produce_handler.clone());

        // A truncation must cut what the indexer archived, not only the WAL.
        let fetcher = match self.object_store.as_ref() {
            Some(store) => fetcher.with_archive(crate::replication::replica_fetcher::LocalArchive {
                store: store.clone(),
                index: self.wal_indexer.as_ref().map(|indexer| indexer.segment_index().clone()),
            }),
            None => {
                warn!(
                    "No object store: a follower truncation will cut only the WAL, and archived \
                     records above the cut stay servable"
                );
                fetcher
            }
        };

        // And the vectors embedded from the records it discards.
        let fetcher = match self.wal_indexer.as_ref() {
            Some(indexer) => fetcher.with_vectors(crate::replication::replica_fetcher::LocalVectors {
                index: indexer.vector_index_manager().clone(),
                hot: self.hot_vector_index.clone(),
            }),
            None => fetcher,
        };

        // Learn about new and reassigned partitions when they happen, not on the
        // next 10s tick. A follower that has not yet heard of a partition cannot
        // acknowledge writes to it, and `acks=all` blocks until it does.
        let fetcher = match self.metadata_event_bus.as_ref() {
            Some(bus) => fetcher.with_metadata_events(bus.clone()),
            None => {
                warn!(
                    "No metadata event bus: the replica fetcher will only notice new partitions \
                     on its {:?} refresh tick, and acks=all writes to a new topic will block until then",
                    crate::replication::replica_fetcher::ReplicaFetcherConfig::from_env().refresh_interval
                );
                fetcher
            }
        };

        fetcher.start();
        self.replica_fetcher = Some(fetcher);

        info!("✅ Follower-pull replication started (node {})", cluster_config.node_id);
        Ok(())
    }

    /// Stage 17: partition leader failover (RP-5).
    ///
    /// Independent of the replication mode. A partition whose leader dies must
    /// move to a live replica under push and pull alike — the measured failure
    /// that motivated this reproduced identically under both.
    ///
    /// Every node runs the controller; it acts only while it is the Raft
    /// leader, which is what stops two nodes handing the same partition to
    /// different replicas.
    async fn init_partition_failover(&mut self) -> Result<()> {
        let Some(ref cluster_config) = self.config.cluster_config else {
            debug!("Stage 17: single-node mode, no partition failover");
            return Ok(());
        };

        let Some(raft) = self.cluster_catalog.as_ref() else {
            warn!(
                "Stage 17: cluster mode without a cluster catalog — partition leader failover is \
                 DISABLED. A partition whose leader dies will stay unavailable."
            );
            return Ok(());
        };

        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;

        let controller = crate::partition_failover::PartitionFailoverController::new(
            cluster_config.node_id,
            raft.clone(),
            metadata_store.clone(),
        );
        controller.start();
        self.partition_failover = Some(controller);

        info!("✅ Partition leader failover active (node {})", cluster_config.node_id);
        Ok(())
    }

    /// Stage 18: publish the in-sync set (RP-5 fix).
    ///
    /// Failover elects from what this writes. Without it the in-sync set exists
    /// only in the partition leader's memory, so it vanishes at the moment it is
    /// needed — and failover falls back to electing whoever is merely reachable,
    /// which promoted a replica holding none of the partition and destroyed
    /// `acks=all`-acknowledged records.
    async fn init_isr_publisher(&mut self) -> Result<()> {
        let Some(ref cluster_config) = self.config.cluster_config else {
            debug!("Stage 18: single-node mode, nothing to keep in sync");
            return Ok(());
        };

        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let produce_handler = self.produce_handler_base.as_ref()
            .context("produce_handler not initialized")?;

        let Some(isr_tracker) = self.isr_tracker.as_ref() else {
            warn!(
                "Stage 18: no ISR tracker — the in-sync set will not be published, so a failover \
                 cannot tell a caught-up replica from a reachable one."
            );
            return Ok(());
        };

        let publisher = crate::isr_publisher::IsrPublisher::new(
            cluster_config.node_id,
            metadata_store.clone(),
            isr_tracker.clone(),
            produce_handler.clone(),
        );
        publisher.start();
        self.isr_publisher = Some(publisher);

        info!("✅ In-sync set publication active (node {})", cluster_config.node_id);
        Ok(())
    }

    /// Purge what this node holds for a topic once its deletion is applied
    /// here — on every node, not only the one that served DeleteTopics.
    ///
    /// The archive matters most: the fetch tier serves it, and the watermark
    /// is read from it, so a topic recreated under the same name would start
    /// at the old topic's end and serve the old topic's records. Before this,
    /// nothing removed it at all; only the WAL was cleaned, and on other nodes
    /// only after several indexer passes.
    fn init_topic_deletion_cleanup(&self) {
        let (Some(metadata), Some(store), Some(wal_manager), Some(produce_handler)) = (
            self.wal_metadata_store.clone(),
            self.object_store.clone(),
            self.wal_manager.clone(),
            self.produce_handler_base.clone(),
        ) else {
            warn!("Topic deletion cleanup not wired: a deleted topic's archive will outlive it");
            return;
        };
        let purge = crate::deleted_topics::TopicPurge {
            store,
            index: self.wal_indexer.as_ref().map(|indexer| indexer.segment_index().clone()),
            wal_manager,
            produce_handler,
            vectors: self.wal_indexer.as_ref().map(|indexer| indexer.vector_index_manager().clone()),
            columnar: self.wal_indexer.clone(),
            metadata: metadata.clone(),
        };
        // Writers and readers of a topic wait while this node purges it, so a
        // topic created again under the name is not touched before (see
        // `topic_purges`).
        let purges = self.cluster_catalog.as_ref().map(|c| c.topic_purges());
        if let (Some(purges), Some(handler)) = (&purges, &self.produce_handler_base) {
            handler.attach_topic_purges(purges.clone());
        }
        let runtime = tokio::runtime::Handle::current();

        let on_delete = purge.clone();
        let bus = self.metadata_event_bus.clone();
        metadata.on_topic_deleted(Arc::new(move |topic: String| {
            let purge = on_delete.clone();
            let bus = bus.clone();
            // Taken here, before the bridge releases the deletion it handles.
            let held = purges.as_ref().map(|p| p.purging(&topic));
            runtime.spawn(async move {
                purge.purge_topic(&topic).await;
                drop(held);
                // The replica fetcher left a topic created again under the
                // name out of its plan while this ran: plan again.
                if let Some(bus) = bus {
                    bus.publish(crate::metadata_events::MetadataEvent::TopicCreated);
                }
            });
        }));
        info!("✅ Topic deletion cleanup wired (archive, WAL, offsets, epochs)");

        // Topics deleted before this cleanup existed left their archives;
        // the sweep removes what the catalog no longer knows.
        if let Some(catalog_store) = self.metadata_store.clone() {
            let catalog = self.cluster_catalog.clone();
            let caught_up: Arc<dyn Fn() -> bool + Send + Sync> =
                Arc::new(move || catalog.as_ref().is_none_or(|c| c.is_caught_up()));
            // Copies are moved away only in a cluster.
            let node_id = self.config.cluster_config.as_ref().map(|_| self.config.node_id as i32);
            crate::deleted_topics::start_sweep(purge, catalog_store, caught_up, node_id);
        }
    }

    /// Stage 19: repair partitions the catalog assigns to nobody.
    ///
    /// See `assignment_repair`: a partition without a leader is unreachable
    /// and can never be written, and the node that holds its records must be
    /// the one to lead it.
    async fn init_assignment_repair(&mut self) -> Result<()> {
        let Some(ref cluster_config) = self.config.cluster_config else {
            debug!("Stage 19: single-node mode, every partition is led here");
            return Ok(());
        };
        let Some(raft) = self.cluster_catalog.as_ref() else {
            warn!("Stage 19: cluster mode without a cluster catalog — unassigned partitions will not be repaired");
            return Ok(());
        };
        let metadata_store = self.metadata_store.as_ref()
            .context("metadata_store not initialized")?;
        let produce_handler = self.produce_handler_base.as_ref()
            .context("produce_handler not initialized")?;

        let repair = crate::assignment_repair::AssignmentRepair::new(
            cluster_config.node_id,
            cluster_config.peers.iter().map(|peer| peer.id).collect(),
            cluster_config.replication_factor,
            metadata_store.clone(),
            produce_handler.clone() as Arc<dyn crate::assignment_repair::LocalLog>,
            raft.is_leader_flag(),
        );
        repair.start();
        self.assignment_repair = Some(repair);

        info!("✅ Assignment repair active (node {})", cluster_config.node_id);
        Ok(())
    }

    /// Build the IntegratedKafkaServer
    ///
    /// This orchestrates all initialization stages in order.
    /// Complexity: < 25 (orchestration only, delegates to stage functions)
    pub async fn build(mut self) -> Result<IntegratedKafkaServer> {
        info!("🔧 Starting IntegratedKafkaServer build process (17 stages)...");

        // Stage 1: Directories
        self.init_directories().await
            .context("Stage 1 failed: directory initialization")?;

        // Stage 2: Raft cluster
        self.init_cluster_catalog().await
            .context("Stage 2 failed: cluster catalog")?;

        // Stage 3: Metadata WAL
        self.init_metadata_wal().await
            .context("Stage 3 failed: Metadata WAL initialization")?;

        // Stage 4: Event bus
        self.init_event_bus().await
            .context("Stage 4 failed: Event bus initialization")?;

        // Stage 5: Metadata store (includes WAL recovery)
        self.init_metadata_store().await
            .context("Stage 5 failed: Metadata store initialization")?;

        // Stage 6: Metadata replication
        self.init_catalog_bridge().await
            .context("Stage 6 failed: catalog change wiring")?;

        // Stage 7: Storage layer
        self.init_storage().await
            .context("Stage 7 failed: Storage layer initialization")?;

        // Stage 8: WAL Manager
        self.init_wal_manager().await
            .context("Stage 8 failed: WAL Manager initialization")?;

        // Stage 9: ProduceHandler
        self.init_produce_handler().await
            .context("Stage 9 failed: ProduceHandler initialization")?;

        // Stage 10: WAL recovery and watermark restoration
        self.recover_wal_watermarks().await
            .context("Stage 10 failed: WAL recovery")?;

        // Stage 11: FetchHandler
        self.init_fetch_handler().await
            .context("Stage 11 failed: FetchHandler initialization")?;

        // Stage 12: KafkaProtocolHandler
        self.init_kafka_handler().await
            .context("Stage 12 failed: KafkaProtocolHandler initialization")?;

        // Stage 13: WalIndexer
        self.init_wal_indexer().await
            .context("Stage 13 failed: WalIndexer initialization")?;

        // A deleted topic leaves nothing behind on this node
        self.init_topic_deletion_cleanup();

        // Stage 14: MetadataUploader
        self.init_metadata_uploader().await
            .context("Stage 14 failed: MetadataUploader initialization")?;

        // RP-3: the leader-epoch history is derived from the log and therefore
        // empty after a restart. Rebuild it before serving, or this node answers
        // every OffsetForLeaderEpoch with UNDEFINED.
        //
        // ⚠️ This MUST run before the replica fetcher starts (stage 16). It used
        // to run after all stages, and the ordering silently disabled RP-3.3: on
        // a real cluster the fetcher logged "Replicating 1 partition(s)" 553µs
        // *before* the warm-up finished, so its first reconcile pass read an
        // empty epoch store, found nothing to ask about, skipped the handshake
        // and cleared its reconcile flag. The history then arrived too late to
        // matter. A returning replica would never truncate.
        if let Err(e) = self.warm_up_leader_epochs().await {
            warn!("Leader-epoch warm-up failed (continuing): {}", e);
        }

        // Stage 16: ReplicaFetcher (cluster mode, pull replication only)
        self.init_replica_fetcher().await
            .context("Stage 16 failed: ReplicaFetcher initialization")?;

        // Stage 17: partition leader failover (cluster mode)
        self.init_partition_failover().await
            .context("Stage 17 failed: partition failover controller")?;

        // Stage 18: publish the in-sync set that Stage 17 elects from
        self.init_isr_publisher().await
            .context("Stage 18 failed: ISR publisher")?;

        // Stage 19: give every partition a leader
        self.init_assignment_repair().await
            .context("Stage 19 failed: assignment repair")?;

        info!("✅ All 17 stages complete - assembling IntegratedKafkaServer");

        // HP-1.5: warm up the hot text index from WAL tail so queries are
        // not blind for the first ~30s after startup.
        if let Err(e) = self.warm_up_hot_text_index().await {
            warn!("Hot text index warm-up failed (continuing): {}", e);
        }

        // The catalog applies its log while the stages above run, before every
        // listener has subscribed (the ACL cache subscribes in Stage 12), so
        // changes applied during boot are announced once more as a reset when
        // the catalog has caught up.
        if let (Some(store), Some(catalog)) = (self.catalog_store.clone(), self.cluster_catalog.clone()) {
            tokio::spawn(async move {
                while !catalog.wait_caught_up(std::time::Duration::from_secs(30)).await {}
                store.handle_change(&chronik_common::metadata::catalog::CatalogChange::Reset).await;
            });
        }

        // Create the final server instance using the new_from_components constructor
        let kafka_handler = self.kafka_handler.unwrap();
        let metadata_store = self.metadata_store.unwrap();
        let wal_indexer = self.wal_indexer.unwrap();
        let isr_tracker = self.isr_tracker;
        let hot_text_index = self.hot_text_index;
        let hot_vector_index = self.hot_vector_index;
        let hot_vector_batcher_slot = self.hot_vector_batcher_slot;
        let dr_uploader = self.dr_uploader;

        let server = IntegratedKafkaServer::new_from_components(
            self.config,
            kafka_handler,
            metadata_store,
            wal_indexer,
            isr_tracker,
            hot_text_index,
            hot_vector_index,
            hot_vector_batcher_slot,
            dr_uploader,
        );

        info!("🎉 IntegratedKafkaServer build complete!");
        Ok(server)
    }
}

/// First offset the boot warm-up reloads into the hot text index for a
/// partition whose log ends at `max_offset`.
///
/// `archived`: `Some(highest archived offset, if any)` once the archive
/// catalogue is loaded, `None` when it could not be read. Known: the newest
/// `max_docs` records and every record after the archive (the hot index is the
/// only place those can be searched), the latter bounded by `hard_max_docs` as
/// at runtime. Unknown: the newest `max_docs` only, rather than the hard cap on
/// every partition.
fn hot_warm_up_start(max_offset: i64, max_docs: usize, hard_max_docs: usize, archived: Option<Option<i64>>) -> i64 {
    let end = max_offset + 1;
    let window_start = end.saturating_sub(max_docs as i64);
    let start = match archived {
        Some(archived_through) => {
            let unarchived_start = archived_through.map_or(0, |a| a + 1);
            let hard_start = end.saturating_sub(hard_max_docs as i64);
            window_start.min(unarchived_start).max(hard_start)
        }
        None => window_start,
    };
    start.max(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn hot_warm_up_reloads_everything_after_the_archive() {
        // Log ends at 99,999; soft cap 2,000; hard cap 50,000.
        let start = |archived| hot_warm_up_start(99_999, 2_000, 50_000, archived);
        // Archive covers through 79,999: reload the 20,000 after it.
        assert_eq!(start(Some(Some(79_999))), 80_000);
        // Archive covers nearly everything: still the newest 2,000.
        assert_eq!(start(Some(Some(99_500))), 98_000);
        // Archive covers through 9,999: everything after it would be 90,000
        // records; the hard cap bounds it to the newest 50,000.
        assert_eq!(start(Some(Some(9_999))), 50_000);
        // No archive at all: bounded by the hard cap.
        assert_eq!(start(Some(None)), 50_000);
        // Catalogue unknown: the newest 2,000 only.
        assert_eq!(start(None), 98_000);
        // Short log.
        assert_eq!(hot_warm_up_start(499, 2_000, 50_000, Some(None)), 0);
        assert_eq!(hot_warm_up_start(499, 2_000, 50_000, None), 0);
    }

    #[tokio::test]
    async fn test_builder_init_directories() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();

        // Verify directories were created
        assert!(builder.data_dir.is_some());
        assert!(builder.segments_dir.is_some());
        assert!(builder.data_dir.as_ref().unwrap().exists());
        assert!(builder.segments_dir.as_ref().unwrap().exists());
    }

    #[tokio::test]
    async fn test_builder_init_catalog_single_node() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            node_id: 1,
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();

        // Verify Raft cluster created
        assert!(builder.cluster_catalog.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_metadata_wal() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();

        // Verify metadata WAL created
        assert!(builder.metadata_wal.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_event_bus() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_event_bus().await.unwrap();

        // Verify event bus created
        assert!(builder.metadata_event_bus.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_metadata_store() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();

        // Verify metadata store created
        assert!(builder.wal_metadata_store.is_some());
        assert!(builder.metadata_store.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_metadata_replication() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();

        // Metadata replication creates background tasks but doesn't store state
        // Just verify it completes without error
        builder.init_catalog_bridge().await.unwrap();
    }

    #[tokio::test]
    async fn test_builder_init_storage() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_storage().await.unwrap();

        // Verify storage components created
        assert!(builder.object_store.is_some());
        assert!(builder.storage_config.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_wal_manager() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_wal_manager().await.unwrap();

        // Verify WAL manager created
        assert!(builder.wal_manager.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_produce_handler() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();
        builder.init_storage().await.unwrap();
        builder.init_wal_manager().await.unwrap();
        builder.init_produce_handler().await.unwrap();

        // Verify ProduceHandler components created
        assert!(builder.produce_handler_base.is_some());
        assert!(builder.wal_produce_handler.is_some());
        assert!(builder.isr_ack_tracker.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_fetch_handler() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();
        builder.init_storage().await.unwrap();
        builder.init_wal_manager().await.unwrap();
        builder.init_produce_handler().await.unwrap();
        builder.init_fetch_handler().await.unwrap();

        // Verify FetchHandler created
        assert!(builder.fetch_handler.is_some());
    }

    #[tokio::test]
    async fn test_builder_init_kafka_handler() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();
        builder.init_storage().await.unwrap();
        builder.init_wal_manager().await.unwrap();
        builder.init_produce_handler().await.unwrap();
        builder.init_fetch_handler().await.unwrap();
        builder.init_kafka_handler().await.unwrap();

        // Verify KafkaProtocolHandler created
        assert!(builder.kafka_handler.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_builder_init_wal_indexer() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_cluster_catalog().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_event_bus().await.unwrap();
        builder.init_metadata_store().await.unwrap();
        builder.init_storage().await.unwrap();
        builder.init_wal_manager().await.unwrap();
        builder.init_produce_handler().await.unwrap();
        builder.init_wal_indexer().await.unwrap();

        // Verify WalIndexer created
        assert!(builder.wal_indexer.is_some());

        // Drop builder in blocking context (WalIndexer has its own tokio runtime)
        tokio::task::spawn_blocking(move || drop(builder)).await.unwrap();
    }

    #[tokio::test]
    async fn test_builder_init_metadata_uploader_local() {
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let mut builder = IntegratedKafkaServerBuilder::new(config);
        builder.init_directories().await.unwrap();
        builder.init_metadata_wal().await.unwrap();
        builder.init_storage().await.unwrap();
        // A local backend starts no uploads (the "bucket" is on the same disk).
        builder.init_metadata_uploader().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_builder_full_pipeline() {
        // Test the complete build() pipeline to ensure all stages work together
        let temp_dir = TempDir::new().unwrap();
        let config = IntegratedServerConfig {
            data_dir: temp_dir.path().to_string_lossy().to_string(),
            node_id: 1,
            advertised_host: "localhost".to_string(),
            advertised_port: 9092,
            ..Default::default()
        };

        let server = IntegratedKafkaServerBuilder::new(config)
            .build()
            .await
            .unwrap();

        // Verify server is fully initialized
        let stats = server.get_stats().await.unwrap();
        assert_eq!(stats.node_id, 1);

        // Drop server in blocking context (WalIndexer has its own tokio runtime)
        tokio::task::spawn_blocking(move || drop(server)).await.unwrap();
    }

    /// Security events used to fall into the adapter's `_ => None` and never
    /// reached the event bus. Each must arrive as `SecurityChanged`.
    #[test]
    fn security_events_are_forwarded_to_the_replicator() {
        use chronik_common::metadata::{
            AclBindingRecord, MetadataEvent as CommonEvent, MetadataEventPayload, ScramCredentialRecord,
        };
        use crate::metadata_events::{MetadataEvent as ServerEvent, MetadataEventBus};

        let binding = AclBindingRecord {
            resource_type: 2,
            resource_name: "orders".to_string(),
            pattern_type: 3,
            principal: "User:alice".to_string(),
            host: "*".to_string(),
            operation: 4,
            permission_type: 3,
        };
        let credential = ScramCredentialRecord {
            username: "alice".to_string(),
            mechanism: 2,
            iterations: 4096,
            salt: vec![1; 16],
            stored_key: vec![2; 64],
            server_key: vec![3; 64],
        };
        let payloads = vec![
            MetadataEventPayload::AclCreated { binding: binding.clone() },
            MetadataEventPayload::AclDeleted { binding },
            MetadataEventPayload::ScramCredentialUpserted { credential },
            MetadataEventPayload::ScramCredentialDeleted { username: "alice".to_string(), mechanism: 2 },
        ];

        let bus = Arc::new(MetadataEventBus::new(16));
        let mut rx = bus.subscribe();
        for payload in payloads {
            let sent = CommonEvent::new_with_node(payload, 1);
            let delivered =
                IntegratedKafkaServerBuilder::convert_and_publish_metadata_event(&bus, sent.clone());
            assert_eq!(delivered, 1, "dropped: {:?}", sent.payload);
            match rx.try_recv().unwrap() {
                ServerEvent::SecurityChanged => {}
                other => panic!("unexpected event: {:?}", other),
            }
        }
    }
}
