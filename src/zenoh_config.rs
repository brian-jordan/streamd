//! Zenoh config: loopback only.

use anyhow::{Result, anyhow};

/// streamd: connects to camerad, retrying until it is up.
pub const SUBSCRIBER: &str = r#"{
  listen: { endpoints: [] },
  connect: { endpoints: ["tcp/127.0.0.1:7447"] },
  scouting: { multicast: { enabled: false } },
}"#;

/// camerad's config, for the test pattern.
pub const PUBLISHER: &str = r#"{
  listen: { endpoints: ["tcp/127.0.0.1:7447"] },
  scouting: { multicast: { enabled: false } },
}"#;

pub fn load(json5: &str, namespace: Option<&str>) -> Result<zenoh::Config> {
    let mut config =
        zenoh::Config::from_json5(json5).map_err(|e| anyhow!("parsing the Zenoh config: {e}"))?;
    if let Some(namespace) = namespace {
        config
            .insert_json5("namespace", &format!("{namespace:?}"))
            .map_err(|e| anyhow!("setting Zenoh namespace {namespace:?}: {e}"))?;
    }
    Ok(config)
}
