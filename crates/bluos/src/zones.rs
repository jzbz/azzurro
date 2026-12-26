//! Fixed groups (stereo pairs, surround / home theater zones, and named
//! multi-player groups), hardware pairing, per-channel trim, and Bluetooth
//! output devices.
//!
//! BluOS distinguishes two grouping layers:
//!
//! - **Ad-hoc multi-room groups** sync arbitrary players temporarily via
//!   `/AddSlave?slave=…&port=…` and `/RemoveSlave?slave=…&port=…`.
//! - **Fixed groups** persist on the players themselves and appear as a single
//!   device in the room list. All three fixed-group shapes — **Stereo Pair**,
//!   **Multi-Player Group** (named persistent group), and **Home Theater
//!   Group** (surround) — are created on the master via `/AddSlave` with
//!   `group`, `channelMode`, `slaveChannelMode`, and (for surround) `distance`
//!   and `slaveDistance`.
//!
//! Wire shapes and eligibility rules here follow BluOS Controller 4.18.1.

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::device::DeviceId;
use crate::error::{Error, Result};
use crate::status::SyncStatus;
use crate::xml::{attributes, entity, local_name};

/// Which kind of persistent fixed group a zone master leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixedGroupKind {
    /// Left + Right bonded speakers.
    Stereo,
    /// Two or more speakers permanently grouped under one room name.
    MultiPlayer,
    /// Front (TV) player + rear surround speaker(s).
    Surround,
}

impl FixedGroupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stereo => "stereo",
            Self::MultiPlayer => "multiple",
            Self::Surround => "surround",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stereo => "Stereo Pair",
            Self::MultiPlayer => "Multi-Player Group",
            Self::Surround => "Home Theater Group",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stereo" => Some(Self::Stereo),
            "multiple" | "multi" | "multi-player" => Some(Self::MultiPlayer),
            "surround" | "home-theater" | "hometheater" => Some(Self::Surround),
            _ => None,
        }
    }

    /// Infer the fixed-group kind from `/SyncStatus`'s `channelName`,
    /// `channelMode`, and `distance`, matching the official controller's rule.
    pub fn infer(
        channel_name: Option<&str>,
        channel_mode: Option<&str>,
        distance: Option<f32>,
    ) -> Self {
        if let Some(mode) = channel_mode {
            match mode.trim().to_ascii_lowercase().as_str() {
                "default" => return Self::MultiPlayer,
                "left" | "right" => return Self::Stereo,
                "front" | "side" | "side_left" | "side_right" => return Self::Surround,
                _ => {}
            }
        }
        if let Some(name) = channel_name {
            let lower = name.to_ascii_lowercase();
            if lower.contains("default") {
                return Self::MultiPlayer;
            }
            // Check surround markers before generic "left"/"right" so names
            // like "Side Left" or "Rear Right" are not misclassified as Stereo.
            if lower.contains("front") || lower.contains("side") || lower.contains("rear") {
                return Self::Surround;
            }
            if lower.contains("left") || lower.contains("right") {
                return Self::Stereo;
            }
        }
        if distance.is_some() {
            return Self::Surround;
        }
        Self::Surround
    }
}

/// Role a player takes inside a fixed group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelMode {
    Left,
    Right,
    Front,
    Side,
    SideLeft,
    SideRight,
    Default,
    Subwoofer,
}

impl ChannelMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Front => "front",
            Self::Side => "side",
            Self::SideLeft => "side_left",
            Self::SideRight => "side_right",
            Self::Default => "default",
            Self::Subwoofer => "subwoofer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "front" => Some(Self::Front),
            "side" => Some(Self::Side),
            "side_left" => Some(Self::SideLeft),
            "side_right" => Some(Self::SideRight),
            "default" => Some(Self::Default),
            "subwoofer" => Some(Self::Subwoofer),
            _ => None,
        }
    }

    /// Opposite side for stereo / rear-channel pairs, where one exists.
    pub fn opposite(self) -> Option<Self> {
        match self {
            Self::Left => Some(Self::Right),
            Self::Right => Some(Self::Left),
            Self::SideLeft => Some(Self::SideRight),
            Self::SideRight => Some(Self::SideLeft),
            _ => None,
        }
    }

    /// Human-readable channel suffix for member labels.
    pub fn display_label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Front => "Front",
            Self::Side => "Rear",
            Self::SideLeft => "Side Left",
            Self::SideRight => "Side Right",
            Self::Default => "Group",
            Self::Subwoofer => "Subwoofer",
        }
    }
}

/// One surround slave and its channel / listener distance (in meters).
#[derive(Debug, Clone, PartialEq)]
pub struct SurroundMember {
    pub id: DeviceId,
    pub channel: ChannelMode,
    /// Distance from listener in meters (finite, non-negative).
    pub distance: f32,
}

/// Parameters for creating a persistent fixed group on its master player.
#[derive(Debug, Clone, PartialEq)]
pub enum FixedGroupSpec {
    StereoPair {
        name: String,
        /// `Left` or `Right` for the master; the slave takes the opposite.
        master_channel: ChannelMode,
        slave: DeviceId,
    },
    MultiPlayer {
        name: String,
        slaves: Vec<DeviceId>,
    },
    Surround {
        name: String,
        master_channel: ChannelMode,
        /// Front player distance from listener in meters.
        master_distance: f32,
        slaves: Vec<SurroundMember>,
    },
}

