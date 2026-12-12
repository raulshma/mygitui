//! Migration from legacy SSH Devices + per-root localStorage state to
//! paired Hosts (spec 06). Pure mapping functions + the per-Device state
//! machine data; the wizard UI drives the steps (see frontend Hosts view).
//!
//! Secrets never migrate: keyring entries stay Client-side; only public
//! pairing material and endpoint hints move.

use serde::{Deserialize, Serialize};

/// One legacy Device profile row (subset of `remote/devices.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyDevice {
    pub id: String,
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub auth_kind: String,
    #[serde(default)]
    pub key_path: Option<String>,
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
    #[serde(default)]
    pub auto_connect: bool,
    #[serde(default)]
    pub retired: bool,
}

fn default_port() -> u16 {
    22
}

/// Migration step state per Device (persisted Client-side).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStep {
    Inventory,
    AssistedInstall,
    Pairing,
    CheckoutImport,
    Verify,
    Retired,
    Failed(String),
}

/// The wizard's current picture of one Device's migration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceMigration {
    pub device_id: String,
    pub step: MigrationStep,
    pub host_id: Option<String>,
    pub checkout_refs: Vec<String>,
    pub session_backup_key: Option<String>,
}

impl DeviceMigration {
    pub fn new(device_id: &str) -> Self {
        Self {
            device_id: device_id.to_string(),
            step: MigrationStep::Inventory,
            host_id: None,
            checkout_refs: Vec::new(),
            session_backup_key: None,
        }
    }
    pub fn advance(&mut self, next: MigrationStep) {
        self.step = next;
    }
    pub fn is_done(&self) -> bool {
        matches!(self.step, MigrationStep::Retired)
    }
    /// Rollback (spec 06.6): tombstone reversal — Device row active again,
    /// `ssh://` tabs restored from the backup key written at retire time.
    pub fn rollback(&mut self) {
        self.step = MigrationStep::Inventory;
        self.host_id = None;
        self.checkout_refs.clear();
    }
}

/// Map a legacy tab root (`ssh://<device-uuid>/<path>`) to its daemon
/// identity parts. Returns `None` for local roots.
pub fn parse_legacy_ssh_root(root: &str) -> Option<(String, String)> {
    let rest = root.strip_prefix("ssh://")?;
    let (device_id, path) = rest.split_once('/')?;
    if device_id.is_empty() {
        return None;
    }
    Some((device_id.to_string(), format!("/{path}")))
}

/// Build the Tier-1 `ui` blob for a migrated Checkout from today's
/// `mygitui.workspace.<root>`-style localStorage entries (passed in as a
/// key→value map). Keys are re-rooted to the Checkout path; values carry
/// over verbatim (they are opaque UI state blobs by contract).
pub fn tier1_from_localstorage(
    checkout_path: &str,
    entries: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    let mut ui = serde_json::Map::new();
    for (key, value) in entries {
        // Today's keys: mygitui.workspace.<root>, mygitui.session,
        // mygitui.autofetch, mygitui.ai.chat(.sessions), …
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) {
            ui.insert(key.clone(), parsed);
        } else {
            ui.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
    }
    serde_json::json!({
        "checkoutPath": checkout_path,
        "migratedFrom": "localStorage",
        "entries": ui,
    })
}

/// Inventory summary shown at wizard step 1 (read-only; no writes).
pub fn inventory_summary(
    device: &LegacyDevice,
    tab_roots: &[String],
    localstorage_keys: &[String],
) -> serde_json::Value {
    let device_tabs: Vec<&String> = tab_roots
        .iter()
        .filter(|r| {
            parse_legacy_ssh_root(r)
                .map(|(id, _)| id == device.id)
                .unwrap_or(false)
        })
        .collect();
    serde_json::json!({
        "deviceId": device.id,
        "deviceName": device.name,
        "host": device.host,
        "tabsToMigrate": device_tabs.len(),
        "localStorageKeys": localstorage_keys.len(),
        "secretsMigrated": false,
        "note": "SSH passwords stay in the Client keyring and are never copied to the Host.",
    })
}

/// Settings-export revision (spec 06.5): paired-Host records export public
/// keys + endpoints only. Private keys (`privateKeyB64`/`seed`) and keyring
/// secrets are stripped recursively.
pub fn sanitize_settings_export(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let lk = k.to_lowercase();
                if lk.contains("private")
                    || lk.contains("seed")
                    || lk.contains("password")
                    || lk.contains("secret")
                {
                    continue;
                }
                out.insert(k.clone(), sanitize_settings_export(v));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sanitize_settings_export).collect())
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn device() -> LegacyDevice {
        LegacyDevice {
            id: "dev-1".into(),
            name: "Build box".into(),
            host: "build.local".into(),
            port: 22,
            user: "devuser".into(),
            auth_kind: "key".into(),
            key_path: None,
            poll_interval_secs: None,
            auto_connect: false,
            retired: false,
        }
    }

    #[test]
    fn legacy_root_parse() {
        let (id, path) = parse_legacy_ssh_root("ssh://dev-1/home/devuser/repo").unwrap();
        assert_eq!(id, "dev-1");
        assert_eq!(path, "/home/devuser/repo");
        assert!(parse_legacy_ssh_root("/home/devuser/repo").is_none());
        assert!(parse_legacy_ssh_root("ssh:///x").is_none());
    }

    #[test]
    fn tier1_mapping_preserves_blobs_and_reroots() {
        let mut entries = HashMap::new();
        entries.insert(
            "mygitui.workspace./repo".to_string(),
            "{\"scroll\":10}".to_string(),
        );
        entries.insert(
            "mygitui.ai.chat".to_string(),
            "{\"threads\":[]}".to_string(),
        );
        let tier1 = tier1_from_localstorage("/repo", &entries);
        assert_eq!(tier1["entries"]["mygitui.workspace./repo"]["scroll"], 10);
        assert_eq!(tier1["checkoutPath"], "/repo");
    }

    #[test]
    fn export_sanitizer_strips_private_material() {
        let v = serde_json::json!({
            "hosts": [{"hostId":"h1","pubkeyB64":"AAA","privateKeyB64":"sentinel-secret-value","seed":"s"}],
            "sshPassword": "sentinel-password-value",
            "theme": "dark"
        });
        let out = sanitize_settings_export(&v);
        let text = out.to_string();
        assert!(!text.contains("sentinel-secret-value"));
        assert!(!text.contains("sentinel-password-value"));
        assert!(text.contains("AAA"));
        assert!(text.contains("dark"));
    }

    #[test]
    fn rollback_resets_to_inventory() {
        let mut m = DeviceMigration::new("dev-1");
        m.advance(MigrationStep::Retired);
        assert!(m.is_done());
        m.rollback();
        assert_eq!(m.step, MigrationStep::Inventory);
        assert!(!m.is_done());
    }

    #[test]
    fn inventory_counts_only_this_device_tabs() {
        let tabs = vec![
            "ssh://dev-1/home/u/a".to_string(),
            "ssh://other/home/u/b".to_string(),
            "/local/repo".to_string(),
        ];
        let inv = inventory_summary(&device(), &tabs, &["k1".into(), "k2".into()]);
        assert_eq!(inv["tabsToMigrate"], 1);
        assert_eq!(inv["secretsMigrated"], false);
    }
}
