use crate::types::Address;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
pub fn load() -> HashMap<Address, String> {
    let mut labels = HashMap::new();
    if let Some(path) = fleet_path() {
        merge(&mut labels, &path, false);
        let before = labels.clone();
        if let Some(cfg) = crate::linux::os::xdg_dir("XDG_CONFIG_HOME", ".config") {
            merge(&mut labels, &cfg.join("omnipods/devices.json"), true);
        }
        if labels != before {
            let _ = save(&path, &labels);
        }
    }
    labels
}
pub fn omarchy_label(label: &str) -> bool {
    label.trim().to_ascii_lowercase().starts_with("omarchy")
}
pub fn generic_label(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "mac" | "iphone" | "ipad" | "ipod" | "apple watch"
    )
}
pub fn valid_label(label: &str) -> Option<&str> {
    let l = label.trim();
    let parts: Vec<_> = l.split([':', '-']).collect();
    let bad = l.is_empty()
        || l.len() > 248
        || l.chars().any(char::is_control)
        || Address::parse(l).is_some()
        || (parts.len() >= 3
            && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())))
        || matches!(l.to_ascii_lowercase().as_str(), "unknown" | "apple device");
    (!bad).then_some(l)
}
pub fn store(labels: &HashMap<Address, String>) -> std::io::Result<()> {
    save(&fleet_path().ok_or_else(|| std::io::Error::other("no config directory"))?, labels)
}
fn merge(labels: &mut HashMap<Address, String>, path: &Path, fill_gaps: bool) {
    let Ok(doc) = fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .ok_or(())
    else {
        return;
    };
    let Some(rows) = doc.get("devices").and_then(|v| v.as_array()) else { return };
    for row in rows {
        let s = |k| row.get(k).and_then(|v| v.as_str());
        if s("kind").unwrap_or("apple") != "apple" {
            continue;
        }
        let Some(addr) = s("address").and_then(Address::parse) else { continue };
        let Some(label) = s("label").filter(|l| !omarchy_label(l)).and_then(valid_label) else {
            continue;
        };
        if fill_gaps {
            labels
                .entry(addr)
                .and_modify(|saved| {
                    if generic_label(saved) && !generic_label(label) {
                        *saved = label.to_string();
                    }
                })
                .or_insert_with(|| label.to_string());
        } else {
            labels.insert(addr, label.to_string());
        }
    }
}
fn save(path: &Path, labels: &HashMap<Address, String>) -> std::io::Result<()> {
    let mut rows: Vec<_> = labels
        .iter()
        .map(|(a, l)| serde_json::json!({"address": a.display(), "kind": "apple", "label": l}))
        .collect();
    rows.sort_by(|a, b| a["address"].as_str().cmp(&b["address"].as_str()));
    let text = serde_json::to_string_pretty(&serde_json::json!({ "devices": rows }))
        .unwrap_or_else(|_| "{}".into());
    crate::linux::os::write_private_atomic(path, text.as_bytes(), "json.tmp", false)
}
fn fleet_path() -> Option<PathBuf> {
    Some(crate::linux::os::xdg_dir("XDG_CONFIG_HOME", ".config")?.join("fleetpods/devices.json"))
}