impl FixedGroupSpec {
    /// Build the `/AddSlave` query pairs for this spec, refusing invalid
    /// names, channel combinations, empty slave lists, or non-finite distances.
    pub(crate) fn to_query(&self) -> Result<Vec<(&'static str, String)>> {
        match self {
            Self::StereoPair {
                name,
                master_channel,
                slave,
            } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err(Error::Refused("a fixed group needs a name".to_owned()));
                }
                let slave_channel = match master_channel {
                    ChannelMode::Left => ChannelMode::Right,
                    ChannelMode::Right => ChannelMode::Left,
                    _ => {
                        return Err(Error::Refused(
                            "a stereo pair master must be left or right".to_owned(),
                        ));
                    }
                };
                Ok(vec![
                    ("channelMode", master_channel.as_str().to_owned()),
                    ("group", name.to_owned()),
                    ("ports", slave.port.to_string()),
                    ("slaveChannelMode", slave_channel.as_str().to_owned()),
                    ("slaves", slave.host.to_string()),
                ])
            }
            Self::MultiPlayer { name, slaves } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err(Error::Refused("a fixed group needs a name".to_owned()));
                }
                if slaves.is_empty() {
                    return Err(Error::Refused(
                        "a multi-player group needs at least one additional player".to_owned(),
                    ));
                }
                let mut seen = std::collections::HashSet::with_capacity(slaves.len());
                if slaves.iter().any(|s| !seen.insert(*s)) {
                    return Err(Error::Refused(
                        "a fixed group cannot include the same player twice".to_owned(),
                    ));
                }
                let hosts = slaves
                    .iter()
                    .map(|s| s.host.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let ports = slaves
                    .iter()
                    .map(|s| s.port.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let modes = std::iter::repeat_n("default", slaves.len())
                    .collect::<Vec<_>>()
                    .join(",");
                Ok(vec![
                    ("channelMode", "default".to_owned()),
                    ("group", name.to_owned()),
                    ("ports", ports),
                    ("slaveChannelMode", modes),
                    ("slaves", hosts),
                ])
            }
            Self::Surround {
                name,
                master_channel,
                master_distance,
                slaves,
            } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err(Error::Refused("a fixed group needs a name".to_owned()));
                }
                if *master_channel != ChannelMode::Front {
                    return Err(Error::Refused(
                        "a home theater master must use the front channel".to_owned(),
                    ));
                }
                if !matches!(slaves.len(), 1 | 2) {
                    return Err(Error::Refused(
                        "a home theater group needs one or two rear speakers".to_owned(),
                    ));
                }
                let valid_rears = match slaves.as_slice() {
                    [only] => only.channel == ChannelMode::Side,
                    [a, b] => matches!(
                        (a.channel, b.channel),
                        (ChannelMode::SideLeft, ChannelMode::SideRight)
                            | (ChannelMode::SideRight, ChannelMode::SideLeft)
                    ),
                    _ => false,
                };
                if !valid_rears {
                    return Err(Error::Refused(
                        "rear speakers must be side (1 speaker) or side_left + side_right (2 speakers)"
                            .to_owned(),
                    ));
                }
                let mut seen = std::collections::HashSet::with_capacity(slaves.len());
                if slaves.iter().any(|s| !seen.insert(s.id)) {
                    return Err(Error::Refused(
                        "a home theater group cannot include the same speaker twice".to_owned(),
                    ));
                }
                if !master_distance.is_finite() || *master_distance < 0.0 {
                    return Err(Error::Refused(
                        "master distance must be a finite non-negative value".to_owned(),
                    ));
                }
                for m in slaves {
                    if !m.distance.is_finite() || m.distance < 0.0 {
                        return Err(Error::Refused(
                            "speaker distance must be a finite non-negative value".to_owned(),
                        ));
                    }
                }
                let fmt_dist = |d: f32| {
                    let clean = if d == 0.0 { 0.0 } else { d };
                    format!("{clean:.1}")
                };
                let hosts = slaves
                    .iter()
                    .map(|s| s.id.host.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let ports = slaves
                    .iter()
                    .map(|s| s.id.port.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let modes = slaves
                    .iter()
                    .map(|s| s.channel.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                let distances = slaves
                    .iter()
                    .map(|s| fmt_dist(s.distance))
                    .collect::<Vec<_>>()
                    .join(",");
                Ok(vec![
                    ("channelMode", master_channel.as_str().to_owned()),
                    ("group", name.to_owned()),
                    ("ports", ports),
                    ("slaveChannelMode", modes),
                    ("slaves", hosts),
                    ("distance", fmt_dist(*master_distance)),
                    ("slaveDistance", distances),
                ])
            }
        }
    }
    /// All slave IDs referenced by this spec.
    pub(crate) fn slave_ids(&self) -> Vec<DeviceId> {
        match self {
            Self::StereoPair { slave, .. } => vec![*slave],
            Self::MultiPlayer { slaves, .. } => slaves.clone(),
            Self::Surround { slaves, .. } => slaves.iter().map(|m| m.id).collect(),
        }
    }
}

