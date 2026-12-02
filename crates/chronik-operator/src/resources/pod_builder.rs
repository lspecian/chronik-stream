use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EnvVar, LocalObjectReference, PersistentVolumeClaimVolumeSource, Pod,
    PodSecurityContext, PodSpec, Probe, ResourceRequirements, TCPSocketAction, Toleration, Volume,
    VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

use crate::constants::{self, labels, values};
use crate::crds::common::PodSecurityContextSpec;
use crate::crds::standalone::ChronikStandaloneSpec;

/// UID/GID baked into the official `ghcr.io/lspecian/chronik-stream` image
/// (see `Dockerfile.binary`: `useradd -u 1001 chronik`). The kubelet uses
/// this as `fsGroup` when the user hasn't overridden, which makes RWO PVCs
/// writable by the container on every common CSI driver (Longhorn, EBS,
/// GCE-PD, AzureDisk, NFS-CSI, …). See chronik-stream issue #3.
const CHRONIK_IMAGE_UID: i64 = 1001;

/// What `spec.tls` adds to a broker Pod: the broker's TLS settings, and the
/// Secret mounted where they point. Empty when unset, so the Pods of brokers
/// without TLS are unchanged.
#[derive(Default)]
struct KafkaTlsParts {
    env: Vec<EnvVar>,
    mount: Option<VolumeMount>,
    volume: Option<Volume>,
}

const KAFKA_TLS_VOLUME: &str = "kafka-tls";

fn kafka_tls_parts(
    tls: Option<&crate::crds::common::KafkaTlsSpec>,
    security: Option<&PodSecurityContextSpec>,
) -> KafkaTlsParts {
    use crate::crds::common::KAFKA_TLS_MOUNT_PATH;
    let Some(tls) = tls else {
        return KafkaTlsParts::default();
    };
    let var = |name: &str, value: String| EnvVar {
        name: name.into(),
        value: Some(value),
        ..Default::default()
    };
    let mut env = vec![
        var(
            "CHRONIK_TLS_CERT",
            format!("{KAFKA_TLS_MOUNT_PATH}/tls.crt"),
        ),
        var("CHRONIK_TLS_KEY", format!("{KAFKA_TLS_MOUNT_PATH}/tls.key")),
        var(
            "CHRONIK_TLS_CA_CERT",
            format!("{KAFKA_TLS_MOUNT_PATH}/ca.crt"),
        ),
    ];
    if tls.require_client_cert {
        env.push(var("CHRONIK_TLS_REQUIRE_CLIENT_CERT", "true".into()));
    }
    // Readable through the Pod's fsGroup (set unless the user's security
    // context drops it); without one, readable by the container's user at all.
    let has_fs_group = resolve_pod_security_context(security)
        .and_then(|c| c.fs_group)
        .is_some();
    KafkaTlsParts {
        env,
        mount: Some(VolumeMount {
            name: KAFKA_TLS_VOLUME.into(),
            mount_path: KAFKA_TLS_MOUNT_PATH.into(),
            read_only: Some(true),
            ..Default::default()
        }),
        volume: Some(Volume {
            name: KAFKA_TLS_VOLUME.into(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(tls.secret_name.clone()),
                default_mode: Some(if has_fs_group { 0o440 } else { 0o444 }),
                ..Default::default()
            }),
            ..Default::default()
        }),
    }
}

/// How often the startup probe checks whether the Kafka port is open.
const STARTUP_PROBE_PERIOD_SECONDS: i32 = 10;

/// How many startup checks may fail before the broker is restarted.
///
/// With the period above this is a 10-minute boot budget. It is sized from
/// measurement, not taste: a broker holding ~5,600 topics took **114 seconds**
/// to open its Kafka port, against a liveness budget of ~95 seconds, and so was
/// killed moments after becoming ready — 701 times. Boot cost scales with the
/// WAL and catalog on disk, so the budget has to leave room for a cluster far
/// larger than the one that exposed this, and the downside of being generous is
/// only that a genuinely wedged boot is caught later.
const STARTUP_PROBE_FAILURE_THRESHOLD: i32 = 60;

/// Build the init container that normalises ownership of the data volume.
///
/// `fsGroup` is the documented way to do this and it is **not enough**: the
/// kubelet only applies ownership management to volume types that support it,
/// and `hostPath` — which is what microk8s' `standard` storage class provisions —
/// is not one of them. Verified directly on a hostPath PVC: a pod with
/// `fsGroup: 1001, runAsUser: 1001` saw `/data/rootdir` still owned `0:0` and
/// got `Permission denied` writing into it.
///
/// That is issue #51: an upgrade left ~62,000 entries owned by `root:root` while
/// the broker runs as 1001, so every WAL and columnar append failed with
/// `IO error: Permission denied (os error 13)`. Reads kept working, so the
/// cluster looked healthy while every produce timed out.
///
/// So ownership is repaired explicitly, by the only thing that can do it: a
/// short root container that runs before the broker. It is idempotent and cheap
/// on an already-correct volume — `find -uid` walks and changes nothing — and it
/// touches only the mounted data directory.
/// The environment that points a broker at its object store: the backend
/// (`OBJECT_STORE_BACKEND`, without which the server ignores every other setting
/// and archives to local disk) and the bucket, region, endpoint and prefix under
/// the names that backend reads.
///
/// This used to set only `S3_BUCKET`, `S3_REGION` and `S3_ENDPOINT`: no backend,
/// no prefix, no credentials — every cluster given an `objectStore` archived to
/// local disk while its spec said S3.
pub fn object_store_env(os: Option<&crate::crds::common::ObjectStoreSpec>) -> Vec<EnvVar> {
    let Some(os) = os else { return Vec::new() };
    let backend = os.backend.trim().to_ascii_lowercase();
    let var = |name: &str, value: &str| EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    };
    let mut env = vec![var("OBJECT_STORE_BACKEND", &backend)];
    let (bucket, prefix, endpoint) = match backend.as_str() {
        "s3" => ("S3_BUCKET", "S3_PREFIX", "S3_ENDPOINT"),
        "gcs" => ("GCS_BUCKET", "GCS_PREFIX", "GCS_ENDPOINT"),
        "azure" => ("AZURE_CONTAINER", "AZURE_PREFIX", "AZURE_ENDPOINT"),
        _ => return env,
    };
    if let Some(b) = &os.bucket {
        env.push(var(bucket, b));
    }
    if let Some(p) = &os.prefix {
        env.push(var(prefix, p));
    }
    if let Some(e) = &os.endpoint {
        env.push(var(endpoint, e));
        // A plain-HTTP endpoint (MinIO, RustFS, SeaweedFS in the cluster).
        if backend == "s3" && e.starts_with("http://") {
            env.push(var("S3_DISABLE_SSL", "true"));
        }
    }
    if backend == "s3" {
        if let Some(r) = &os.region {
            env.push(var("S3_REGION", r));
        }
    }
    env
}

/// The object store's credentials: every key of `credentialsSecret` as an
/// environment variable (S3: `S3_ACCESS_KEY` and `S3_SECRET_KEY`; GCS and Azure:
/// what their default credential chains read). Ignored before, so S3 clusters
/// got no credentials at all.
pub fn object_store_env_from(
    os: Option<&crate::crds::common::ObjectStoreSpec>,
) -> Option<Vec<k8s_openapi::api::core::v1::EnvFromSource>> {
    let name = os?.credentials_secret.clone()?;
    Some(vec![k8s_openapi::api::core::v1::EnvFromSource {
        secret_ref: Some(k8s_openapi::api::core::v1::SecretEnvSource {
            name,
            optional: Some(false),
        }),
        ..Default::default()
    }])
}

