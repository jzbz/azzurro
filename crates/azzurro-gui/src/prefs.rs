//! App-level user preferences persisted under `~/.config/azzurro/prefs`.
//!
//! Covers settings that belong to the desktop controller rather than a single
//! player: Autofill (`x-sovi-ui-autofill: 1`), dB volume readout, startup
//! Default Player, window geometry / Play Queue visibility, and optional DSD
//! conversion folder.

#[cfg(not(test))]
use std::sync::LazyLock;

use bluos::DeviceId;

#[cfg(not(test))]
use crate::store::{Durability, Store};

#[cfg(not(test))]
static STORE: LazyLock<Store> = LazyLock::new(|| Store::named("prefs", Durability::Rename));

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefs {
    pub autofill: bool,
    pub volume_db: bool,
    pub default_player: Option<DeviceId>,
    pub queue_shown: Option<bool>,
    pub window_width: Option<u32>,
    pub window_height: Option<u32>,
    pub dsd_dir: Option<String>,
}

#[cfg(not(test))]
pub fn load() -> Prefs {
    STORE.read().map(|text| parse(&text)).unwrap_or_default()
}

#[cfg(test)]
pub fn load() -> Prefs {
    Prefs::default()
}

#[cfg(not(test))]
pub fn save(prefs: &Prefs) {
    STORE.save(format_prefs(prefs));
}

#[cfg(test)]
pub fn save(_prefs: &Prefs) {}

#[cfg(not(test))]
pub fn flush() {
    STORE.flush();
}

#[cfg(test)]
#[allow(dead_code)]
pub fn flush() {}

fn parse(text: &str) -> Prefs {
    let mut prefs = Prefs::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "autofill" => prefs.autofill = matches!(val, "1" | "true"),
            "volume_db" => prefs.volume_db = matches!(val, "1" | "true"),
            "default_player" => prefs.default_player = val.parse().ok(),
            "queue_shown" => {
                prefs.queue_shown = match val {
                    "1" | "true" => Some(true),
                    "0" | "false" => Some(false),
                    _ => None,
                };
            }
            "window_width" => {
                prefs.window_width = val
                    .parse::<u32>()
                    .ok()
                    .filter(|&w| (640..=7680).contains(&w));
            }
            "window_height" => {
                prefs.window_height = val
                    .parse::<u32>()
                    .ok()
                    .filter(|&h| (480..=4320).contains(&h));
            }
            "dsd_dir" if !val.is_empty() && !val.contains('\n') && !val.contains('\r') => {
                prefs.dsd_dir = Some(val.to_owned());
            }
            _ => {}
        }
    }
    prefs
}

#[cfg_attr(test, allow(dead_code))]
fn format_prefs(prefs: &Prefs) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "autofill={}\n",
        if prefs.autofill { 1 } else { 0 }
    ));
    out.push_str(&format!(
        "volume_db={}\n",
        if prefs.volume_db { 1 } else { 0 }
    ));
    if let Some(id) = prefs.default_player {
        out.push_str(&format!("default_player={id}\n"));
    }
    if let Some(shown) = prefs.queue_shown {
        out.push_str(&format!("queue_shown={}\n", if shown { 1 } else { 0 }));
    }
    if let (Some(w), Some(h)) = (prefs.window_width, prefs.window_height) {
        out.push_str(&format!("window_width={w}\nwindow_height={h}\n"));
    }
    if let Some(dir) = prefs.dsd_dir.as_deref()
        && !dir.is_empty()
        && !dir.contains('\n')
        && !dir.contains('\r')
    {
        out.push_str(&format!("dsd_dir={dir}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_pref_fields() {
        let prefs = Prefs {
            autofill: true,
            volume_db: true,
            default_player: Some("192.0.2.15:11000".parse().unwrap()),
            queue_shown: Some(false),
            window_width: Some(1280),
            window_height: Some(800),
            dsd_dir: Some("/music/dsd".to_owned()),
        };
        let encoded = format_prefs(&prefs);
        assert_eq!(parse(&encoded), prefs);
    }
}