/// Per-channel dB trim returned by `/SlaveVolume`.
#[derive(Debug, Clone, PartialEq)]
pub struct SlaveVolume {
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub db: f32,
}

/// Parse `<slaveVolume min="-10.0" max="10.0" step="0.5">0.0</slaveVolume>`.
pub fn parse_slave_volume(xml: &str) -> Result<SlaveVolume> {
    if let Some(msg) = parse_error_message(xml) {
        return Err(Error::Refused(msg));
    }
    let mut reader = Reader::from_str(xml);
    let mut saw_elem = false;
    let mut in_elem = false;
    let mut depth: usize = 0;
    let mut min: Option<f32> = None;
    let mut max: Option<f32> = None;
    let mut step: Option<f32> = None;
    let mut text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if local_name(e.name().as_ref()) == "slaveVolume" && !saw_elem {
                    let attrs = attributes(&e);
                    min = attrs.get("min").and_then(|v| finite_f32(v));
                    max = attrs.get("max").and_then(|v| finite_f32(v));
                    step = attrs.get("step").and_then(|v| finite_f32(v));
                    saw_elem = true;
                    in_elem = true;
                }
            }
            Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == "slaveVolume" && !saw_elem {
                    let attrs = attributes(&e);
                    min = attrs.get("min").and_then(|v| finite_f32(v));
                    max = attrs.get("max").and_then(|v| finite_f32(v));
                    step = attrs.get("step").and_then(|v| finite_f32(v));
                    saw_elem = true;
                }
            }
            Ok(Event::Text(e)) if in_elem => {
                text.push_str(e.as_ref());
            }
            Ok(Event::GeneralRef(e)) if in_elem => {
                text.push_str(&entity(e.as_ref()));
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if local_name(e.name().as_ref()) == "slaveVolume" {
                    in_elem = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(Error::Screen(format!("malformed slaveVolume XML: {err}"))),
            _ => {}
        }
    }

    if !saw_elem {
        return Err(Error::Screen("expected <slaveVolume> document".to_owned()));
    }
    if depth != 0 || in_elem {
        return Err(Error::Screen(
            "truncated slaveVolume XML: unclosed element at EOF".to_owned(),
        ));
    }

    let db = finite_f32(&text).unwrap_or(0.0);
    let min = min.unwrap_or(-10.0);
    let max = max.unwrap_or(10.0);
    let step = step.filter(|s| *s > 0.0).unwrap_or(0.5);
    if min > max {
        return Err(Error::Screen("slaveVolume min exceeds max".to_owned()));
    }
    Ok(SlaveVolume { min, max, step, db })
}

/// Secondary speaker awaiting hardware pairing from `/GetUnpairedSlaves`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpairedSlave {
    pub brand: String,
    pub model: String,
    pub model_name: String,
    pub version: String,
    pub mac: String,
    pub pair_url: String,
}

/// Parse `<unpairedSlaves><unpairedSlave .../></unpairedSlaves>`.
pub fn parse_unpaired_slaves(xml: &str) -> Result<Vec<UnpairedSlave>> {
    const MAX_SLAVES: usize = 64;
    if let Some(msg) = parse_error_message(xml) {
        return Err(Error::Refused(msg));
    }
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut saw_root = false;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let closed = matches!(ev, Event::Empty(_));
                if !closed {
                    depth += 1;
                }
                let e = match &ev {
                    Event::Start(e) | Event::Empty(e) => e,
                    _ => unreachable!(),
                };
                let qname = e.name();
                let tag = local_name(qname.as_ref());
                if tag == "unpairedSlaves" {
                    saw_root = true;
                } else if tag == "unpairedSlave" && out.len() < MAX_SLAVES {
                    let attrs = attributes(e);
                    if let Some(pair_url) = attrs.get("pairUrl").filter(|u| !u.is_empty()) {
                        out.push(UnpairedSlave {
                            brand: attrs.get("brand").cloned().unwrap_or_default(),
                            model: attrs.get("model").cloned().unwrap_or_default(),
                            model_name: attrs
                                .get("modelName")
                                .cloned()
                                .or_else(|| attrs.get("model").cloned())
                                .unwrap_or_default(),
                            version: attrs.get("version").cloned().unwrap_or_default(),
                            mac: attrs.get("mac").cloned().unwrap_or_default(),
                            pair_url: pair_url.clone(),
                        });
                    }
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(Error::Screen(format!(
                    "malformed unpairedSlaves XML: {err}"
                )));
            }
            _ => {}
        }
    }

    if !saw_root && out.is_empty() {
        return Err(Error::Screen(
            "expected <unpairedSlaves> document".to_owned(),
        ));
    }
    if depth != 0 {
        return Err(Error::Screen(
            "truncated unpairedSlaves XML: unclosed element at EOF".to_owned(),
        ));
    }
    Ok(out)
}

