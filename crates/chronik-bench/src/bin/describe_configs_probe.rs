//! Asks a broker for a topic's configs through librdkafka's AdminClient and
//! prints them, one `name=value default=<bool> source=<source>` per line.
//! Exits 1 if the call or the topic's result fails (#192: librdkafka answered
//! "Read underflow" for auto-created topics). Used by
//! `tests/cluster/e2e/describe_configs_librdkafka.sh`.
//!
//! With `PROBE_ALTER="name=value;..."` it first sets the topic's configs to
//! exactly those with librdkafka's AlterConfigs (v2; #204, #205).
//!
//! Usage: describe-configs-probe <bootstrap> <topic> [librdkafka KEY=VALUE ...]

use rdkafka::admin::{AdminClient, AdminOptions, AlterConfig, ResourceSpecifier};
use rdkafka::client::DefaultClientContext;
use rdkafka::config::ClientConfig;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(bootstrap), Some(topic)) = (args.next(), args.next()) else {
        eprintln!("usage: describe-configs-probe <bootstrap> <topic>");
        std::process::exit(2);
    };
    let admin: AdminClient<DefaultClientContext> = ClientConfig::new()
        .set("bootstrap.servers", &bootstrap)
        // Extra librdkafka settings as KEY=VALUE arguments, e.g. the
        // api.version.request=false + broker.version.fallback=0.10.0 that
        // chronik-signal sets (#192).
        .set_extra(args.collect())
        .create()
        .unwrap_or_else(|e| {
            eprintln!("admin client: {e}");
            std::process::exit(1)
        });
    let opts = AdminOptions::new().request_timeout(Some(Duration::from_secs(15)));
    // PROBE_ALTER="name=value;name=value": first send librdkafka's
    // AlterConfigs (v2, #204) with exactly these configs, then describe.
    if let Ok(spec) = std::env::var("PROBE_ALTER") {
        let pairs: Vec<(String, String)> = spec
            .split(';')
            .filter(|p| !p.is_empty())
            .map(|p| match p.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => {
                    eprintln!("PROBE_ALTER entry not name=value: {p}");
                    std::process::exit(2)
                }
            })
            .collect();
        let mut alter = AlterConfig::new(ResourceSpecifier::Topic(&topic));
        for (k, v) in &pairs {
            alter = alter.set(k, v);
        }
        match admin.alter_configs([&alter], &opts).await {
            Ok(results) => {
                for r in results {
                    if let Err((resource, code)) = r {
                        eprintln!("alter_configs {resource:?} refused: {code:?}");
                        std::process::exit(1);
                    }
                }
            }
            Err(e) => {
                eprintln!("alter_configs failed: {e}");
                std::process::exit(1);
            }
        }
    }
    let results = match admin.describe_configs([&ResourceSpecifier::Topic(&topic)], &opts).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("describe_configs failed: {e}");
            std::process::exit(1);
        }
    };
    let mut failed = false;
    for r in results {
        match r {
            Ok(resource) => {
                for e in resource.entries {
                    println!(
                        "{}={} default={} source={:?}",
                        e.name,
                        e.value.as_deref().unwrap_or("<null>"),
                        e.is_default,
                        e.source
                    );
                }
            }
            Err(e) => {
                eprintln!("resource failed: {e:?}");
                failed = true;
            }
        }
    }
    std::process::exit(if failed { 1 } else { 0 });
}

trait SetExtra {
    fn set_extra(&mut self, kv: Vec<String>) -> &mut Self;
}

impl SetExtra for ClientConfig {
    fn set_extra(&mut self, kv: Vec<String>) -> &mut Self {
        for pair in kv {
            match pair.split_once('=') {
                Some((k, v)) => {
                    self.set(k, v);
                }
                None => {
                    eprintln!("not KEY=VALUE: {pair}");
                    std::process::exit(2);
                }
            }
        }
        self
    }
}