fn build_chown_init_container(image: &str, pull_policy: &str) -> Container {
    Container {
        name: "fix-data-ownership".into(),
        image: Some(image.to_string()),
        // The same image as the broker, so it must follow the same pull rules:
        // an explicit `Never` (side-loaded image) or `Always` must not be
        // silently downgraded to the Kubernetes default for this container.
        image_pull_policy: Some(pull_policy.to_string()),
        // Only the entries that are wrong, so a healthy volume costs one walk
        // rather than a full recursive chown of millions of files.
        command: Some(vec!["sh".into(), "-c".into()]),
        args: Some(vec![format!(
            "find {dir} ! -uid {uid} -exec chown {uid}:{gid} {{}} + 2>/dev/null; \
             echo \"ownership normalised for uid {uid}\"",
            dir = constants::defaults::DATA_DIR,
            uid = CHRONIK_IMAGE_UID,
            gid = CHRONIK_IMAGE_UID,
        )]),
        volume_mounts: Some(vec![VolumeMount {
            name: "data".into(),
            mount_path: constants::defaults::DATA_DIR.into(),
            ..Default::default()
        }]),
        // Root, because chowning someone else's files is the entire job.
        security_context: Some(k8s_openapi::api::core::v1::SecurityContext {
            run_as_user: Some(0),
            run_as_group: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Whether to run the ownership-repair init container.
///
/// On by default: the failure it prevents is a silent write outage, and on a
/// correctly-owned volume it does nothing. Disable it for clusters whose
/// PodSecurity policy forbids a root container, having made the data writable by
/// the broker's UID some other way.
fn chown_init_containers(
    enabled: Option<bool>,
    image: &str,
    pull_policy: &str,
) -> Option<Vec<Container>> {
    if enabled.unwrap_or(true) {
        Some(vec![build_chown_init_container(image, pull_policy)])
    } else {
        None
    }
}

/// Resolve the Pod-level `SecurityContext` to apply to a broker Pod.
///
/// Precedence: explicit `pod_security_context` from the CR spec wins.
/// Otherwise default to `fsGroup = 1001` so the chronik UID can `chown`
/// the volume on PVC mount. Returns `None` only when the caller passes a
/// user override that translates to "everything default" — i.e. when none
/// of the override fields are set, the helper falls back to the default
/// rather than emitting an empty `securityContext: {}` block, since the
/// empty block is what the cluster was generating before this fix and
/// what the broken behaviour required us to change.
pub(crate) fn resolve_pod_security_context(
    user_override: Option<&PodSecurityContextSpec>,
) -> Option<PodSecurityContext> {
    if let Some(spec) = user_override {
        let any_set = spec.fs_group.is_some()
            || spec.run_as_user.is_some()
            || spec.run_as_group.is_some()
            || spec.run_as_non_root.is_some()
            || spec.fs_group_change_policy.is_some();
        if any_set {
            return Some(PodSecurityContext {
                fs_group: spec.fs_group,
                run_as_user: spec.run_as_user,
                run_as_group: spec.run_as_group,
                run_as_non_root: spec.run_as_non_root,
                fs_group_change_policy: spec.fs_group_change_policy.clone(),
                ..Default::default()
            });
        }
    }
    // Default — what users want 99 % of the time.
    Some(PodSecurityContext {
        fs_group: Some(CHRONIK_IMAGE_UID),
        ..Default::default()
    })
}

/// Build a Pod for a ChronikStandalone instance.
pub fn build_standalone_pod(
    name: &str,
    namespace: &str,
    spec: &ChronikStandaloneSpec,
    owner_ref: k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference,
    spec_hash: Option<&str>,
) -> Pod {
    let labels = standalone_labels(name, &spec.image);
    let pvc_name = format!("{name}-data");
    let svc_dns = format!("{name}.{namespace}.svc.cluster.local");

    let mut env_vars = vec![
        EnvVar {
            name: "CHRONIK_ADVERTISE".into(),
            value: Some(svc_dns),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_KAFKA_PORT".into(),
            value: Some(spec.kafka_port.to_string()),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_UNIFIED_API_PORT".into(),
            value: Some(spec.unified_api_port.to_string()),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_WAL_PROFILE".into(),
            value: Some(spec.wal_profile.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_PRODUCE_PROFILE".into(),
            value: Some(spec.produce_profile.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "RUST_LOG".into(),
            value: Some(spec.log_level.clone()),
            ..Default::default()
        },
    ];

    if spec.columnar_enabled {
        env_vars.push(EnvVar {
            name: "CHRONIK_HOT_BUFFER_ENABLED".into(),
            value: Some("true".into()),
            ..Default::default()
        });
    }

    // Object store: the backend and where (`object_store_env`); its credentials
    // come from the Secret, below (`object_store_env_from`).
    env_vars.extend(object_store_env(spec.object_store.as_ref()));

    // Vector search env vars
    if let Some(ref vs) = spec.vector_search {
        if vs.enabled {
            env_vars.push(EnvVar {
                name: "CHRONIK_EMBEDDING_PROVIDER".into(),
                value: Some(vs.provider.clone()),
                ..Default::default()
            });
            if let Some(ref secret_ref) = vs.api_key_secret {
                env_vars.push(EnvVar {
                    name: "OPENAI_API_KEY".into(),
                    value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                        secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                            name: secret_ref.name.clone(),
                            key: secret_ref.key.clone(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
        }
    }

    // TLS on the Kafka port, before user env so an explicit setting wins.
    let tls = kafka_tls_parts(spec.tls.as_ref(), spec.pod_security_context.as_ref());
    env_vars.extend(tls.env.iter().cloned());

    // User-defined env vars
    for user_env in &spec.env {
        if let Some(ref val) = user_env.value {
            env_vars.push(EnvVar {
                name: user_env.name.clone(),
                value: Some(val.clone()),
                ..Default::default()
            });
        } else if let Some(ref secret_ref) = user_env.value_from_secret {
            env_vars.push(EnvVar {
                name: user_env.name.clone(),
                value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                    secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                        name: secret_ref.name.clone(),
                        key: secret_ref.key.clone(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }

    let mut ports = vec![
        ContainerPort {
            name: Some("kafka".into()),
            container_port: spec.kafka_port,
            ..Default::default()
        },
        ContainerPort {
            name: Some("unified-api".into()),
            container_port: spec.unified_api_port,
            ..Default::default()
        },
    ];

    if let Some(metrics_port) = spec.metrics_port {
        ports.push(ContainerPort {
            name: Some("metrics".into()),
            container_port: metrics_port,
            ..Default::default()
        });
    }

    // Resource requirements
    let resources = spec.resources.as_ref().map(|r| {
        let mut k8s_resources = ResourceRequirements::default();
        if let Some(ref req) = r.requests {
            let mut map = BTreeMap::new();
            if let Some(ref cpu) = req.cpu {
                map.insert("cpu".into(), Quantity(cpu.clone()));
            }
            if let Some(ref mem) = req.memory {
                map.insert("memory".into(), Quantity(mem.clone()));
            }
            k8s_resources.requests = Some(map);
        }
        if let Some(ref lim) = r.limits {
            let mut map = BTreeMap::new();
            if let Some(ref cpu) = lim.cpu {
                map.insert("cpu".into(), Quantity(cpu.clone()));
            }
            if let Some(ref mem) = lim.memory {
                map.insert("memory".into(), Quantity(mem.clone()));
            }
            k8s_resources.limits = Some(map);
        }
        k8s_resources
    });

    // See the startup-probe note in `build_cluster_node_pod`: boot opens the Kafka
    // port last, so without this the liveness probe races a broker that is
    // replaying a large WAL and catalog.
    let startup_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(spec.kafka_port),
            ..Default::default()
        }),
        initial_delay_seconds: Some(5),
        period_seconds: Some(STARTUP_PROBE_PERIOD_SECONDS),
        timeout_seconds: Some(3),
        failure_threshold: Some(STARTUP_PROBE_FAILURE_THRESHOLD),
        ..Default::default()
    };

    let liveness_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(spec.kafka_port),
            ..Default::default()
        }),
        period_seconds: Some(10),
        timeout_seconds: Some(5),
        failure_threshold: Some(3),
        ..Default::default()
    };

    let readiness_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(spec.kafka_port),
            ..Default::default()
        }),
        period_seconds: Some(5),
        timeout_seconds: Some(3),
        failure_threshold: Some(3),
        ..Default::default()
    };

    let container = Container {
        name: "chronik-server".into(),
        image: Some(spec.image.clone()),
        image_pull_policy: Some(spec.image_pull_policy.clone()),
        command: Some(vec!["chronik-server".into()]),
        args: Some(vec![
            "start".into(),
            "--data-dir".into(),
            constants::defaults::DATA_DIR.into(),
        ]),
        ports: Some(ports),
        env: Some(env_vars),
        env_from: object_store_env_from(spec.object_store.as_ref()),
        resources,
        startup_probe: Some(startup_probe),
        liveness_probe: Some(liveness_probe),
        readiness_probe: Some(readiness_probe),
        volume_mounts: Some(
            [VolumeMount {
                name: "data".into(),
                mount_path: constants::defaults::DATA_DIR.into(),
                ..Default::default()
            }]
            .into_iter()
            .chain(tls.mount.clone())
            .collect(),
        ),
        ..Default::default()
    };

    let tolerations: Option<Vec<Toleration>> = if spec.tolerations.is_empty() {
        None
    } else {
        Some(
            spec.tolerations
                .iter()
                .map(|t| Toleration {
                    key: t.key.clone(),
                    operator: t.operator.clone(),
                    value: t.value.clone(),
                    effect: t.effect.clone(),
                    toleration_seconds: t.toleration_seconds,
                })
                .collect(),
        )
    };

    let image_pull_secrets: Option<Vec<LocalObjectReference>> =
        if spec.image_pull_secrets.is_empty() {
            None
        } else {
            Some(
                spec.image_pull_secrets
                    .iter()
                    .map(|s| LocalObjectReference {
                        name: s.name.clone(),
                    })
                    .collect(),
            )
        };

    // v2.3.1: Annotations include spec hash for change detection
    let annotations = spec_hash.map(|h| {
        let mut map = BTreeMap::new();
        map.insert("chronik.io/spec-hash".to_string(), h.to_string());
        map
    });

    Pod {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(namespace.into()),
            labels: Some(labels),
            annotations,
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            restart_policy: Some("Always".into()),
            node_selector: spec.node_selector.clone(),
            tolerations,
            image_pull_secrets,
            security_context: resolve_pod_security_context(spec.pod_security_context.as_ref()),
            init_containers: chown_init_containers(
                spec.fix_data_ownership,
                &spec.image,
                &spec.image_pull_policy,
            ),
            volumes: Some(
                [Volume {
                    name: "data".into(),
                    persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                        claim_name: pvc_name,
                        ..Default::default()
                    }),
                    ..Default::default()
                }]
                .into_iter()
                .chain(tls.volume.clone())
                .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Standard labels for standalone resources.
pub fn standalone_labels(name: &str, image: &str) -> BTreeMap<String, String> {
    let version = image.rsplit(':').next().unwrap_or("latest");
    BTreeMap::from([
        (labels::NAME.into(), values::APP_NAME.into()),
        (labels::INSTANCE.into(), name.into()),
        (
            labels::COMPONENT.into(),
            values::COMPONENT_STANDALONE.into(),
        ),
        (labels::MANAGED_BY.into(), values::MANAGED_BY.into()),
        (labels::VERSION.into(), version.into()),
    ])
}

/// Label selector for finding standalone resources.
pub fn standalone_label_selector(name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (labels::NAME.into(), values::APP_NAME.into()),
        (labels::INSTANCE.into(), name.into()),
        (
            labels::COMPONENT.into(),
            values::COMPONENT_STANDALONE.into(),
        ),
        (labels::MANAGED_BY.into(), values::MANAGED_BY.into()),
    ])
}

/// Build a Pod for a cluster node.
pub fn build_cluster_node_pod(
    cluster_name: &str,
    namespace: &str,
    node_id: u64,
    spec: &crate::crds::cluster::ChronikClusterSpec,
    owner_ref: k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference,
    spec_hash: Option<&str>,
) -> Pod {
    let pod_name = format!("{cluster_name}-{node_id}");
    let labels = cluster_node_labels(cluster_name, node_id, &spec.image);
    let pvc_name = format!("{pod_name}-data");
    let cm_name = format!("{pod_name}-config");
    let admin_port = constants::ports::ADMIN_API_BASE + node_id as i32;

    let svc_dns = crate::config_generator::node_dns_name(cluster_name, node_id, namespace);

    let mut env_vars = vec![
        EnvVar {
            name: "CHRONIK_ADVERTISE".into(),
            value: Some(svc_dns),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_WAL_PROFILE".into(),
            value: Some(spec.wal_profile.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "CHRONIK_PRODUCE_PROFILE".into(),
            value: Some(spec.produce_profile.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "RUST_LOG".into(),
            value: Some(spec.log_level.clone()),
            ..Default::default()
        },
    ];

    // Admin API key from secret
    if let Some(ref secret_ref) = spec.admin_api_key_secret {
        env_vars.push(EnvVar {
            name: "CHRONIK_ADMIN_API_KEY".into(),
            value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                    name: secret_ref.name.clone(),
                    key: secret_ref.key.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    // Broker-to-broker SASL secret. Only while SASL is on (see
    // `inter_broker_secret_source`), and always by reference: the value must
    // never appear in the Pod spec.
    if let Some(source) = spec.inter_broker_secret_source() {
        let secret_ref = source.secret_key_ref(cluster_name);
        env_vars.push(EnvVar {
            name: crate::crds::cluster::INTER_BROKER_SECRET_ENV.into(),
            value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                    name: secret_ref.name,
                    key: secret_ref.key,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    if spec.columnar_enabled {
        env_vars.push(EnvVar {
            name: "CHRONIK_HOT_BUFFER_ENABLED".into(),
            value: Some("true".into()),
            ..Default::default()
        });
    }

    // Object store: the backend and where (`object_store_env`); its credentials
    // come from the Secret, below (`object_store_env_from`).
    env_vars.extend(object_store_env(spec.object_store.as_ref()));

    // Vector search env vars
    if let Some(ref vs) = spec.vector_search {
        if vs.enabled {
            env_vars.push(EnvVar {
                name: "CHRONIK_EMBEDDING_PROVIDER".into(),
                value: Some(vs.provider.clone()),
                ..Default::default()
            });
            if let Some(ref secret_ref) = vs.api_key_secret {
                env_vars.push(EnvVar {
                    name: "OPENAI_API_KEY".into(),
                    value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                        secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                            name: secret_ref.name.clone(),
                            key: secret_ref.key.clone(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
        }
    }

    // TLS on the Kafka port, before user env so an explicit setting wins.
    let tls = kafka_tls_parts(spec.tls.as_ref(), spec.pod_security_context.as_ref());
    env_vars.extend(tls.env.iter().cloned());

    // The Unified API port the node Services expose (`spec.unified_api_port`).
    // Without it a cluster broker binds `6091 + node_id` (6092, 6093, 6094 —
    // so several nodes can share one host) and its peers address each other
    // there, but each node's Service forwards only 6092: every cross-node
    // `/_search`, `/_sql` and `/_vector` request failed, and each node answered
    // with its own partitions after waiting for peers that never replied.
    // Clusters that set it themselves keep their pod spec unchanged.
    if !spec
        .env
        .iter()
        .any(|e| e.name == "CHRONIK_UNIFIED_API_PORT")
    {
        env_vars.push(EnvVar {
            name: "CHRONIK_UNIFIED_API_PORT".into(),
            value: Some(spec.unified_api_port.to_string()),
            ..Default::default()
        });
    }

    // User-defined env vars
    for user_env in &spec.env {
        if let Some(ref val) = user_env.value {
            env_vars.push(EnvVar {
                name: user_env.name.clone(),
                value: Some(val.clone()),
                ..Default::default()
            });
        } else if let Some(ref secret_ref) = user_env.value_from_secret {
            env_vars.push(EnvVar {
                name: user_env.name.clone(),
                value_from: Some(k8s_openapi::api::core::v1::EnvVarSource {
                    secret_key_ref: Some(k8s_openapi::api::core::v1::SecretKeySelector {
                        name: secret_ref.name.clone(),
                        key: secret_ref.key.clone(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }

    let kafka_port = spec
        .listeners
        .first()
        .map(|l| l.port)
        .unwrap_or(constants::ports::KAFKA);

    let mut ports = vec![
        ContainerPort {
            name: Some("kafka".into()),
            container_port: kafka_port,
            ..Default::default()
        },
        ContainerPort {
            name: Some("unified-api".into()),
            container_port: spec.unified_api_port,
            ..Default::default()
        },
        ContainerPort {
            name: Some("wal".into()),
            container_port: spec.wal_port,
            ..Default::default()
        },
        ContainerPort {
            name: Some("raft".into()),
            container_port: spec.raft_port,
            ..Default::default()
        },
        ContainerPort {
            name: Some("admin".into()),
            container_port: admin_port,
            ..Default::default()
        },
    ];

    if let Some(metrics_port) = spec.metrics_port {
        ports.push(ContainerPort {
            name: Some("metrics".into()),
            container_port: metrics_port,
            ..Default::default()
        });
    }

    // Resource requirements
    let resources = spec.resources.as_ref().map(|r| {
        let mut k8s_resources = ResourceRequirements::default();
        if let Some(ref req) = r.requests {
            let mut map = BTreeMap::new();
            if let Some(ref cpu) = req.cpu {
                map.insert("cpu".into(), Quantity(cpu.clone()));
            }
            if let Some(ref mem) = req.memory {
                map.insert("memory".into(), Quantity(mem.clone()));
            }
            k8s_resources.requests = Some(map);
        }
        if let Some(ref lim) = r.limits {
            let mut map = BTreeMap::new();
            if let Some(ref cpu) = lim.cpu {
                map.insert("cpu".into(), Quantity(cpu.clone()));
            }
            if let Some(ref mem) = lim.memory {
                map.insert("memory".into(), Quantity(mem.clone()));
            }
            k8s_resources.limits = Some(map);
        }
        k8s_resources
    });

    // A broker must be allowed to finish starting before anything judges it
    // alive. Boot replays the WAL, restores watermarks and populates the
    // metadata catalog, and the Kafka port opens only at the end of that — so
    // on a cluster with a lot of topics the liveness probe was racing the boot
    // and winning. One broker here took 114s to open 9092 and was SIGKILLed 5
    // seconds later, because liveness had already spent its 30s + 6×10s budget
    // at ~95s. It never served a single request in 701 restarts: the probe
    // killed it moments after it became ready, every time.
    //
    // A startup probe is the mechanism for exactly this. Kubernetes suspends
    // BOTH liveness and readiness until it first succeeds, so the budget below
    // replaces the liveness budget during boot and liveness goes back to being
    // what it should be — a check for a process that has hung *after* starting.
    let startup_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(kafka_port),
            ..Default::default()
        }),
        // Start checking quickly; a fast broker is then ready almost at once.
        initial_delay_seconds: Some(5),
        period_seconds: Some(STARTUP_PROBE_PERIOD_SECONDS),
        timeout_seconds: Some(3),
        // The budget is period × threshold. Generous on purpose: being killed
        // mid-boot costs a restart that makes the next boot no faster, and a
        // process that is genuinely wedged at startup is still caught, just
        // later. A crash-looping broker is far more expensive than a slow one.
        failure_threshold: Some(STARTUP_PROBE_FAILURE_THRESHOLD),
        ..Default::default()
    };

    let liveness_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(kafka_port),
            ..Default::default()
        }),
        // No initial delay needed: the startup probe above gates this one, and
        // leaving a delay here would only add to the time a hung broker is left
        // running after it has started.
        period_seconds: Some(10),
        timeout_seconds: Some(5),
        failure_threshold: Some(6),
        ..Default::default()
    };

    let readiness_probe = Probe {
        tcp_socket: Some(TCPSocketAction {
            port: IntOrString::Int(kafka_port),
            ..Default::default()
        }),
        period_seconds: Some(5),
        timeout_seconds: Some(3),
        failure_threshold: Some(3),
        ..Default::default()
    };

    let container = Container {
        name: "chronik-server".into(),
        image: Some(spec.image.clone()),
        image_pull_policy: Some(spec.image_pull_policy.clone()),
        command: Some(vec!["chronik-server".into()]),
        args: Some(vec![
            "start".into(),
            "--config".into(),
            "/config/cluster.toml".into(),
        ]),
        ports: Some(ports),
        env: Some(env_vars),
        env_from: object_store_env_from(spec.object_store.as_ref()),
        resources,
        startup_probe: Some(startup_probe),
        liveness_probe: Some(liveness_probe),
        readiness_probe: Some(readiness_probe),
        volume_mounts: Some(
            vec![
                VolumeMount {
                    name: "data".into(),
                    mount_path: constants::defaults::DATA_DIR.into(),
                    ..Default::default()
                },
                VolumeMount {
                    name: "config".into(),
                    mount_path: "/config".into(),
                    read_only: Some(true),
                    ..Default::default()
                },
            ]
            .into_iter()
            .chain(tls.mount.clone())
            .collect(),
        ),
        ..Default::default()
    };

    let tolerations: Option<Vec<Toleration>> = if spec.tolerations.is_empty() {
        None
    } else {
        Some(
            spec.tolerations
                .iter()
                .map(|t| Toleration {
                    key: t.key.clone(),
                    operator: t.operator.clone(),
                    value: t.value.clone(),
                    effect: t.effect.clone(),
                    toleration_seconds: t.toleration_seconds,
                })
                .collect(),
        )
    };

    let image_pull_secrets: Option<Vec<LocalObjectReference>> =
        if spec.image_pull_secrets.is_empty() {
            None
        } else {
            Some(
                spec.image_pull_secrets
                    .iter()
                    .map(|s| LocalObjectReference {
                        name: s.name.clone(),
                    })
                    .collect(),
            )
        };

    // Anti-affinity to spread cluster nodes across K8s nodes
    let affinity = build_anti_affinity(
        cluster_name,
        &spec.anti_affinity,
        &spec.anti_affinity_topology_key,
    );

    // v2.3.1: Annotations include spec hash for change detection
    let annotations = spec_hash.map(|h| {
        let mut map = BTreeMap::new();
        map.insert("chronik.io/spec-hash".to_string(), h.to_string());
        map
    });

    Pod {
        metadata: ObjectMeta {
            name: Some(pod_name),
            namespace: Some(namespace.into()),
            labels: Some(labels),
            annotations,
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            restart_policy: Some("Always".into()),
            node_selector: spec.node_selector.clone(),
            tolerations,
            image_pull_secrets,
            affinity,
            security_context: resolve_pod_security_context(spec.pod_security_context.as_ref()),
            init_containers: chown_init_containers(
                spec.fix_data_ownership,
                &spec.image,
                &spec.image_pull_policy,
            ),
            volumes: Some(
                vec![
                    Volume {
                        name: "data".into(),
                        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                            claim_name: pvc_name,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Volume {
                        name: "config".into(),
                        config_map: Some(k8s_openapi::api::core::v1::ConfigMapVolumeSource {
                            name: cm_name,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ]
                .into_iter()
                .chain(tls.volume.clone())
                .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Build anti-affinity spec to spread cluster nodes.
fn build_anti_affinity(
    cluster_name: &str,
    mode: &str,
    topology_key: &str,
) -> Option<k8s_openapi::api::core::v1::Affinity> {
    use k8s_openapi::api::core::v1::{
        Affinity, PodAffinityTerm, PodAntiAffinity, WeightedPodAffinityTerm,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;

    let selector = LabelSelector {
        match_labels: Some(BTreeMap::from([
            (labels::NAME.into(), values::APP_NAME.to_string()),
            (labels::INSTANCE.into(), cluster_name.to_string()),
            (
                labels::COMPONENT.into(),
                values::COMPONENT_CLUSTER_NODE.to_string(),
            ),
        ])),
        ..Default::default()
    };

    let term = PodAffinityTerm {
        label_selector: Some(selector),
        topology_key: topology_key.to_string(),
        ..Default::default()
    };

    let anti_affinity = if mode == "required" {
        PodAntiAffinity {
            required_during_scheduling_ignored_during_execution: Some(vec![term]),
            ..Default::default()
        }
    } else {
        PodAntiAffinity {
            preferred_during_scheduling_ignored_during_execution: Some(vec![
                WeightedPodAffinityTerm {
                    weight: 100,
                    pod_affinity_term: term,
                },
            ]),
            ..Default::default()
        }
    };

    Some(Affinity {
        pod_anti_affinity: Some(anti_affinity),
        ..Default::default()
    })
}

/// Standard labels for cluster node resources.
pub fn cluster_node_labels(
    cluster_name: &str,
    node_id: u64,
    image: &str,
) -> BTreeMap<String, String> {
    let version = image.rsplit(':').next().unwrap_or("latest");
    BTreeMap::from([
        (labels::NAME.into(), values::APP_NAME.into()),
        (labels::INSTANCE.into(), cluster_name.into()),
        (
            labels::COMPONENT.into(),
            values::COMPONENT_CLUSTER_NODE.into(),
        ),
        (labels::MANAGED_BY.into(), values::MANAGED_BY.into()),
        (labels::VERSION.into(), version.into()),
        (labels::NODE_ID.into(), node_id.to_string()),
        (labels::CLUSTER_NAME.into(), cluster_name.into()),
    ])
}

/// Label selector for all nodes of a cluster (no specific node_id).
pub fn cluster_label_selector(cluster_name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (labels::NAME.into(), values::APP_NAME.into()),
        (labels::INSTANCE.into(), cluster_name.into()),
        (
            labels::COMPONENT.into(),
            values::COMPONENT_CLUSTER_NODE.into(),
        ),
        (labels::MANAGED_BY.into(), values::MANAGED_BY.into()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crds::standalone::ChronikStandaloneSpec;

    fn test_owner_ref() -> k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
        k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikStandalone".into(),
            name: "test".into(),
            uid: "test-uid".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        }
    }

    #[test]
    fn test_build_standalone_pod_basic() {
        let spec: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let pod = build_standalone_pod("my-chronik", "default", &spec, test_owner_ref(), None);

        assert_eq!(pod.metadata.name.as_deref(), Some("my-chronik"));
        assert_eq!(pod.metadata.namespace.as_deref(), Some("default"));

        let pod_spec = pod.spec.as_ref().unwrap();
        assert_eq!(pod_spec.containers.len(), 1);

        let container = &pod_spec.containers[0];
        assert_eq!(container.name, "chronik-server");
        assert_eq!(
            container.args.as_ref().unwrap(),
            &["start", "--data-dir", "/data"]
        );

        // Check env vars
        let env = container.env.as_ref().unwrap();
        let advertised = env.iter().find(|e| e.name == "CHRONIK_ADVERTISE").unwrap();
        assert_eq!(
            advertised.value.as_deref(),
            Some("my-chronik.default.svc.cluster.local")
        );

        let wal_profile = env
            .iter()
            .find(|e| e.name == "CHRONIK_WAL_PROFILE")
            .unwrap();
        assert_eq!(wal_profile.value.as_deref(), Some("medium"));
    }

    #[test]
    fn test_build_standalone_pod_with_resources() {
        let spec: ChronikStandaloneSpec = serde_json::from_str(
            r#"{"resources": {"requests": {"cpu": "500m", "memory": "1Gi"}, "limits": {"cpu": "2", "memory": "4Gi"}}}"#,
        )
        .unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);

        let container = &pod.spec.as_ref().unwrap().containers[0];
        let resources = container.resources.as_ref().unwrap();
        let requests = resources.requests.as_ref().unwrap();
        assert_eq!(requests.get("cpu").unwrap().0, "500m");
        assert_eq!(requests.get("memory").unwrap().0, "1Gi");
    }

    #[test]
    fn test_build_standalone_pod_ports() {
        let spec: ChronikStandaloneSpec =
            serde_json::from_str(r#"{"kafkaPort": 9093, "unifiedApiPort": 6093}"#).unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);

        let ports = pod.spec.as_ref().unwrap().containers[0]
            .ports
            .as_ref()
            .unwrap();
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].container_port, 9093);
        assert_eq!(ports[1].container_port, 6093);
    }

    /// A pod for an `objectStore` gets the backend, every location setting and
    /// the credentials Secret. It used to get the bucket, region and endpoint
    /// only, so the server ignored them and archived to local disk.
    #[test]
    fn object_store_reaches_the_broker() {
        let spec: ChronikStandaloneSpec = serde_json::from_str(
            r#"{"objectStore": {"backend": "S3", "bucket": "b", "region": "eu-west-1", "endpoint": "http://rustfs:9000", "prefix": "p", "credentialsSecret": "s3-keys"}}"#,
        )
        .unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);
        let container = &pod.spec.as_ref().unwrap().containers[0];
        let env: std::collections::HashMap<String, String> = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|e| Some((e.name.clone(), e.value.clone()?)))
            .collect();
        for (k, v) in [
            ("OBJECT_STORE_BACKEND", "s3"),
            ("S3_BUCKET", "b"),
            ("S3_REGION", "eu-west-1"),
            ("S3_ENDPOINT", "http://rustfs:9000"),
            ("S3_PREFIX", "p"),
            ("S3_DISABLE_SSL", "true"),
        ] {
            assert_eq!(env.get(k).map(String::as_str), Some(v), "{k}");
        }
        let from = container
            .env_from
            .as_ref()
            .expect("credentials from the Secret");
        assert_eq!(from[0].secret_ref.as_ref().unwrap().name, "s3-keys");
    }

    #[test]
    fn other_backends_use_their_own_names() {
        let os: crate::crds::common::ObjectStoreSpec =
            serde_json::from_str(r#"{"backend": "azure", "bucket": "c", "prefix": "p"}"#).unwrap();
        let names: Vec<String> = object_store_env(Some(&os))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            names,
            vec!["OBJECT_STORE_BACKEND", "AZURE_CONTAINER", "AZURE_PREFIX"]
        );
        let os: crate::crds::common::ObjectStoreSpec =
            serde_json::from_str(r#"{"backend": "gcs", "bucket": "g", "endpoint": "https://gcs"}"#)
                .unwrap();
        let names: Vec<String> = object_store_env(Some(&os))
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            names,
            vec!["OBJECT_STORE_BACKEND", "GCS_BUCKET", "GCS_ENDPOINT"]
        );
        assert!(object_store_env(None).is_empty());
        assert!(
            object_store_env_from(Some(&os)).is_none(),
            "no Secret, no envFrom"
        );
    }

    #[test]
    fn test_standalone_labels() {
        let labels = standalone_labels("my-app", "ghcr.io/lspecian/chronik-stream:2.18.3");
        assert_eq!(labels.get(labels::NAME).unwrap(), "chronik-stream");
        assert_eq!(labels.get(labels::INSTANCE).unwrap(), "my-app");
        assert_eq!(labels.get(labels::COMPONENT).unwrap(), "standalone");
        assert_eq!(labels.get(labels::VERSION).unwrap(), "2.18.3");
    }

    #[test]
    fn test_standalone_pod_has_owner_ref() {
        let spec: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);
        let refs = pod.metadata.owner_references.as_ref().unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, "ChronikStandalone");
        assert!(refs[0].controller.unwrap());
    }

    #[test]
    fn test_standalone_pod_probes() {
        let spec: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);

        let container = &pod.spec.as_ref().unwrap().containers[0];
        let liveness = container.liveness_probe.as_ref().unwrap();
        assert!(liveness.tcp_socket.is_some());

        assert!(container.readiness_probe.is_some());
    }

    /// A broker opens its Kafka port only at the end of boot, after replaying
    /// the WAL and the metadata catalog. Without a startup probe the liveness
    /// probe races that boot: one broker holding ~5,600 topics took 114s and was
    /// killed 5s after becoming ready, 701 times over.
    ///
    /// Asserted on the BUILT Pod, both shapes, because that is the object the
    /// kubelet acts on — a helper that returns the right probe proves nothing if
    /// the container does not carry it (the lesson from issue #51).
    #[test]
    fn every_pod_shape_gates_liveness_behind_a_startup_probe() {
        let standalone: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let standalone_pod =
            build_standalone_pod("test", "ns", &standalone, test_owner_ref(), None);

        let cluster: crate::crds::cluster::ChronikClusterSpec =
            serde_json::from_str(r#"{"replicas": 3}"#).unwrap();
        let cluster_pod = build_cluster_node_pod("test", "ns", 1, &cluster, test_owner_ref(), None);

        for (what, pod) in [("standalone", &standalone_pod), ("cluster", &cluster_pod)] {
            let container = &pod.spec.as_ref().unwrap().containers[0];

            let startup = container
                .startup_probe
                .as_ref()
                .unwrap_or_else(|| panic!("{what} pod has no startup probe"));

            assert!(
                startup.tcp_socket.is_some(),
                "{what}: the startup probe must watch the Kafka port"
            );

            let budget = startup.period_seconds.unwrap() * startup.failure_threshold.unwrap();
            assert!(
                budget >= 300,
                "{what}: a boot budget of {budget}s is not enough — a measured boot took 114s \
                 and boot cost grows with the WAL and catalog on disk"
            );

            // The point of the startup probe is that liveness no longer carries
            // the boot budget. A lingering initial delay here would only extend
            // how long a broker that hangs *after* starting is left running.
            let liveness = container.liveness_probe.as_ref().unwrap();
            assert_eq!(
                liveness.initial_delay_seconds, None,
                "{what}: liveness should not re-delay once a startup probe gates it"
            );

            // And both must watch the same port, or the startup probe would
            // hand over to a liveness check of something else entirely.
            assert_eq!(
                startup.tcp_socket.as_ref().unwrap().port,
                liveness.tcp_socket.as_ref().unwrap().port,
                "{what}: startup and liveness must probe the same port"
            );
        }
    }

    #[test]
    fn test_standalone_pod_volume_mount() {
        let spec: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let pod = build_standalone_pod("test", "ns", &spec, test_owner_ref(), None);

        let container = &pod.spec.as_ref().unwrap().containers[0];
        let mounts = container.volume_mounts.as_ref().unwrap();
        assert_eq!(mounts[0].mount_path, "/data");
        assert_eq!(mounts[0].name, "data");

        let volumes = pod.spec.as_ref().unwrap().volumes.as_ref().unwrap();
        assert_eq!(
            volumes[0]
                .persistent_volume_claim
                .as_ref()
                .unwrap()
                .claim_name,
            "test-data"
        );
    }

    /// A cluster node binds the Unified API port its Service exposes; a spec
    /// that sets it itself keeps exactly one entry (and its pod spec).
    #[test]
    fn cluster_nodes_bind_the_unified_api_port_their_service_exposes() {
        use crate::crds::cluster::ChronikClusterSpec;
        let owner = test_owner_ref();
        let api_port = |pod: &Pod| -> Vec<String> {
            pod.spec.as_ref().unwrap().containers[0]
                .env
                .as_ref()
                .unwrap()
                .iter()
                .filter(|e| e.name == "CHRONIK_UNIFIED_API_PORT")
                .map(|e| e.value.clone().unwrap_or_default())
                .collect()
        };

        let spec: ChronikClusterSpec = serde_json::from_str("{}").unwrap();
        for node in 1..=3 {
            let pod = build_cluster_node_pod("c", "ns", node, &spec, owner.clone(), None);
            assert_eq!(
                api_port(&pod),
                vec![spec.unified_api_port.to_string()],
                "node {node}"
            );
        }

        let set: ChronikClusterSpec =
            serde_json::from_str(r#"{"env":[{"name":"CHRONIK_UNIFIED_API_PORT","value":"6092"}]}"#)
                .unwrap();
        let pod = build_cluster_node_pod("c", "ns", 2, &set, owner, None);
        assert_eq!(api_port(&pod), vec!["6092".to_string()]);
    }

    #[test]
    fn test_build_cluster_node_pod() {
        use crate::crds::cluster::ChronikClusterSpec;

        let spec: ChronikClusterSpec = serde_json::from_str("{}").unwrap();
        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikCluster".into(),
            name: "my-cluster".into(),
            uid: "uid-123".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        };

        let pod = build_cluster_node_pod("my-cluster", "default", 1, &spec, owner, None);

        assert_eq!(pod.metadata.name.as_deref(), Some("my-cluster-1"));
        assert_eq!(pod.metadata.namespace.as_deref(), Some("default"));

        let pod_spec = pod.spec.as_ref().unwrap();
        let container = &pod_spec.containers[0];

        // Uses --config for cluster mode
        assert_eq!(
            container.args.as_ref().unwrap(),
            &["start", "--config", "/config/cluster.toml"]
        );

        // Has data + config volume mounts
        let mounts = container.volume_mounts.as_ref().unwrap();
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].mount_path, "/data");
        assert_eq!(mounts[1].mount_path, "/config");

        // Has WAL, Raft, admin ports
        let ports = container.ports.as_ref().unwrap();
        let port_names: Vec<_> = ports.iter().filter_map(|p| p.name.as_deref()).collect();
        assert!(port_names.contains(&"wal"));
        assert!(port_names.contains(&"raft"));
        assert!(port_names.contains(&"admin"));

        // Admin port = 10000 + node_id
        let admin = ports
            .iter()
            .find(|p| p.name.as_deref() == Some("admin"))
            .unwrap();
        assert_eq!(admin.container_port, 10001);

        // Has anti-affinity
        assert!(pod_spec.affinity.is_some());
    }

    #[test]
    fn test_cluster_node_labels() {
        let labels = cluster_node_labels("prod", 2, "chronik:v2.2.23");
        assert_eq!(labels.get(labels::INSTANCE).unwrap(), "prod");
        assert_eq!(labels.get(labels::COMPONENT).unwrap(), "cluster-node");
        assert_eq!(labels.get(labels::NODE_ID).unwrap(), "2");
        assert_eq!(labels.get(labels::CLUSTER_NAME).unwrap(), "prod");
    }

    #[test]
    fn test_cluster_label_selector() {
        let sel = cluster_label_selector("prod");
        assert_eq!(sel.get(labels::INSTANCE).unwrap(), "prod");
        assert_eq!(sel.get(labels::COMPONENT).unwrap(), "cluster-node");
        assert!(!sel.contains_key(labels::NODE_ID));
    }

    #[test]
    fn pod_security_context_defaults_to_fsgroup_1001() {
        let ctx = resolve_pod_security_context(None).expect("should default");
        assert_eq!(ctx.fs_group, Some(1001));
        // Everything else stays unset so we don't surprise the user with
        // narrower defaults than upstream k8s.
        assert!(ctx.run_as_user.is_none());
        assert!(ctx.run_as_group.is_none());
        assert!(ctx.run_as_non_root.is_none());
    }

    #[test]
    fn pod_security_context_empty_override_falls_back_to_default() {
        // An override struct with no fields set means "I want the default"
        // — without this, the user couldn't have a CR with
        // `podSecurityContext: {}` and still get the fsGroup fix.
        let empty = PodSecurityContextSpec::default();
        let ctx = resolve_pod_security_context(Some(&empty)).expect("should default");
        assert_eq!(ctx.fs_group, Some(1001));
    }

    #[test]
    fn pod_security_context_override_wins() {
        let custom = PodSecurityContextSpec {
            fs_group: Some(2000),
            run_as_user: Some(2000),
            run_as_group: Some(2000),
            run_as_non_root: Some(true),
            fs_group_change_policy: Some("OnRootMismatch".into()),
        };
        let ctx = resolve_pod_security_context(Some(&custom)).expect("should resolve");
        assert_eq!(ctx.fs_group, Some(2000));
        assert_eq!(ctx.run_as_user, Some(2000));
        assert_eq!(ctx.run_as_group, Some(2000));
        assert_eq!(ctx.run_as_non_root, Some(true));
        assert_eq!(
            ctx.fs_group_change_policy.as_deref(),
            Some("OnRootMismatch")
        );
    }

    #[test]
    fn pod_security_context_partial_override_keeps_set_fields_and_drops_default_fsgroup() {
        // User sets only `runAsNonRoot: true` (security hardening) — we must
        // honour that EXACTLY, NOT silently merge in our default fsGroup.
        // Otherwise an opinionated operator surprises a hardener.
        let custom = PodSecurityContextSpec {
            run_as_non_root: Some(true),
            ..Default::default()
        };
        let ctx = resolve_pod_security_context(Some(&custom)).expect("should resolve");
        assert_eq!(ctx.run_as_non_root, Some(true));
        assert!(
            ctx.fs_group.is_none(),
            "partial override must not inherit default fsGroup"
        );
    }

    /// The ownership repair must be on unless someone opts out.
    ///
    /// The failure it prevents is a silent write outage: reads keep working, so
    /// the cluster looks healthy while every produce times out.
    #[test]
    fn ownership_repair_runs_by_default() {
        let containers = chown_init_containers(None, "chronik-server:test", "IfNotPresent")
            .expect("must default to on");
        assert_eq!(containers.len(), 1);
        let c = &containers[0];
        assert_eq!(c.name, "fix-data-ownership");

        // It has to be root — chowning someone else's files is the whole job.
        let sc = c
            .security_context
            .as_ref()
            .expect("needs a security context");
        assert_eq!(
            sc.run_as_user,
            Some(0),
            "must run as root or it cannot chown"
        );

        // And it must only touch the data directory.
        let mounts = c.volume_mounts.as_ref().expect("needs the data mount");
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_path, constants::defaults::DATA_DIR);

        let args = c.args.as_ref().expect("needs args").join(" ");
        assert!(args.contains(&format!(
            "chown {}:{}",
            CHRONIK_IMAGE_UID, CHRONIK_IMAGE_UID
        )));
        assert!(
            args.contains(&format!("! -uid {}", CHRONIK_IMAGE_UID)),
            "must only touch entries that are actually wrong, so a healthy \
             volume costs one walk instead of a full recursive chown: {}",
            args
        );
    }

    /// `spec.tls` mounts the Secret read-only and points the broker at it; a
    /// cluster without it gets neither (its Pods must stay as they were).
    #[test]
    fn kafka_tls_mounts_the_secret_and_configures_the_broker() {
        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference::default();
        let plain: crate::crds::cluster::ChronikClusterSpec = serde_json::from_str("{}").unwrap();
        let tls: crate::crds::cluster::ChronikClusterSpec = serde_json::from_str(
            r#"{"tls":{"secretName":"kafka-certs","requireClientCert":true}}"#,
        )
        .unwrap();

        let pod = build_cluster_node_pod("c", "ns", 1, &tls, owner.clone(), None);
        let spec = pod.spec.unwrap();
        let c = &spec.containers[0];
        let env: BTreeMap<_, _> = c
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.clone()))
            .collect();
        assert_eq!(
            env["CHRONIK_TLS_CERT"].as_deref(),
            Some("/etc/chronik/tls/tls.crt")
        );
        assert_eq!(
            env["CHRONIK_TLS_KEY"].as_deref(),
            Some("/etc/chronik/tls/tls.key")
        );
        assert_eq!(
            env["CHRONIK_TLS_CA_CERT"].as_deref(),
            Some("/etc/chronik/tls/ca.crt")
        );
        assert_eq!(
            env["CHRONIK_TLS_REQUIRE_CLIENT_CERT"].as_deref(),
            Some("true")
        );
        let mount = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == KAFKA_TLS_VOLUME)
            .expect("TLS mount");
        assert_eq!(
            (mount.mount_path.as_str(), mount.read_only),
            ("/etc/chronik/tls", Some(true))
        );
        let volume = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == KAFKA_TLS_VOLUME)
            .expect("TLS volume");
        let secret = volume.secret.as_ref().unwrap();
        assert_eq!(secret.secret_name.as_deref(), Some("kafka-certs"));
        assert_eq!(
            secret.default_mode,
            Some(0o440),
            "readable through the default fsGroup"
        );

        let pod = build_cluster_node_pod("c", "ns", 1, &plain, owner, None);
        let spec = pod.spec.unwrap();
        assert!(spec
            .volumes
            .unwrap()
            .iter()
            .all(|v| v.name != KAFKA_TLS_VOLUME));
        assert!(spec.containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| !e.name.starts_with("CHRONIK_TLS")));
    }

    #[test]
    fn ownership_repair_can_be_disabled() {
        assert!(
            chown_init_containers(Some(false), "chronik-server:test", "IfNotPresent").is_none(),
            "a cluster whose PodSecurity policy forbids root containers must be able to opt out"
        );
    }

    /// `fsGroup` does not make the init container redundant.
    ///
    /// The kubelet applies ownership management only to volume types that
    /// support it, and `hostPath` — what microk8s' `standard` class provisions —
    /// is not one. Verified on a real hostPath PVC: a pod with `fsGroup: 1001`
    /// and `runAsUser: 1001` still saw `root:root` files and got
    /// `Permission denied` writing them. So both mechanisms ship, and this test
    /// exists to stop someone removing the init container because the pod
    /// already sets fsGroup.
    #[test]
    fn fsgroup_and_ownership_repair_are_both_present() {
        // fsGroup is still defaulted...
        let ctx = resolve_pod_security_context(None).expect("fsGroup default should still be set");
        assert_eq!(ctx.fs_group, Some(CHRONIK_IMAGE_UID));
        // ...and the init container still runs, because fsGroup does not cover
        // hostPath and that is where the outage happened.
        assert!(
            chown_init_containers(None, "chronik-server:test", "IfNotPresent").is_some(),
            "fsGroup alone does not cover hostPath - the init container must still run"
        );
    }

    /// The init container must actually be ON THE POD, not merely constructible.
    ///
    /// The other tests call `chown_init_containers` directly, so they would all
    /// still pass if the helper were never wired into the PodSpec — which is
    /// precisely how a fix ends up shipping as a no-op. This builds the real Pod
    /// and looks at what Kubernetes would receive.
    #[test]
    fn the_built_pod_carries_the_ownership_repair() {
        use crate::crds::cluster::ChronikClusterSpec;
        use crate::crds::standalone::ChronikStandaloneSpec;

        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikCluster".into(),
            name: "c".into(),
            uid: "u".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        };

        let cluster_spec: ChronikClusterSpec = serde_json::from_str("{}").unwrap();
        let pod = build_cluster_node_pod("c", "default", 1, &cluster_spec, owner.clone(), None);
        let spec = pod.spec.expect("pod needs a spec");
        let inits = spec
            .init_containers
            .expect("cluster pod must carry the ownership-repair init container");
        assert_eq!(inits.len(), 1);
        assert_eq!(inits[0].name, "fix-data-ownership");
        assert_eq!(
            inits[0]
                .security_context
                .as_ref()
                .and_then(|s| s.run_as_user),
            Some(0),
            "it cannot chown another user's files unless it runs as root"
        );
        assert_eq!(
            inits[0]
                .volume_mounts
                .as_ref()
                .map(|m| m[0].mount_path.clone()),
            Some(constants::defaults::DATA_DIR.to_string()),
            "it must be given the data volume, or it repairs nothing"
        );

        let standalone_spec: ChronikStandaloneSpec = serde_json::from_str("{}").unwrap();
        let pod = build_standalone_pod("s", "default", &standalone_spec, owner, None);
        assert!(
            pod.spec
                .expect("pod needs a spec")
                .init_containers
                .is_some_and(|i| i.iter().any(|c| c.name == "fix-data-ownership")),
            "standalone pod must carry it too - the same PVC ownership applies"
        );
    }

    /// The init container runs the same image as the broker, so it has to obey
    /// the same pull policy. `Never` is the case that bites: the image has been
    /// side-loaded onto the node, and a container left on the Kubernetes default
    /// would try to pull it from a registry that does not have it.
    #[test]
    fn the_ownership_repair_follows_the_configured_pull_policy() {
        use crate::crds::cluster::ChronikClusterSpec;

        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikCluster".into(),
            name: "c".into(),
            uid: "u".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        };

        let spec: ChronikClusterSpec =
            serde_json::from_str(r#"{"imagePullPolicy": "Never"}"#).unwrap();
        let pod = build_cluster_node_pod("c", "default", 1, &spec, owner, None);
        let pod_spec = pod.spec.expect("pod needs a spec");

        let init = pod_spec
            .init_containers
            .expect("init container must be present")
            .into_iter()
            .find(|c| c.name == "fix-data-ownership")
            .expect("ownership repair must be present");

        assert_eq!(
            init.image_pull_policy.as_deref(),
            Some("Never"),
            "the repair container must not be left on the Kubernetes default \
             while the broker is pinned to a side-loaded image"
        );
        assert_eq!(
            init.image_pull_policy, pod_spec.containers[0].image_pull_policy,
            "both containers run the same image, so both must pull it the same way"
        );
    }

    /// And opting out must actually remove it from the Pod.
    #[test]
    fn opting_out_removes_it_from_the_built_pod() {
        use crate::crds::cluster::ChronikClusterSpec;

        let spec: ChronikClusterSpec =
            serde_json::from_str(r#"{"fixDataOwnership": false}"#).unwrap();
        assert_eq!(
            spec.fix_data_ownership,
            Some(false),
            "CRD field must deserialize"
        );

        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikCluster".into(),
            name: "c".into(),
            uid: "u".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        };
        let pod = build_cluster_node_pod("c", "default", 1, &spec, owner, None);
        assert!(
            pod.spec
                .expect("pod needs a spec")
                .init_containers
                .is_none(),
            "fixDataOwnership: false must remove the root init container"
        );
    }

    fn inter_broker_env(spec_json: &str) -> Vec<EnvVar> {
        use crate::crds::cluster::ChronikClusterSpec;
        let spec: ChronikClusterSpec = serde_json::from_str(spec_json).unwrap();
        let pod = build_cluster_node_pod("prod", "ns", 1, &spec, test_owner_ref(), None);
        pod.spec.unwrap().containers[0]
            .env
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.name == "CHRONIK_INTER_BROKER_SECRET")
            .collect()
    }

    fn secret_ref_of(e: &EnvVar) -> (String, String) {
        let sel = e
            .value_from
            .as_ref()
            .and_then(|v| v.secret_key_ref.as_ref())
            .expect("must come from a secretKeyRef");
        (sel.name.clone(), sel.key.clone())
    }

    #[test]
    fn a_sasl_cluster_gets_the_inter_broker_secret_by_reference() {
        for mode in ["required", " TRUE ", "1", "yes", "optional"] {
            let env = inter_broker_env(&format!(
                r#"{{"env":[{{"name":"CHRONIK_SASL_ENABLED","value":"{mode}"}}]}}"#
            ));
            assert_eq!(env.len(), 1, "CHRONIK_SASL_ENABLED={mode:?}");
            assert!(env[0].value.is_none(), "the secret must never be a literal");
            assert_eq!(
                secret_ref_of(&env[0]),
                ("prod-inter-broker".to_string(), "secret".to_string())
            );
        }
    }

    #[test]
    fn a_user_supplied_inter_broker_secret_is_used_instead() {
        let env = inter_broker_env(
            r#"{"env":[{"name":"CHRONIK_SASL_ENABLED","value":"required"}],
                "interBrokerSecret":{"name":"mine","key":"s"}}"#,
        );
        assert_eq!(env.len(), 1);
        assert!(env[0].value.is_none());
        assert_eq!(
            secret_ref_of(&env[0]),
            ("mine".to_string(), "s".to_string())
        );
    }

    #[test]
    fn an_inter_broker_secret_already_in_env_is_not_duplicated() {
        let env = inter_broker_env(
            r#"{"env":[{"name":"CHRONIK_SASL_ENABLED","value":"required"},
                       {"name":"CHRONIK_INTER_BROKER_SECRET",
                        "valueFromSecret":{"name":"theirs","key":"k"}}]}"#,
        );
        assert_eq!(env.len(), 1);
        assert_eq!(
            secret_ref_of(&env[0]),
            ("theirs".to_string(), "k".to_string())
        );
    }

    #[test]
    fn a_cluster_without_sasl_gets_no_inter_broker_secret() {
        for json in [
            "{}",
            r#"{"env":[{"name":"CHRONIK_SASL_ENABLED","value":"false"}]}"#,
            // Supplying a secret does not turn SASL on, and a SASL-disabled
            // broker cannot accept the broker login it would trigger.
            r#"{"interBrokerSecret":{"name":"mine","key":"s"}}"#,
        ] {
            assert!(inter_broker_env(json).is_empty(), "spec: {json}");
        }
    }

    /// Emit the Pod the operator would actually create, so it can be applied to
    /// a real cluster and checked rather than asserted about.
    ///
    /// Run with: cargo test -p chronik-operator dump_cluster_pod_yaml -- --nocapture --ignored
    #[test]
    #[ignore = "prints YAML for manual cluster verification"]
    fn dump_cluster_pod_yaml() {
        use crate::crds::cluster::ChronikClusterSpec;

        // CHRONIK_SPEC_JSON, when set, names a file holding a ChronikCluster
        // `.spec`, so the Pod a live spec produces can be diffed across builds.
        let raw = match std::env::var("CHRONIK_SPEC_JSON") {
            Ok(path) => std::fs::read_to_string(path).expect("spec file should be readable"),
            Err(_) => r#"{"image":"chronik-server:v2.14.1","replicas":1}"#.to_string(),
        };
        let spec: ChronikClusterSpec = serde_json::from_str(&raw).unwrap();
        let owner = k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
            api_version: "chronik.io/v1alpha1".into(),
            kind: "ChronikCluster".into(),
            name: "gate".into(),
            uid: "gate-uid".into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        };
        let pod = build_cluster_node_pod("gate", "chronik-perf", 1, &spec, owner, None);
        println!("---BEGIN POD YAML---");
        println!("{}", serde_yaml::to_string(&pod).unwrap());
        println!("---END POD YAML---");
    }
}