/// Result returned when pairing a secondary speaker or adding a zone slave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedZoneSlave {
    pub id: DeviceId,
    pub channel_mode: Option<String>,
    pub pair_slave: bool,
}

/// Extract an `<error>` text message from a player XML reply, if present.
pub(crate) fn parse_error_message(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut in_error = false;
    let mut text = String::new();
    let mut attr_msg: Option<String> = None;

    let clean_msg = |raw: &str| {
        let s = crate::client::snippet(raw.trim());
        if s.is_empty() { None } else { Some(s) }
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if local_name(e.name().as_ref()) == "error" => {
                let attrs = attributes(&e);
                attr_msg = attrs
                    .get("message")
                    .or_else(|| attrs.get("detail"))
                    .cloned();
                in_error = true;
            }
            Ok(Event::Empty(e)) if local_name(e.name().as_ref()) == "error" => {
                let attrs = attributes(&e);
                return attrs
                    .get("message")
                    .or_else(|| attrs.get("detail"))
                    .and_then(|s| clean_msg(s))
                    .or_else(|| Some("the player rejected the request".to_owned()));
            }
            Ok(Event::Text(e)) if in_error => {
                text.push_str(e.as_ref());
            }
            Ok(Event::GeneralRef(e)) if in_error => {
                text.push_str(&entity(e.as_ref()));
            }
            Ok(Event::End(e)) if local_name(e.name().as_ref()) == "error" => {
                if let Some(msg) = clean_msg(&text) {
                    return Some(msg);
                }
                return attr_msg
                    .as_deref()
                    .and_then(clean_msg)
                    .or_else(|| Some("the player rejected the request".to_owned()));
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// Parse `<addSlave><zoneSlave id="..." port="..." channelMode="..." pairSlave="true"/></addSlave>`.
pub fn parse_add_slave(xml: &str) -> Result<Option<PairedZoneSlave>> {
    if let Some(msg) = parse_error_message(xml) {
        return Err(Error::Refused(msg));
    }

    let mut reader = Reader::from_str(xml);
    let mut depth: usize = 0;
    let mut found: Option<PairedZoneSlave> = None;
    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let closed = matches!(ev, Event::Empty(_));
                if !closed {
                    depth += 1;
                }
                let e = match &ev {
                    Event::Start(e) | Event::Empty(e) => e,
                    _ => unreachable!(),
                };
                if found.is_none() && local_name(e.name().as_ref()) == "zoneSlave" {
                    let attrs = attributes(e);
                    let host = attrs
                        .get("id")
                        .and_then(|s| s.trim().parse::<std::net::IpAddr>().ok())
                        .map(|ip| ip.to_canonical());
                    let port = attrs
                        .get("port")
                        .and_then(|s| s.trim().parse::<u16>().ok())
                        .unwrap_or(crate::DEFAULT_PORT);
                    if let Some(host) = host
                        && port != 0
                    {
                        let broadcast =
                            matches!(host, std::net::IpAddr::V4(v4) if v4.is_broadcast());
                        if !host.is_unspecified() && !host.is_multicast() && !broadcast {
                            found = Some(PairedZoneSlave {
                                id: DeviceId::new(host, port),
                                channel_mode: attrs.get("channelMode").cloned(),
                                pair_slave: matches!(
                                    attrs.get("pairSlave").map(String::as_str),
                                    Some("true" | "1")
                                ),
                            });
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(Error::Screen(format!("malformed addSlave XML: {err}"))),
            _ => {}
        }
    }
    if depth != 0 {
        return Err(Error::Screen(
            "truncated addSlave XML: unclosed element at EOF".to_owned(),
        ));
    }
    Ok(found)
}

/// Quick audio preset / listening mode setting served at `audioPresetUrl`
/// (e.g. Music / TV / Movie / Late Night / Dirac Live slots).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioPreset {
    /// JSON field name expected when posting the selected value (defaults to `"preset"`).
    pub name: String,
    pub display_name: String,
    pub current: Option<String>,
    pub url: Option<String>,
    pub options: Vec<AudioPresetOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPresetOption {
    pub name: String,
    pub display_name: String,
    pub icon: Option<String>,
}

/// Parse `<setting displayName="..." value="..." url="..."><value name="..." displayName="..."/></setting>`.
pub fn parse_audio_preset(xml: &str) -> Result<AudioPreset> {
    const MAX_OPTIONS: usize = 64;
    if let Some(msg) = parse_error_message(xml) {
        return Err(Error::Refused(msg));
    }
    let mut reader = Reader::from_str(xml);
    let mut out = AudioPreset::default();
    let mut saw_setting = false;
    let mut in_setting = false;
    let mut depth: usize = 0;
    let mut group_urls: Vec<Option<String>> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let closed = matches!(ev, Event::Empty(_));
                if !closed {
                    depth += 1;
                }
                let e = match &ev {
                    Event::Start(e) | Event::Empty(e) => e,
                    _ => unreachable!(),
                };
                let qname = e.name();
                let tag = local_name(qname.as_ref());
                if tag == "menuGroup" {
                    let attrs = attributes(e);
                    let url = attrs.get("url").filter(|u| !u.trim().is_empty()).cloned();
                    if !closed {
                        group_urls.push(url);
                    }
                } else if tag == "setting" && !saw_setting {
                    saw_setting = true;
                    in_setting = !closed;
                    let attrs = attributes(e);
                    out.name = attrs
                        .get("name")
                        .filter(|n| !n.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "preset".to_owned());
                    out.display_name = attrs
                        .get("displayName")
                        .filter(|d| !d.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Audio Preset".to_owned());
                    out.current = attrs.get("value").cloned();
                    out.url = attrs
                        .get("url")
                        .filter(|u| !u.trim().is_empty())
                        .cloned()
                        .or_else(|| group_urls.iter().rev().find_map(|u| u.clone()));
                } else if tag == "value" && in_setting && out.options.len() < MAX_OPTIONS {
                    let attrs = attributes(e);
                    if let Some(name) = attrs.get("name").filter(|n| !n.is_empty()) {
                        let display_name = attrs
                            .get("displayName")
                            .filter(|d| !d.is_empty())
                            .cloned()
                            .unwrap_or_else(|| name.clone());
                        out.options.push(AudioPresetOption {
                            name: name.clone(),
                            display_name,
                            icon: attrs.get("icon").cloned(),
                        });
                    }
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                let qname = e.name();
                let tag = local_name(qname.as_ref());
                if tag == "setting" && in_setting {
                    in_setting = false;
                } else if tag == "menuGroup" {
                    group_urls.pop();
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(Error::Screen(format!("malformed audio preset XML: {err}")));
            }
            _ => {}
        }
    }

    if !saw_setting {
        return Err(Error::Screen(
            "expected <setting> audio preset document".to_owned(),
        ));
    }
    if depth != 0 {
        return Err(Error::Screen(
            "truncated audio preset XML: unclosed element at EOF".to_owned(),
        ));
    }
    Ok(out)
}

/// Snapshot of Bluetooth output devices returned by `/BTDevices`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BluetoothDevices {
    pub etag: Option<String>,
    pub connecting: bool,
    pub devices: Vec<BluetoothDevice>,
}

/// One paired or discovered Bluetooth audio sink (headphones / speaker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub id: String,
    pub name: String,
    pub kind: Option<String>,
    pub mac: Option<String>,
    pub paired: bool,
    pub connecting: bool,
    pub connected: bool,
}

/// Parse `<btdevices etag="..." connecting="..."><device .../></btdevices>`.
pub fn parse_bluetooth_devices(xml: &str) -> Result<BluetoothDevices> {
    const MAX_BT_DEVICES: usize = 128;
    if let Some(msg) = parse_error_message(xml) {
        return Err(Error::Refused(msg));
    }
    let mut reader = Reader::from_str(xml);
    let mut out = BluetoothDevices::default();
    let mut saw_root = false;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(ev @ (Event::Start(_) | Event::Empty(_))) => {
                let closed = matches!(ev, Event::Empty(_));
                if !closed {
                    depth += 1;
                }
                let e = match &ev {
                    Event::Start(e) | Event::Empty(e) => e,
                    _ => unreachable!(),
                };
                let qname = e.name();
                let tag = local_name(qname.as_ref());
                if tag == "btdevices" {
                    saw_root = true;
                    let attrs = attributes(e);
                    out.etag = attrs
                        .get("etag")
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    out.connecting = matches!(
                        attrs.get("connecting").map(String::as_str),
                        Some("true" | "1")
                    );
                } else if tag == "device" && out.devices.len() < MAX_BT_DEVICES {
                    let attrs = attributes(e);
                    let id = attrs.get("id").cloned().unwrap_or_default();
                    if id.is_empty() {
                        continue;
                    }
                    let name = attrs
                        .get("name")
                        .filter(|s| !s.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| id.clone());
                    out.devices.push(BluetoothDevice {
                        id,
                        name,
                        kind: attrs.get("type").cloned(),
                        mac: attrs.get("mac").cloned(),
                        paired: matches!(
                            attrs.get("paired").map(String::as_str),
                            Some("true" | "1")
                        ),
                        connecting: matches!(
                            attrs.get("connecting").map(String::as_str),
                            Some("true" | "1")
                        ),
                        connected: matches!(
                            attrs.get("connected").map(String::as_str),
                            Some("true" | "1")
                        ),
                    });
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(Error::Screen(format!("malformed btdevices XML: {err}"))),
            _ => {}
        }
    }

    if !saw_root {
        return Err(Error::Screen("expected <btdevices> document".to_owned()));
    }
    if depth != 0 {
        return Err(Error::Screen(
            "truncated btdevices XML: unclosed element at EOF".to_owned(),
        ));
    }
    Ok(out)
}

// ── Fixed-group eligibility helpers ────────────────────────────────────────

/// Whether `sync` is a standalone selectable player eligible to enter a new
/// fixed group (not a hub, subwoofer, uninitialized, waiting to pair with a
/// factory secondary, or already grouped).
pub fn is_standalone_candidate(sync: &SyncStatus) -> bool {
    sync.is_selectable()
        && !sync.is_subwoofer()
        && !sync.is_hub()
        && !sync.needs_secondary_player()
        && !sync.is_in_fixed_group()
        && !sync.is_grouped()
}

/// Whether `sync` advertises a given zone option position (e.g. `"left"`,
/// `"right"`, `"front"`, `"side"`, `"side_left"`, `"side_right"`).
pub fn has_zone_option(sync: &SyncStatus, pos: &str) -> bool {
    sync.zone_options.as_ref().is_some_and(|z| {
        z.options
            .iter()
            .any(|o| o.position.trim().eq_ignore_ascii_case(pos))
    })
}

/// Whether `sync` can serve as a zone master for `pos` (`zoneMaster="true"`).
pub fn can_master_zone_option(sync: &SyncStatus, pos: &str) -> bool {
    sync.zone_options.as_ref().is_some_and(|z| {
        z.options
            .iter()
            .any(|o| o.position.trim().eq_ignore_ascii_case(pos) && o.zone_master == Some(true))
    })
}

/// Whether `sync` can join a named Multi-Player fixed group.
pub fn can_join_multi_group(sync: &SyncStatus) -> bool {
    is_standalone_candidate(sync)
        && sync
            .zone_options
            .as_ref()
            .and_then(|z| z.multi)
            .unwrap_or(true)
}

/// Whether `sync` can participate in a Stereo Pair.
pub fn can_join_stereo_pair(sync: &SyncStatus) -> bool {
    is_standalone_candidate(sync)
        && (has_zone_option(sync, "left") || has_zone_option(sync, "right"))
}

/// Whether `sync` can participate in a Home Theater / Surround Group.
pub fn can_join_surround(sync: &SyncStatus) -> bool {
    is_standalone_candidate(sync)
        && (can_master_zone_option(sync, "front")
            || has_zone_option(sync, "side")
            || has_zone_option(sync, "side_left")
            || has_zone_option(sync, "side_right"))
}

fn are_distinct_standalone(selected: &[&SyncStatus]) -> bool {
    if !selected.iter().all(|s| is_standalone_candidate(s)) {
        return false;
    }
    for i in 0..selected.len() {
        for j in (i + 1)..selected.len() {
            if std::ptr::eq(selected[i], selected[j]) {
                return false;
            }
            let a = selected[i].id.trim();
            let b = selected[j].id.trim();
            if !a.is_empty() && a == b {
                return false;
            }
        }
    }
    true
}

/// Whether an exact set of selected players can form a Stereo Pair.
pub fn valid_stereo_selection(selected: &[&SyncStatus]) -> bool {
    if selected.len() != 2 || !are_distinct_standalone(selected) {
        return false;
    }
    let (a, b) = (selected[0], selected[1]);
    (has_zone_option(a, "left") && has_zone_option(b, "right"))
        || (has_zone_option(a, "right") && has_zone_option(b, "left"))
}

/// Whether a pool of candidates contains at least one valid Stereo Pair.
pub fn has_valid_stereo_pair(candidates: &[&SyncStatus]) -> bool {
    for i in 0..candidates.len() {
        for j in (i + 1)..candidates.len() {
            if valid_stereo_selection(&[candidates[i], candidates[j]]) {
                return true;
            }
        }
    }
    false
}

/// Whether `front` can act as the TV/front master given `others` in a surround selection.
pub fn can_be_surround_front_master(front: &SyncStatus, others: &[&SyncStatus]) -> bool {
    if !can_master_zone_option(front, "front") {
        return false;
    }
    match others.len() {
        1 => has_zone_option(others[0], "side"),
        2 => {
            (has_zone_option(others[0], "side_left") && has_zone_option(others[1], "side_right"))
                || (has_zone_option(others[0], "side_right")
                    && has_zone_option(others[1], "side_left"))
        }
        _ => false,
    }
}

/// Whether an exact set of 2 or 3 players can form a Home Theater Group.
pub fn valid_surround_selection(selected: &[&SyncStatus]) -> bool {
    if !matches!(selected.len(), 2 | 3) || !are_distinct_standalone(selected) {
        return false;
    }
    for (idx, &front) in selected.iter().enumerate() {
        let others: Vec<&SyncStatus> = selected
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| (i != idx).then_some(s))
            .collect();
        if can_be_surround_front_master(front, &others) {
            return true;
        }
    }
    false
}

/// Whether a pool of candidates contains at least one valid Home Theater Group.
pub fn has_valid_surround_group(candidates: &[&SyncStatus]) -> bool {
    for i in 0..candidates.len() {
        for j in (i + 1)..candidates.len() {
            if valid_surround_selection(&[candidates[i], candidates[j]]) {
                return true;
            }
            for k in (j + 1)..candidates.len() {
                if valid_surround_selection(&[candidates[i], candidates[j], candidates[k]]) {
                    return true;
                }
            }
        }
    }
    false
}

fn finite_f32(raw: &str) -> Option<f32> {
    raw.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_from(xml: &str) -> SyncStatus {
        quick_xml::de::from_str(xml).expect("valid SyncStatus fixture")
    }

    #[test]
    fn fixed_group_spec_builds_wire_queries_for_all_three_types() {
        let slave_a: DeviceId = "192.0.2.11:11000".parse().unwrap();
        let slave_b: DeviceId = "192.0.2.12:11000".parse().unwrap();

        let stereo = FixedGroupSpec::StereoPair {
            name: "Living Room".into(),
            master_channel: ChannelMode::Left,
            slave: slave_a,
        }
        .to_query()
        .unwrap();
        assert!(stereo.contains(&("channelMode", "left".into())));
        assert!(stereo.contains(&("slaveChannelMode", "right".into())));
        assert!(stereo.contains(&("group", "Living Room".into())));
        assert!(stereo.contains(&("slaves", "192.0.2.11".into())));
        assert!(stereo.contains(&("ports", "11000".into())));

        let multi = FixedGroupSpec::MultiPlayer {
            name: "Downstairs".into(),
            slaves: vec![slave_a, slave_b],
        }
        .to_query()
        .unwrap();
        assert!(multi.contains(&("channelMode", "default".into())));
        assert!(multi.contains(&("slaveChannelMode", "default,default".into())));
        assert!(multi.contains(&("slaves", "192.0.2.11,192.0.2.12".into())));
        assert!(multi.contains(&("ports", "11000,11000".into())));

        let surround = FixedGroupSpec::Surround {
            name: "Cinema".into(),
            master_channel: ChannelMode::Front,
            master_distance: 2.5,
            slaves: vec![
                SurroundMember {
                    id: slave_a,
                    channel: ChannelMode::SideLeft,
                    distance: 1.6,
                },
                SurroundMember {
                    id: slave_b,
                    channel: ChannelMode::SideRight,
                    distance: 1.8,
                },
            ],
        }
        .to_query()
        .unwrap();
        assert!(surround.contains(&("channelMode", "front".into())));
        assert!(surround.contains(&("slaveChannelMode", "side_left,side_right".into())));
        assert!(surround.contains(&("distance", "2.5".into())));
        assert!(surround.contains(&("slaveDistance", "1.6,1.8".into())));
    }

    #[test]
    fn fixed_group_spec_rejects_bad_inputs() {
        let slave: DeviceId = "192.0.2.11:11000".parse().unwrap();
        assert!(
            FixedGroupSpec::StereoPair {
                name: "  ".into(),
                master_channel: ChannelMode::Left,
                slave,
            }
            .to_query()
            .is_err()
        );
        assert!(
            FixedGroupSpec::StereoPair {
                name: "Bad".into(),
                master_channel: ChannelMode::Front,
                slave,
            }
            .to_query()
            .is_err()
        );
        assert!(
            FixedGroupSpec::Surround {
                name: "Bad".into(),
                master_channel: ChannelMode::Front,
                master_distance: f32::NAN,
                slaves: vec![SurroundMember {
                    id: slave,
                    channel: ChannelMode::Side,
                    distance: 1.6,
                }],
            }
            .to_query()
            .is_err()
        );
    }

    #[test]
    fn parses_slave_volume_unpaired_slaves_add_slave_and_bt_devices() {
        let sv = parse_slave_volume(
            r#"<slaveVolume min="-10.0" max="10.0" step="0.5">-2.5</slaveVolume>"#,
        )
        .unwrap();
        assert_eq!(sv.min, -10.0);
        assert_eq!(sv.max, 10.0);
        assert_eq!(sv.step, 0.5);
        assert_eq!(sv.db, -2.5);

        let unpaired = parse_unpaired_slaves(
            r#"<unpairedSlaves><unpairedSlave brand="Bluesound" model="P130" modelName="PULSE M" version="4.16.6" mac="AA:BB:CC:DD:EE:FF" pairUrl="/AddSlave?slave=192.0.2.20&amp;port=11000&amp;pairSlave=1"/></unpairedSlaves>"#,
        )
        .unwrap();
        assert_eq!(unpaired.len(), 1);
        assert_eq!(unpaired[0].model_name, "PULSE M");
        assert!(unpaired[0].pair_url.contains("pairSlave=1"));

        let paired = parse_add_slave(
            r#"<addSlave><zoneSlave id="192.0.2.20" port="11000" channelMode="right" pairSlave="true"/></addSlave>"#,
        )
        .unwrap()
        .expect("zoneSlave present");
        assert_eq!(paired.id.to_string(), "192.0.2.20:11000");
        assert_eq!(paired.channel_mode.as_deref(), Some("right"));
        assert!(paired.pair_slave);

        assert!(parse_add_slave(r#"<error>already paired</error>"#).is_err());

        let bt = parse_bluetooth_devices(
            r#"<btdevices etag="4" connecting="false"><device id="00:11:22:33:44:55" name="HD 650" type="headphones" mac="00:11:22:33:44:55" paired="true" connecting="false" connected="true"/></btdevices>"#,
        )
        .unwrap();
        assert_eq!(bt.etag.as_deref(), Some("4"));
        assert!(!bt.connecting);
        assert_eq!(bt.devices.len(), 1);
        assert_eq!(bt.devices[0].name, "HD 650");
        assert!(bt.devices[0].connected);
    }

    #[test]
    fn eligibility_checks_stereo_multi_and_surround_rules() {
        let soundbar = sync_from(
            r#"<SyncStatus etag="1" id="192.0.2.1:11000" name="TV" model="SB" initialized="true"><zoneOptions><option zoneMaster="true">front</option></zoneOptions></SyncStatus>"#,
        );
        let amp = sync_from(
            r#"<SyncStatus etag="1" id="192.0.2.2:11000" name="Amp" model="N330" initialized="true"><zoneOptions><option zoneMaster="true">front</option><option>side</option></zoneOptions></SyncStatus>"#,
        );
        let flex_a = sync_from(
            r#"<SyncStatus etag="1" id="192.0.2.3:11000" name="Flex A" model="P100" initialized="true"><zoneOptions><option>left</option><option>right</option><option>side_left</option><option>side_right</option></zoneOptions></SyncStatus>"#,
        );
        let flex_b = sync_from(
            r#"<SyncStatus etag="1" id="192.0.2.4:11000" name="Flex B" model="P100" initialized="true"><zoneOptions><option>left</option><option>right</option><option>side_left</option><option>side_right</option></zoneOptions></SyncStatus>"#,
        );

        assert!(valid_stereo_selection(&[&flex_a, &flex_b]));
        assert!(!valid_stereo_selection(&[&soundbar, &flex_a]));
        assert!(valid_surround_selection(&[&soundbar, &amp]));
        assert!(valid_surround_selection(&[&soundbar, &flex_a, &flex_b]));
        assert!(!valid_surround_selection(&[&soundbar, &flex_a]));
        assert!(can_be_surround_front_master(&soundbar, &[&amp]));
        assert!(!can_be_surround_front_master(&flex_a, &[&soundbar]));
    }

    #[test]
    fn fixed_group_inference_validation_and_audio_preset_parsing() {
        // "Side Left" in channel_name classifies as Surround, not Stereo.
        assert_eq!(
            FixedGroupKind::infer(None, Some("Side Left"), None),
            FixedGroupKind::Surround
        );
        assert_eq!(
            FixedGroupKind::infer(Some("left"), Some("Front Left"), None),
            FixedGroupKind::Stereo
        );

        let a: DeviceId = "192.0.2.11:11000".parse().unwrap();
        let b: DeviceId = "192.0.2.12:11000".parse().unwrap();

        // Duplicate slaves rejected.
        assert!(
            FixedGroupSpec::MultiPlayer {
                name: "Dup".into(),
                slaves: vec![a, a],
            }
            .to_query()
            .is_err()
        );
        // Surround rejects non-Front master and mismatched rear modes, normalizes -0.0.
        assert!(
            FixedGroupSpec::Surround {
                name: "Bad".into(),
                master_channel: ChannelMode::Left,
                master_distance: 2.0,
                slaves: vec![SurroundMember {
                    id: a,
                    channel: ChannelMode::Side,
                    distance: 1.5,
                }],
            }
            .to_query()
            .is_err()
        );
        assert!(
            FixedGroupSpec::Surround {
                name: "Bad2".into(),
                master_channel: ChannelMode::Front,
                master_distance: 2.0,
                slaves: vec![
                    SurroundMember {
                        id: a,
                        channel: ChannelMode::SideLeft,
                        distance: 1.5,
                    },
                    SurroundMember {
                        id: b,
                        channel: ChannelMode::SideLeft,
                        distance: 1.5,
                    },
                ],
            }
            .to_query()
            .is_err()
        );
        let ok = FixedGroupSpec::Surround {
            name: "Cinema".into(),
            master_channel: ChannelMode::Front,
            master_distance: -0.0,
            slaves: vec![SurroundMember {
                id: a,
                channel: ChannelMode::Side,
                distance: -0.0,
            }],
        }
        .to_query()
        .unwrap();
        assert!(ok.contains(&("distance", "0.0".into())));
        assert!(ok.contains(&("slaveDistance", "0.0".into())));

        // parse_audio_preset inherits menuGroup url, captures field name, stops at </setting>.
        let preset = parse_audio_preset(
            r#"<settings><menuGroup url="/AudioPreset"><setting id="ap" name="audioMode" value="movie"><value name="music" displayName="Music"/><value name="movie" displayName="Movie"/></setting><setting id="other"><value name="x" displayName="Other"/></setting></menuGroup></settings>"#,
        )
        .expect("audio preset");
        assert_eq!(preset.url.as_deref(), Some("/AudioPreset"));
        assert_eq!(preset.name, "audioMode");
        assert_eq!(preset.current.as_deref(), Some("movie"));
        assert_eq!(preset.options.len(), 2);

        // Truncated XML rejected.
        assert!(parse_audio_preset("<settings><setting id=\"ap\">").is_err());

        // Duplicate player in stereo selection rejected.
        let flex = sync_from(
            r#"<SyncStatus etag="1" id="192.0.2.3:11000" name="Flex" model="P100" initialized="true"><zoneOptions><option>left</option><option>right</option></zoneOptions></SyncStatus>"#,
        );
        assert!(!valid_stereo_selection(&[&flex, &flex]));
    }
}
