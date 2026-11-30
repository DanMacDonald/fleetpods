use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::types::Address;

pub fn load() -> HashMap<Address, String> {
    let mut labels = HashMap::new();
    if let Some(path) = fleet_path() {
        merge(&mut labels, &path, false);
    }
    if let Some(path) = legacy_path() {
        merge(&mut labels, &path, true);
    }
    if let Some(path) = fleet_path() {
        let _ = save(&path, &labels);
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
    let label = label.trim();
    let address_parts: Vec<_> = label.split([':', '-']).collect();
    if label.is_empty()
        || label.len() > 248
        || label.chars().any(char::is_control)
        || Address::parse(label).is_some()
        || (address_parts.len() >= 3
            && address_parts
                .iter()
                .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit())))
        || matches!(label.to_ascii_lowercase().as_str(), "unknown" | "apple device")
    {
        None
    } else {
        Some(label)
    }
}

pub fn store(labels: &HashMap<Address, String>) -> std::io::Result<()> {
    let path = fleet_path().ok_or_else(|| std::io::Error::other("no config directory"))?;
    save(&path, labels)
}

fn merge(labels: &mut HashMap<Address, String>, path: &Path, fill_gaps: bool) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(rows) = document.get("devices").and_then(|value| value.as_array()) else {
        return;
    };
    for row in rows {
        let kind = row.get("kind").and_then(|value| value.as_str()).unwrap_or("apple");
        if kind != "apple" {
            continue;
        }
        let Some(address) =
            row.get("address").and_then(|value| value.as_str()).and_then(Address::parse)
        else {
            continue;
        };
        let Some(label) = row.get("label").and_then(|value| value.as_str()) else {
            continue;
        };
        if omarchy_label(label) {
            continue;
        }
        let Some(label) = valid_label(label) else {
            continue;
        };
        if fill_gaps {
            labels
                .entry(address)
                .and_modify(|saved| {
                    if generic_label(saved) && !generic_label(label) {
                        *saved = label.to_string();
                    }
                })
                .or_insert_with(|| label.to_string());
        } else {
            labels.insert(address, label.to_string());
        }
    }
}

fn save(path: &Path, labels: &HashMap<Address, String>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut rows: Vec<_> = labels
        .iter()
        .map(|(address, label)| {
            serde_json::json!({
                "address": address.display(),
                "kind": "apple",
                "label": label,
            })
        })
        .collect();
    rows.sort_by(|left, right| left["address"].as_str().cmp(&right["address"].as_str()));
    let text = serde_json::to_string_pretty(&serde_json::json!({ "devices": rows }))
        .unwrap_or_else(|_| "{}".to_string());
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
}

fn fleet_path() -> Option<PathBuf> {
    Some(config_home()?.join("fleetpods/devices.json"))
}

fn legacy_path() -> Option<PathBuf> {
    Some(config_home()?.join("omnipods/devices.json"))
}
