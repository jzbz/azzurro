//! The two documents a controller reads constantly.
//!
//! `/SyncStatus` describes the player — what it is, what it is called, how loud
//! it is, and who it is grouped with. `/Status` describes what it is doing.
//! Both carry an `etag`, and `/Status` accepts one back to long-poll on; see
//! [`crate::StatusWatch`].
//!
//! Every field beyond identity is optional. A player on an HDMI input reports
//! nothing about artists or track length; one playing a stream reports no input
//! id. Modeling that as `Option` rather than empty strings keeps "the player
//! did not say" distinct from "the player said nothing".

use std::borrow::Cow;

use serde::Deserialize;

use crate::device::DeviceId;

/// A number the player may leave blank.
///
/// quick-xml hands an empty element to an `Option` as present and empty, and a
/// `u32` refuses `""` — so a single `<secs></secs>` failed the whole of
/// `/Status`, and took every other field down with it. The player does send
/// one now and then while it changes input. Every number here is optional
/// already, so one left blank, or written as something that is not a number,
/// reads as one the player did not say. `default` has to sit beside this on
/// each field: a `deserialize_with` no longer lets a missing element be `None`.
pub(crate) fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    Ok(raw.and_then(|raw| raw.trim().parse().ok()))
}

/// A finite `f32` that may arrive blank, non-numeric, `NaN`, or `inf`.
pub(crate) fn lenient_finite_f32<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(lenient::<D, f32>(deserializer)?.filter(|v| v.is_finite()))
}

/// A finite `f64` that may arrive blank, non-numeric, `NaN`, or `inf`.
pub(crate) fn lenient_finite_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(lenient::<D, f64>(deserializer)?.filter(|v| v.is_finite()))
}

/// A boolean attribute/element that may arrive as `true`/`false`, `1`/`0`, or
/// blank (which parses as `None` rather than failing the whole document).
pub(crate) fn lenient_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    Ok(
        raw.and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }),
    )
}

/// `/SyncStatus` — the player itself, and its grouping.
#[derive(Debug, Clone, Deserialize)]
pub struct SyncStatus {
    #[serde(rename = "@etag")]
    pub etag: String,
    /// The player's own idea of its address, as `host:port`.
    #[serde(rename = "@id")]
    pub id: String,
    /// Only present when `id` is a bare host rather than `host:port`.
    #[serde(rename = "@port", default, deserialize_with = "lenient")]
    pub port: Option<u16>,
    #[serde(rename = "@name")]
    pub name: String,
    /// Short model code, e.g. `N330`.
    #[serde(rename = "@model")]
    pub model: String,
    /// Marketing name, e.g. `POWERNODE`.
    #[serde(rename = "@modelName")]
    pub model_name: Option<String>,
    #[serde(rename = "@brand")]
    pub brand: Option<String>,
    /// Broad kind: `streamer-amplifier`, `speaker`, `subwoofer`, `hub`, etc.
    #[serde(rename = "@class")]
    pub class: Option<String>,
    /// Player artwork, as a path on the player itself.
    #[serde(rename = "@icon")]
    pub icon: Option<String>,
    #[serde(rename = "@mac")]
    pub mac: Option<String>,
    /// BluOS firmware version.
    #[serde(rename = "@version")]
    pub version: Option<String>,
    #[serde(rename = "@volume", default, deserialize_with = "lenient")]
    pub volume: Option<i32>,
    #[serde(rename = "@db", default, deserialize_with = "lenient_finite_f32")]
    pub db: Option<f32>,
    #[serde(rename = "@mute", default, deserialize_with = "lenient")]
    pub mute: Option<u8>,
    #[serde(rename = "@fixedVolume", default, deserialize_with = "lenient_bool")]
    pub fixed_volume: Option<bool>,
    #[serde(rename = "@schemaVersion", default, deserialize_with = "lenient")]
    pub schema_version: Option<u32>,
    #[serde(rename = "@initialized", default, deserialize_with = "lenient_bool")]
    pub initialized: Option<bool>,

    /// Ad-hoc multi-room group name (e.g. `"Living Room + Kitchen"`).
    #[serde(rename = "@group")]
    pub group_name: Option<String>,
    /// Fixed-group (zone) name on the fixed-group master (e.g. `"Cinema"`).
    #[serde(rename = "@zone")]
    pub zone: Option<String>,
    /// True on a fixed-group master.
    #[serde(rename = "@zoneMaster", default, deserialize_with = "lenient_bool")]
    pub zone_master: Option<bool>,
    /// True on modern firmware (3.16+) that edits fixed groups via `/Settings?id=zone`.
    #[serde(rename = "@zoneController", default, deserialize_with = "lenient_bool")]
    pub zone_controller: Option<bool>,
    /// Endpoint path to dissolve this fixed group (when provided by firmware).
    #[serde(rename = "@zoneUngroup")]
    pub zone_ungroup: Option<String>,
    /// Attribute on a fixed-group slave (pre-3.16 and modern firmware).
    #[serde(rename = "@zoneSlave")]
    pub zone_slave_attr: Option<String>,
    /// True when this player is a managed fixed-group slave.
    #[serde(
        rename = "@managedZoneSlave",
        default,
        deserialize_with = "lenient_bool"
    )]
    pub managed_zone_slave: Option<bool>,
    /// Channel role in a fixed group: `left`, `right`, `front`, `side`, `side_left`, `side_right`, `default`.
    #[serde(rename = "@channelMode")]
    pub channel_mode: Option<String>,
    /// Human-readable channel name reported by the player.
    #[serde(rename = "@channelName")]
    pub channel_name: Option<String>,
    /// Listener distance in meters for surround zones.
    #[serde(rename = "@distance", default, deserialize_with = "lenient_finite_f32")]
    pub distance: Option<f32>,
    /// True when a subwoofer is paired with this player.
    #[serde(rename = "@hasSubwoofer", default, deserialize_with = "lenient_bool")]
    pub has_subwoofer: Option<bool>,
    /// True on secondary factory-paired units that cannot be selected independently.
    #[serde(rename = "@pairSlaveOnly", default, deserialize_with = "lenient_bool")]
    pub pair_slave_only: Option<bool>,
    /// True while this player is waiting to pair with a secondary unit.
    #[serde(rename = "@waitingToPair", default, deserialize_with = "lenient_bool")]
    pub waiting_to_pair: Option<bool>,
    #[serde(
        rename = "@waitingToPairDuration",
        default,
        deserialize_with = "lenient"
    )]
    pub waiting_to_pair_duration: Option<u32>,

    /// Present when this player is a slave in a group: the master's address.
    ///
    /// Shape confirmed against the official controller's own parser, which
    /// reads the IP from the element's text and the port from an attribute.
    /// Not exercised against hardware — only one player has been available.
    pub master: Option<Master>,
    /// Present when this player is a group master: one entry per slave.
    #[serde(default, rename = "slave")]
    pub slaves: Vec<Slave>,
    /// Present on modern fixed-group masters: bonded zone members.
    #[serde(default, rename = "zoneSlave")]
    pub zone_slaves: Vec<ZoneSlave>,

    #[serde(rename = "zoneOptions")]
    pub zone_options: Option<ZoneOptions>,
    /// Presence means this player can pair wirelessly with a Subwoofer+.
    #[serde(rename = "pairWithSub")]
    pub pair_with_sub: Option<Present>,
    /// Presence means this player supports Bluetooth audio output (headphones).
    #[serde(rename = "bluetoothOutput")]
    pub bluetooth_output: Option<BluetoothOutput>,
    /// URL to the quick audio preset / listening mode setting.
    #[serde(rename = "audioPresetUrl")]
    pub audio_preset_url: Option<UrlAttr>,
    /// Legacy soundbar audio preset URL fallback.
    #[serde(rename = "soundbar_settings")]
    pub soundbar_settings: Option<UrlAttr>,
    /// External chassis inputs (e.g. NAD / DALI Sound Hub).
    #[serde(rename = "externalSource")]
    pub external_source: Option<ExternalSource>,
    /// L/R channel swap endpoint and test sound URL for paired speakers.
    #[serde(rename = "lrSwap")]
    pub lr_swap: Option<LrSwap>,
    /// Per-channel dB trim on pre-3.16 fixed-group slaves.
    #[serde(rename = "slaveVolume")]
    pub slave_volume: Option<String>,
    /// Battery status icon override (portable players).
    #[serde(rename = "battery")]
    pub battery: Option<Battery>,
}

/// Marker for an empty presence element such as `<pairWithSub/>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Present {}

/// Wrapper for `<audioPresetUrl url="..."/>` and `<soundbar_settings url="..."/>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct UrlAttr {
    #[serde(rename = "@url")]
    pub url: Option<String>,
}

/// `<battery icon="..."/>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Battery {
    #[serde(rename = "@icon")]
    pub icon: Option<String>,
}

/// `<bluetoothOutput name="..." codec="..."/>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct BluetoothOutput {
    #[serde(rename = "@name")]
    pub name: Option<String>,
    #[serde(rename = "@codec")]
    pub codec: Option<String>,
}

/// `<lrSwap url="..." testSound="..."/>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct LrSwap {
    #[serde(rename = "@url")]
    pub url: Option<String>,
    #[serde(rename = "@testSound")]
    pub test_sound: Option<String>,
}

/// `<externalSource id="0" name="HDMI" isBluos="false"><item .../></externalSource>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ExternalSource {
    #[serde(rename = "@id", default, deserialize_with = "lenient")]
    pub id: Option<i32>,
    #[serde(rename = "@name")]
    pub name: Option<String>,
    #[serde(rename = "@isBluos", default, deserialize_with = "lenient_bool")]
    pub is_bluos: Option<bool>,
    #[serde(default, rename = "item")]
    pub items: Vec<ExternalSourceItem>,
}

/// One selectable chassis input inside `<externalSource>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ExternalSourceItem {
    #[serde(rename = "@id", default, deserialize_with = "lenient")]
    pub id: Option<i32>,
    #[serde(rename = "@name", default)]
    pub name: String,
    #[serde(rename = "@isBluos", default, deserialize_with = "lenient_bool")]
    pub is_bluos: Option<bool>,
}

/// One bonded zone member nested under a modern fixed-group master's `/SyncStatus`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ZoneSlave {
    #[serde(rename = "@id")]
    pub id: Option<String>,
    #[serde(rename = "@port", default, deserialize_with = "lenient")]
    pub port: Option<u16>,
    #[serde(rename = "@channelMode")]
    pub channel_mode: Option<String>,
    #[serde(rename = "@channelName")]
    pub channel_name: Option<String>,
    #[serde(rename = "@modelName")]
    pub model_name: Option<String>,
    #[serde(rename = "@icon")]
    pub icon: Option<String>,
    #[serde(rename = "@upgrading", default, deserialize_with = "lenient_bool")]
    pub upgrading: Option<bool>,
    #[serde(rename = "@zoneSlave", default, deserialize_with = "lenient_bool")]
    pub zone_slave: Option<bool>,
    #[serde(rename = "@zoneSubnet")]
    pub zone_subnet: Option<String>,
    #[serde(rename = "UpgradeStatusStage1")]
    pub upgrade_stage1: Option<ZoneSlaveUpgrade>,
    #[serde(rename = "UpgradeStatusStage2")]
    pub upgrade_stage2: Option<ZoneSlaveUpgrade>,
}

/// Nested upgrade status reported for a upgrading `<zoneSlave>` inside its master's `/SyncStatus`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ZoneSlaveUpgrade {
    #[serde(rename = "@name")]
    pub name: Option<String>,
    #[serde(rename = "@model")]
    pub model: Option<String>,
    #[serde(rename = "@step", default, deserialize_with = "lenient")]
    pub step: Option<u32>,
    #[serde(rename = "@total", default, deserialize_with = "lenient")]
    pub total: Option<u32>,
    #[serde(rename = "@percent", default, deserialize_with = "lenient")]
    pub percent: Option<u32>,
    #[serde(rename = "@error", default, deserialize_with = "lenient_bool")]
    pub error: Option<bool>,
    #[serde(rename = "@abortable", default, deserialize_with = "lenient_bool")]
    pub abortable: Option<bool>,
}

impl ZoneSlave {
    pub fn device_id(&self) -> Option<DeviceId> {
        peer_device_id(self.id.as_deref()?, self.port)
    }

    pub fn is_upgrading(&self) -> bool {
        self.upgrading.unwrap_or(false)
            || self.upgrade_stage1.is_some()
            || self.upgrade_stage2.is_some()
    }

    /// Upgrade progress for this zone slave, if its master reports one.
    pub fn upgrade_progress(&self) -> Option<crate::upgrade::Progress> {
        if let Some(s2) = &self.upgrade_stage2 {
            return Some(crate::upgrade::Progress {
                second_stage: true,
                name: s2.name.clone(),
                model: s2.model.clone(),
                step: s2.step,
                total: s2.total,
                percent: s2.percent,
                error: s2.error.unwrap_or(false),
                abortable: s2.abortable.unwrap_or(false),
            });
        }
        if let Some(s1) = &self.upgrade_stage1 {
            return Some(crate::upgrade::Progress {
                second_stage: false,
                name: s1.name.clone(),
                model: s1.model.clone(),
                step: s1.step,
                total: s1.total,
                percent: s1.percent,
                error: s1.error.unwrap_or(false),
                abortable: s1.abortable.unwrap_or(false),
            });
        }
        None
    }
}

impl SyncStatus {
    /// The name to show, preferring the marketing name over the model code.
    pub fn display_model(&self) -> &str {
        self.model_name.as_deref().unwrap_or(&self.model)
    }

    /// Room/group name to display in the player list (uses `zone` on a fixed-group master).
    pub fn display_name(&self) -> &str {
        if self.is_fixed_group_master() {
            self.zone
                .as_deref()
                .map(str::trim)
                .filter(|z| !z.is_empty())
                .unwrap_or(&self.name)
        } else {
            &self.name
        }
    }

    /// Whether this player is the master of a fixed group (stereo pair,
    /// home theater surround zone, or named multi-player group).
    pub fn is_fixed_group_master(&self) -> bool {
        self.zone_master == Some(true)
            || (self.zone.as_deref().is_some_and(|z| !z.trim().is_empty())
                && !self.is_fixed_group_slave()
                && self.zone_master != Some(false))
    }

    /// Whether this player is a fixed-group slave (modern `managedZoneSlave`
    /// or pre-3.16 `zoneSlave` attribute).
    pub fn is_fixed_group_slave(&self) -> bool {
        self.managed_zone_slave.unwrap_or(false) || self.has_zone_slave_marker()
    }

    /// Whether this player carries the `zoneSlave` attribute (pre-3.16 or modern slave).
    pub fn has_zone_slave_marker(&self) -> bool {
        self.zone_slave_attr
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("false") && s != "0")
    }

    /// Whether this player belongs to any fixed group (as master or slave).
    pub fn is_in_fixed_group(&self) -> bool {
        self.is_fixed_group_master() || self.is_fixed_group_slave()
    }

    /// Which kind of fixed group this master leads, if it leads one.
    pub fn fixed_group_kind(&self) -> Option<crate::zones::FixedGroupKind> {
        self.is_fixed_group_master().then(|| {
            crate::zones::FixedGroupKind::infer(
                self.channel_name.as_deref(),
                self.channel_mode.as_deref(),
                self.distance,
            )
        })
    }

    /// Whether this player uses modern zone settings (`/Settings?id=zone`).
    pub fn is_zone_controller(&self) -> bool {
        self.zone_controller.unwrap_or(false)
    }

    pub fn is_subwoofer(&self) -> bool {
        self.class
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("subwoofer"))
    }

    pub fn is_hub(&self) -> bool {
        self.class
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("hub"))
    }

    /// Whether this device can be selected as a playback target.
    pub fn is_selectable(&self) -> bool {
        !self.pair_slave_only.unwrap_or(false) && self.initialized != Some(false) && !self.is_hub()
    }

    /// Whether this player has fixed output volume (cannot adjust level/mute).
    pub fn is_fixed_volume(&self) -> bool {
        self.volume == Some(-1) || self.fixed_volume.unwrap_or(false)
    }

    /// Whether this player is waiting to pair with a secondary unit.
    pub fn needs_secondary_player(&self) -> bool {
        self.waiting_to_pair.unwrap_or(false) && !self.pair_slave_only.unwrap_or(false)
    }

    /// Whether this player can pair with a Subwoofer+.
    pub fn can_pair_with_sub(&self) -> bool {
        self.pair_with_sub.is_some()
    }

    /// Whether this player exposes a Bluetooth headphones output menu.
    pub fn supports_bluetooth_output(&self) -> bool {
        self.bluetooth_output.is_some()
    }

    /// Whether this player supports L/R channel swapping.
    pub fn can_swap_channels(&self) -> bool {
        self.lr_swap
            .as_ref()
            .and_then(|s| s.url.as_deref())
            .is_some_and(|u| !u.trim().is_empty())
    }

    /// Audio preset setting URL, checking both `audioPresetUrl` and `soundbar_settings`.
    pub fn effective_audio_preset_url(&self) -> Option<&str> {
        let usable = |u: &&str| !u.trim().is_empty();
        self.audio_preset_url
            .as_ref()
            .and_then(|u| u.url.as_deref())
            .filter(usable)
            .or_else(|| {
                self.soundbar_settings
                    .as_ref()
                    .and_then(|u| u.url.as_deref())
                    .filter(usable)
            })
    }

    /// Icon path, preferring battery icon when present.
    pub fn effective_icon(&self) -> Option<&str> {
        let usable = |i: &&str| !i.trim().is_empty();
        self.battery
            .as_ref()
            .and_then(|b| b.icon.as_deref())
            .filter(usable)
            .or_else(|| self.icon.as_deref().filter(usable))
    }

    /// Parsed slave dB trim, when reported on `<slaveVolume>`.
    pub fn slave_volume_db(&self) -> Option<f32> {
        self.slave_volume
            .as_deref()?
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
    }

    /// All bonded `<zoneSlave>` device IDs reported by a fixed-group master.
    pub fn zone_slave_ids(&self) -> impl Iterator<Item = DeviceId> + '_ {
        self.zone_slaves.iter().filter_map(ZoneSlave::device_id)
    }

    pub fn is_grouped(&self) -> bool {
        self.master.is_some() || !self.slaves.is_empty()
    }

    /// Whether this player is leading a group.
    pub fn is_master(&self) -> bool {
        !self.slaves.is_empty()
    }

    /// Whether this player is following another. A slave takes its transport
    /// and its content from the master; only volume stays its own.
    pub fn is_slave(&self) -> bool {
        self.master.is_some()
    }

    /// Who this player is following, if anyone.
    pub fn master_id(&self) -> Option<DeviceId> {
        self.master.as_ref()?.device_id()
    }

    /// Everyone following this player.
    pub fn slave_ids(&self) -> impl Iterator<Item = DeviceId> + '_ {
        self.slaves.iter().filter_map(Slave::device_id)
    }

    /// The player's own idea of its address, corrected.
    ///
    /// Two wrinkles, both handled by the official controller and both
    /// reproduced here: `id` is sometimes `host:port` and sometimes a bare host
    /// with the port in its own attribute, and some players report `127.0.0.1`
    /// — which is true from where they are standing and useless from here. In
    /// that case the address it was actually reached on wins.
    pub fn device_id(&self, reached_at: DeviceId) -> DeviceId {
        // `host:port` first, then a bare host with `port` beside it. Not
        // `DeviceId::from_str`, which takes a bare host too and gives it the
        // default port — so the attribute was never read, and a player on
        // 11010 was recorded at 11000.
        let parsed = match self.id.parse::<std::net::SocketAddr>() {
            Ok(addr) => Some(DeviceId::new(addr.ip().to_canonical(), addr.port())),
            Err(_) => self.id.parse::<std::net::IpAddr>().ok().map(|host| {
                DeviceId::new(
                    host.to_canonical(),
                    self.port.unwrap_or(crate::DEFAULT_PORT),
                )
            }),
        };

        let usable = |id: &DeviceId| {
            let broadcast = matches!(id.host, std::net::IpAddr::V4(v4) if v4.is_broadcast());
            id.port != 0
                && !id.host.is_loopback()
                && !id.host.is_unspecified()
                && !id.host.is_multicast()
                && !broadcast
        };

        match parsed {
            Some(id) if usable(&id) => id,
            _ => reached_at,
        }
    }
}

/// `<master port="11000" reconnecting="false">192.168.1.7</master>` — the address
/// is the element's text, not an attribute.
#[derive(Debug, Clone, Deserialize)]
pub struct Master {
    #[serde(rename = "@port", default, deserialize_with = "lenient")]
    pub port: Option<u16>,
    /// True while the slave has lost its master and is trying to get it back.
    /// Worth showing rather than pretending the group is healthy.
    #[serde(rename = "@reconnecting", default, deserialize_with = "lenient_bool")]
    pub reconnecting: Option<bool>,
    #[serde(rename = "$text", default)]
    pub host: String,
}

impl Master {
    pub fn device_id(&self) -> Option<DeviceId> {
        peer_device_id(&self.host, self.port)
    }

    pub fn is_reconnecting(&self) -> bool {
        self.reconnecting.unwrap_or(false)
    }
}

/// `<slave id="192.168.1.9" port="11000"/>`. Note that `id` is a bare host here,
/// unlike the `id` on `<SyncStatus>` itself, which may carry a port.
#[derive(Debug, Clone, Deserialize)]
pub struct Slave {
    #[serde(rename = "@id")]
    pub id: Option<String>,
    #[serde(rename = "@port", default, deserialize_with = "lenient")]
    pub port: Option<u16>,
}

impl Slave {
    pub fn device_id(&self) -> Option<DeviceId> {
        peer_device_id(self.id.as_deref()?, self.port)
    }
}

/// Parse a peer address from `<master>` or `<slave>`, canonicalizing
/// IPv4-mapped IPv6 addresses and rejecting non-unicast hosts or port 0.
/// Loopback remains allowed for local test/demo players.
fn peer_device_id(raw_host: &str, port: Option<u16>) -> Option<DeviceId> {
    let host = raw_host
        .trim()
        .parse::<std::net::IpAddr>()
        .ok()?
        .to_canonical();
    let port = port.unwrap_or(crate::DEFAULT_PORT);
    let broadcast = matches!(host, std::net::IpAddr::V4(v4) if v4.is_broadcast());
    if port == 0 || host.is_unspecified() || host.is_multicast() || broadcast {
        return None;
    }
    Some(DeviceId::new(host, port))
}

/// Where this player can sit in a stereo or surround zone.
#[derive(Debug, Clone, Deserialize)]
pub struct ZoneOptions {
    /// Whether more than one player can join the zone.
    #[serde(rename = "@multi", default, deserialize_with = "lenient_bool")]
    pub multi: Option<bool>,
    #[serde(default, rename = "option")]
    pub options: Vec<ZoneOption>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZoneOption {
    #[serde(rename = "@canHaveCentre", default, deserialize_with = "lenient_bool")]
    pub can_have_centre: Option<bool>,
    #[serde(rename = "@zoneMaster", default, deserialize_with = "lenient_bool")]
    pub zone_master: Option<bool>,
    /// `front`, `side`, `left`, `right`, and so on.
    #[serde(rename = "$text", default)]
    pub position: String,
}

/// `/Status` — what the player is doing right now.
///
/// `Default` is here so that callers can build one field at a time in tests;
/// a default `Status` describes a player that has said nothing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Status {
    /// Changes whenever anything below does. Hand it back to
    /// [`crate::StatusWatch`] to block until it does.
    #[serde(rename = "@etag")]
    pub etag: String,

    /// `play`, `pause`, `stop`, `stream`, `connecting`.
    pub state: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub volume: Option<i32>,
    #[serde(default, deserialize_with = "lenient_finite_f32")]
    pub db: Option<f32>,
    #[serde(default, deserialize_with = "lenient")]
    pub mute: Option<u8>,
    /// 0 off, 1 on.
    #[serde(default, deserialize_with = "lenient")]
    pub shuffle: Option<u8>,
    /// 0 all, 1 one, 2 off — note that 2, not 0, is the off value.
    #[serde(default, deserialize_with = "lenient")]
    pub repeat: Option<u8>,
    /// Elapsed seconds.
    #[serde(default, deserialize_with = "lenient")]
    pub secs: Option<u32>,
    /// Track length in seconds. Fractional on some services.
    #[serde(default, deserialize_with = "lenient_finite_f64")]
    pub totlen: Option<f64>,
    #[serde(rename = "canSeek", default, deserialize_with = "lenient")]
    pub can_seek: Option<u8>,

    /// The three display lines, in the player's own priority order. What lands
    /// in each depends on the source: on a stream `title1` is often the track
    /// and `title2` the artist, while on an input `title1` is the input name.
    pub title1: Option<String>,
    pub title2: Option<String>,
    pub title3: Option<String>,
    /// Present on library and service playback, where the split is unambiguous.
    pub artist: Option<String>,
    pub album: Option<String>,
    pub name: Option<String>,

    /// Cover art, as a path on the player or an absolute URL at a service CDN.
    /// Resolve with [`crate::Client::image_url`].
    pub image: Option<String>,
    #[serde(rename = "currentImage")]
    pub current_image: Option<String>,
    #[serde(rename = "stationImage")]
    pub station_image: Option<String>,

    /// Which service is playing: `Capture` for a physical input, `TuneIn`,
    /// `RadioParadise`, `LocalMusic`, and so on.
    pub service: Option<String>,
    #[serde(rename = "serviceType")]
    pub service_type: Option<String>,
    /// Display name and icon for the service, which the player supplies so a
    /// client does not have to keep a table of them.
    #[serde(rename = "serviceName")]
    pub service_name: Option<String>,
    #[serde(rename = "serviceIcon")]
    pub service_icon: Option<String>,
    /// Whether what is playing is already a favourite. Only present on the
    /// services that have favourites.
    #[serde(rename = "isFavourite", default, deserialize_with = "lenient")]
    pub is_favourite: Option<u8>,
    #[serde(rename = "streamUrl")]
    pub stream_url: Option<String>,
    #[serde(rename = "streamFormat")]
    pub stream_format: Option<String>,
    /// What the decoder found in the stream: `cd`, `hd`, `mqaAuthored`, a
    /// bitrate for a station.
    ///
    /// Not always there on a pause. A Powernode on an MQA-authored FLAC sends
    /// `mqaAuthored` in every document while it plays and leaves the element
    /// out of every document while it is paused, keeping the rest — the same
    /// `streamFormat`, `pid`, `song` and `fn` — as they were. The same player
    /// paused on a 24/96 FLAC goes on saying `hd`. So absent on a paused
    /// player is "not saying right now", not "no longer MQA".
    pub quality: Option<String>,
    /// The file the player has open, for library playback. `fn` is a Rust
    /// keyword.
    #[serde(rename = "fn")]
    pub file: Option<String>,

    #[serde(rename = "inputId")]
    pub input_id: Option<String>,

    /// Index of the playing track in the queue.
    #[serde(default, deserialize_with = "lenient")]
    pub song: Option<u32>,
    /// Total queue length, as the player counts it.
    #[serde(default, deserialize_with = "lenient")]
    pub cursor: Option<u32>,
    /// Queue identity. Changes when the queue is replaced.
    #[serde(default, deserialize_with = "lenient")]
    pub pid: Option<u32>,
    /// Preset list identity.
    #[serde(default, deserialize_with = "lenient")]
    pub prid: Option<u32>,
    /// Service identity.
    #[serde(default, deserialize_with = "lenient")]
    pub sid: Option<u32>,
    /// How many songs the player has indexed so far, and zero when it is not
    /// indexing. A library runs to five figures, so this is not a small number
    /// and not a percentage — there is no total to measure it against.
    #[serde(default, deserialize_with = "lenient")]
    pub indexing: Option<u32>,
    /// Minutes left on the sleep timer; empty when it is off.
    pub sleep: Option<String>,
    /// Mirrors `/SyncStatus`'s etag, so a change in grouping is visible from a
    /// status poll without a second request.
    #[serde(rename = "syncStat")]
    pub sync_stat: Option<String>,
    /// Whether playback can be transferred to another player via `/MovePlayback`.
    #[serde(rename = "canMovePlayback", default, deserialize_with = "lenient_bool")]
    pub can_move_playback: Option<bool>,
    /// Active Dolby processing mode (`dolbyAtmos`, `dolbySurround`, `channelBased`).
    #[serde(rename = "dolbyProcessing")]
    pub dolby_processing: Option<String>,
    /// Whether autofill tracks are appended to the queue (`1` when active).
    #[serde(default, deserialize_with = "lenient")]
    pub autofill: Option<u8>,
    /// Classical work name, when provided by the service.
    pub work: Option<String>,
    #[serde(rename = "twoline_title1")]
    pub twoline_title1: Option<String>,
    #[serde(rename = "twoline_title2")]
    pub twoline_title2: Option<String>,

    /// What the current source can actually do. See [`Status::can`].
    pub actions: Option<Actions>,
}

/// What names a track in a status. See [`Status::same_track`].
#[derive(PartialEq, Eq)]
struct Track<'a> {
    file: Option<&'a str>,
    song: Option<u32>,
    queue: Option<u32>,
    stream: Option<&'a str>,
    title: Option<&'a str>,
}

/// The `<actions>` wrapper, which exists only to hold the list.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Actions {
    #[serde(default, rename = "action")]
    pub actions: Vec<Action>,
}

/// One thing the current source offers.
///
/// Beyond `skip` and `back` these cover the per-service extras: `love` and
/// `ban` for thumbs up and down, `shop`, and skip/back variants carrying an
/// `interval` for the fifteen-second nudges a podcast wants.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Action {
    #[serde(rename = "@name")]
    pub name: String,
    /// Where to send the request. Its **absence is meaningful**: an action
    /// listed without a URL is being declared unavailable, not merely
    /// parameterless.
    #[serde(rename = "@url")]
    pub url: Option<String>,
    /// For the toggles — `love` and `ban` — whether they are currently set.
    /// Not an enabled flag.
    #[serde(rename = "@state", default, deserialize_with = "lenient")]
    pub state: Option<i32>,
    /// Seconds, on the seek-by-a-bit variants of skip and back.
    #[serde(rename = "@interval", default, deserialize_with = "lenient")]
    pub interval: Option<i32>,
    #[serde(rename = "@type")]
    pub kind: Option<String>,
    #[serde(rename = "@hide", default, deserialize_with = "lenient")]
    pub hide: Option<u8>,
    #[serde(rename = "@text")]
    pub text: Option<String>,
    #[serde(rename = "@icon")]
    pub icon: Option<String>,
    #[serde(rename = "@desktopApp")]
    pub desktop_app: Option<String>,
    #[serde(rename = "@desktopInstall")]
    pub desktop_install: Option<String>,
    #[serde(rename = "@notification")]
    pub notification: Option<String>,
}

impl Status {
    pub fn is_playing(&self) -> bool {
        matches!(self.state.as_deref(), Some("play" | "stream"))
    }

    pub fn is_muted(&self) -> bool {
        self.mute.unwrap_or(0) != 0
    }

    pub fn is_fixed_volume(&self) -> bool {
        self.volume == Some(-1)
    }

    pub fn can_move_playback(&self) -> bool {
        self.can_move_playback.unwrap_or(false)
    }

    /// Return `(url, interval_secs)` if the player offers a podcast-style
    /// interval nudge for `name` (`"skip"` or `"back"`).
    pub fn interval_action(&self, name: &str) -> Option<(&str, u32)> {
        self.actions().iter().find_map(|a| {
            if a.name != name || a.hide == Some(1) {
                return None;
            }
            let url = a.url.as_deref().filter(|u| !u.is_empty())?;
            let secs = a.interval?.unsigned_abs();
            (secs > 0).then_some((url, secs))
        })
    }

    pub fn shuffle_on(&self) -> bool {
        self.shuffle.unwrap_or(0) != 0
    }

    /// Seekable *and* long enough for a position to mean anything. A live
    /// stream reports `canSeek` 0 and no length.
    pub fn seekable(&self) -> bool {
        self.can_seek.unwrap_or(0) != 0 && self.totlen.unwrap_or(0.0) > 0.0
    }

    /// Elapsed fraction of the track, if both ends are known.
    pub fn progress(&self) -> Option<f32> {
        let total = self.totlen.filter(|t| *t > 0.0)?;
        Some((self.secs? as f64 / total).clamp(0.0, 1.0) as f32)
    }

    /// The best available cover art path, in the order the official controller
    /// prefers them.
    pub fn artwork(&self) -> Option<&str> {
        // Each candidate is tested as it is considered, not after the chain
        // has already settled on one. `or` short-circuits on the first Some,
        // and an empty element parses to Some(""), so filtering at the end
        // meant an empty <image/> won the chain and was then thrown away —
        // reporting no art at all while current_image or station_image held
        // one.
        let usable = |s: &&str| !s.is_empty();
        self.image
            .as_deref()
            .filter(usable)
            .or_else(|| self.current_image.as_deref().filter(usable))
            .or_else(|| self.station_image.as_deref().filter(usable))
    }

    pub fn actions(&self) -> &[Action] {
        self.actions.as_ref().map_or(&[], |a| a.actions.as_slice())
    }

    /// The named action, whether or not it is available.
    pub fn action(&self, name: &str) -> Option<&Action> {
        self.actions().iter().find(|a| a.name == name)
    }

    /// Whether the current source offers `name` — `skip`, `back`, `love`, and
    /// so on.
    ///
    /// The rule follows the official controller: an action listed with a
    /// non-empty URL is explicitly offered and returns `true`; otherwise this
    /// falls back to [`Status::is_queue_based`], because `streamUrl` is set
    /// when the player is playing a stream or physical input directly rather
    /// than working through its queue.
    ///
    /// So a player on HDMI ARC lists `back` without a URL and sets `streamUrl`
    /// to its capture device, and the fallback says no.
    pub fn can(&self, name: &str) -> bool {
        if self
            .actions()
            .iter()
            .any(|a| a.name == name && a.hide == Some(1))
        {
            return false;
        }
        if self
            .actions()
            .iter()
            .any(|a| a.name == name && a.url.as_deref().is_some_and(|u| !u.is_empty()))
        {
            return true;
        }
        self.is_queue_based()
    }

    /// Whether the player is working through its queue rather than playing a
    /// URL or a physical input directly.
    ///
    /// `streamUrl` is the signal, and it is the same one the official
    /// controller falls back on when deciding whether skip and back are live:
    /// it is set for a radio stream (the stream's URL) and for an input
    /// (`Capture:hw:...`), and those are exactly the sources with no next
    /// track. Not directly confirmed for library playback — see
    /// `docs/protocol.md` — but it is what the official client's own logic
    /// implies.
    pub fn is_queue_based(&self) -> bool {
        self.stream_url.as_deref().unwrap_or_default().is_empty()
    }

    pub fn can_skip(&self) -> bool {
        self.can("skip")
    }

    pub fn can_go_back(&self) -> bool {
        self.can("back")
    }

    /// Minutes left on the sleep timer, or `None` when it is off.
    ///
    /// The player sends an empty `<sleep></sleep>` rather than omitting the
    /// element, so "off" and "not reported" look the same on the wire and are
    /// both `None` here.
    pub fn sleep_minutes(&self) -> Option<u32> {
        self.sleep.as_deref()?.trim().parse().ok()
    }

    /// Look a field up by the name the player uses for it in a screen's
    /// `nowPlayingMatch` rule.
    ///
    /// The player names the field and the value it should hold, leaving the
    /// client to compare them; this is the lookup half of that. Unknown keys
    /// return `None`, which reads as "does not match" rather than as an error.
    ///
    /// Borrowed where the field is text: this is asked once per matching row
    /// on every publish, and a copy of a long stream URL per row was the
    /// whole of its cost.
    pub fn field(&self, key: &str) -> Option<Cow<'_, str>> {
        fn text(field: &Option<String>) -> Option<Cow<'_, str>> {
            field.as_deref().map(Cow::Borrowed)
        }
        let number = |field: Option<u32>| field.map(|v| Cow::Owned(v.to_string()));
        match key {
            "service" => text(&self.service),
            "serviceType" => text(&self.service_type),
            "inputId" => text(&self.input_id),
            "state" => text(&self.state),
            "streamUrl" => text(&self.stream_url),
            "song" => number(self.song),
            "sid" => number(self.sid),
            "pid" => number(self.pid),
            "prid" => number(self.prid),
            _ => None,
        }
    }

    /// Whether `other` is about the same track as this one, however else the
    /// two differ.
    ///
    /// For carrying something the player says about a track across documents
    /// that leave it out: the decoder's tier is dropped on pause, and the
    /// pause is the same track. Five fields name the track, and all five have
    /// to agree:
    ///
    /// - `fn`, the file that was opened. `song` is a position and `pid` a
    ///   queue, and neither says which file sits there.
    /// - `song`, which a skip moves, paused or not.
    /// - `pid`, which a replaced queue moves.
    /// - `streamUrl`, which is what changes when the player goes to an input or
    ///   a station — `pid` and `song` stay put there.
    /// - `title1`, for a source that names nothing else: a service track with
    ///   no file, an input.
    ///
    /// Everything that changes on one track — position, state, volume, the
    /// tier itself — is left out. So is `title2`, on purpose: on a station
    /// `title1` is the station and `title2` its live track (see
    /// `docs/protocol.md`), and a station's bitrate is the station's, so the
    /// whole broadcast is one track here. A status that names no track at all is the
    /// same as nothing, not as another such status: two stopped players with
    /// empty queues have nothing in common worth carrying.
    pub fn same_track(&self, other: &Status) -> bool {
        match (self.track(), other.track()) {
            (Some(mine), Some(theirs)) => mine == theirs,
            _ => false,
        }
    }

    /// The fields [`Status::same_track`] compares, or `None` where nothing
    /// names a track. Blank and absent are one thing here: the player sends
    /// empty elements as readily as it omits them.
    fn track(&self) -> Option<Track<'_>> {
        fn text(field: &Option<String>) -> Option<&str> {
            field.as_deref().map(str::trim).filter(|s| !s.is_empty())
        }
        let track = Track {
            file: text(&self.file),
            song: self.song,
            queue: self.pid,
            stream: text(&self.stream_url),
            title: text(&self.title1),
        };
        (track.song.is_some() || track.title.is_some() || track.file.is_some()).then_some(track)
    }

    /// A single line for a notification or an MPRIS title.
    pub fn now_playing(&self) -> Option<String> {
        let usable = |s: &&str| !s.is_empty();
        let title = self.title1.as_deref().filter(usable)?;
        let by = self
            .artist
            .as_deref()
            .filter(usable)
            .or_else(|| self.title2.as_deref().filter(usable));
        match by {
            Some(by) if by != title => Some(format!("{title} — {by}")),
            _ => Some(title.to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {

    /// The `<actions>` list, exactly as a Powernode on 4.16.22 sends it while
    /// playing Radio Paradise.
    ///
    /// Worth pinning for what it does *not* contain. That service offers no
    /// ratings at all through BluOS — no love, no ban, no shop — so a client
    /// drawing rating buttons for it would be drawing them for nothing. And
    /// `state` is on both entries, including the one with no URL, so it is not
    /// a marker of a toggle however it reads on services that have them.
    #[test]
    fn a_real_actions_list_off_a_player() {
        const RP: &str = r#"<status etag="abc123">
  <actions>
    <action name="back" state="0"></action>
    <action name="skip" url="/Action?service=RadioParadise&amp;next=2825604" state="0"></action>
  </actions>
</status>"#;

        let s: Status = quick_xml::de::from_str(RP).unwrap();
        assert_eq!(s.actions().len(), 2);

        let back = s.action("back").expect("listed");
        assert!(back.url.is_none(), "listed without a URL is unavailable");
        assert_eq!(back.state, Some(0), "and still carries a state");

        let skip = s.action("skip").expect("listed");
        assert_eq!(
            skip.url.as_deref(),
            Some("/Action?service=RadioParadise&next=2825604"),
            "the entity is decoded, so the URL is usable as it stands"
        );

        assert!(s.action("love").is_none(), "no ratings on this service");
        assert!(s.action("shop").is_none());
    }

    use super::*;

    /// Captured from a Bluesound Powernode N330 on BluOS 4.16.6, sitting on its HDMI
    /// ARC input, with the address and MAC replaced by documentation values.
    const SYNC_STATUS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SyncStatus etag="97" syncStat="97" version="4.16.6" id="192.0.2.155:11000" db="-30.6" volume="31" name="Powernode" model="N330" modelName="POWERNODE" class="streamer-amplifier" icon="/images/players/N225_nt.png" brand="Bluesound" schemaVersion="34" initialized="true" mac="AA:BB:CC:DD:EE:FF"><zoneOptions><option canHaveCentre="true" zoneMaster="true">front</option><option zoneMaster="true">side</option></zoneOptions><pairWithSub></pairWithSub><bluetoothOutput></bluetoothOutput></SyncStatus>"#;

    const STATUS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<status etag="8a52c91ed3074a395d457626b80b20c2"><actions><action name="back" state="0"></action></actions><canSeek>0</canSeek><currentImage>/images/capture/ic_tvNP.png</currentImage><cursor>41</cursor><db>-30.6</db><image>/images/capture/ic_tvNP.png</image><indexing>0</indexing><inputId>input4</inputId><inputTypeIndex>arc-1</inputTypeIndex><mid>185</mid><mode>1</mode><mute>0</mute><pid>692</pid><prid>0</prid><repeat>0</repeat><secs>0</secs><service>Capture</service><serviceType>AudioInputs</serviceType><settingsGroupId>capture-input4</settingsGroupId><shuffle>0</shuffle><sid>8</sid><sleep></sleep><song>0</song><state>pause</state><stationImage>/images/capture/ic_tvNP.png</stationImage><streamUrl>Capture:hw:imxspdif,0/1/25/2?id=input4</streamUrl><syncStat>97</syncStat><title1>HDMI ARC</title1><twoline_title1>HDMI ARC</twoline_title1><volume>31</volume></status>"#;

    /// An empty element is `Some("")`, not `None`, so a chain that filtered
    /// only at the end let it win and then discarded it — reporting no art
    /// while a usable fallback sat behind it.
    #[test]
    fn an_empty_image_element_does_not_hide_the_fallbacks() {
        let art = |image: &str, current: &str, station: &str| {
            Status {
                image: Some(image.to_owned()),
                current_image: Some(current.to_owned()),
                station_image: Some(station.to_owned()),
                ..Default::default()
            }
            .artwork()
            .map(str::to_owned)
        };

        assert_eq!(art("/a.jpg", "/b.jpg", "/c.jpg").as_deref(), Some("/a.jpg"));
        assert_eq!(
            art("", "/b.jpg", "/c.jpg").as_deref(),
            Some("/b.jpg"),
            "an empty <image/> falls through to the next"
        );
        assert_eq!(art("", "", "/c.jpg").as_deref(), Some("/c.jpg"));
        assert_eq!(art("", "", "").as_deref(), None, "all empty is still none");

        assert_eq!(
            Status::default().artwork(),
            None,
            "and absent is none as before"
        );
    }

    #[test]
    fn reads_a_real_sync_status() {
        let s: SyncStatus = quick_xml::de::from_str(SYNC_STATUS).unwrap();
        assert_eq!(s.etag, "97");
        assert_eq!(s.id, "192.0.2.155:11000");
        assert_eq!(s.name, "Powernode");
        assert_eq!(s.model, "N330");
        assert_eq!(s.display_model(), "POWERNODE");
        assert_eq!(s.brand.as_deref(), Some("Bluesound"));
        assert_eq!(s.volume, Some(31));
        assert_eq!(s.db, Some(-30.6));
        assert_eq!(s.initialized, Some(true));
        assert!(!s.is_grouped());

        let zones = s.zone_options.expect("this model can be zoned");
        assert_eq!(zones.options.len(), 2);
        assert_eq!(zones.options[0].position, "front");
        assert_eq!(zones.options[0].can_have_centre, Some(true));
        assert_eq!(zones.options[1].can_have_centre, None);
    }

    #[test]
    fn reads_a_real_status() {
        let s: Status = quick_xml::de::from_str(STATUS).unwrap();
        assert_eq!(s.etag, "8a52c91ed3074a395d457626b80b20c2");
        assert_eq!(s.state.as_deref(), Some("pause"));
        assert!(!s.is_playing());
        assert_eq!(s.volume, Some(31));
        assert!(!s.is_muted());
        assert_eq!(s.service.as_deref(), Some("Capture"));
        assert_eq!(s.input_id.as_deref(), Some("input4"));
        assert_eq!(s.title1.as_deref(), Some("HDMI ARC"));
        assert_eq!(s.artwork(), Some("/images/capture/ic_tvNP.png"));
        assert_eq!(s.now_playing().as_deref(), Some("HDMI ARC"));

        // An input is not seekable and reports no length, so there is no
        // progress to draw.
        assert!(!s.seekable());
        assert_eq!(s.progress(), None);
        // Fields the player did not send stay absent rather than becoming "".
        assert_eq!(s.artist, None);
        assert_eq!(s.totlen, None);
    }

    /// The pause that prompted [`Status::same_track`]: the player keeps
    /// everything that names the track and drops the decoder's word for it.
    #[test]
    fn a_pause_is_the_same_track_the_play_was() {
        let play: Status = quick_xml::de::from_str(fake_player::fixtures::status_playing_mqa())
            .expect("a playing status");
        let pause: Status = quick_xml::de::from_str(fake_player::fixtures::status_paused_mqa())
            .expect("a paused status");

        assert!(play.same_track(&pause));
        assert!(pause.same_track(&play));

        assert_eq!(play.quality.as_deref(), Some("mqaAuthored"));
        assert_eq!(pause.quality, None, "the pause says nothing of the decoder");
        assert_eq!(
            pause.stream_format.as_deref(),
            Some("16/44.1"),
            "and keeps the format"
        );
        assert_eq!(
            pause.file.as_deref(),
            Some("/var/mnt/share/A Band - A Song.flac")
        );
    }

    #[test]
    fn each_part_of_a_tracks_name_tells_two_tracks_apart() {
        let track: Status = quick_xml::de::from_str(fake_player::fixtures::status_paused_mqa())
            .expect("a paused status");
        let apart = |change: fn(&mut Status)| {
            let mut other = track.clone();
            change(&mut other);
            !track.same_track(&other) && !other.same_track(&track)
        };

        assert!(apart(
            |s| s.file = Some("/var/mnt/share/Another.flac".into())
        ));
        assert!(
            apart(|s| s.file = None),
            "a file against none is not a match"
        );
        assert!(apart(|s| s.song = Some(1)), "skipped while paused");
        assert!(apart(|s| s.pid = Some(8)), "the queue was replaced");
        assert!(apart(|s| s.stream_url = Some("Capture:hw:in".into())));
        assert!(apart(|s| s.title1 = Some("The Next Song".into())));

        // An input keeps the queue's pid and song, and is still not the
        // track at the cursor: the captured HDMI status sits on song 0.
        let hdmi: Status = quick_xml::de::from_str(STATUS).unwrap();
        let mut queued = track.clone();
        queued.pid = hdmi.pid;
        assert_eq!(queued.song, hdmi.song);
        assert!(!queued.same_track(&hdmi));
    }

    #[test]
    fn what_moves_on_one_track_is_not_part_of_its_name() {
        let track: Status = quick_xml::de::from_str(fake_player::fixtures::status_playing_mqa())
            .expect("a playing status");
        let together = |change: fn(&mut Status)| {
            let mut other = track.clone();
            change(&mut other);
            track.same_track(&other) && other.same_track(&track)
        };

        assert!(together(|s| s.etag = "another".into()));
        assert!(together(|s| s.state = Some("stop".into())));
        assert!(together(|s| s.secs = Some(200)));
        assert!(together(|s| s.quality = None));
        assert!(together(|s| s.stream_format = None));
        assert!(together(|s| s.volume = Some(40)));
        assert!(together(|s| s.cursor = Some(12)), "tracks were added");
        assert!(together(|s| s.is_favourite = Some(1)));
        assert!(together(|s| s.image = None));
        assert!(together(|s| s.title2 = Some("A Band, again".into())));
        // Blank and absent are one thing: the player sends either.
        assert!(together(|s| s.stream_url = Some(" ".into())));
    }

    #[test]
    fn a_status_naming_no_track_is_not_one_track() {
        assert!(!Status::default().same_track(&Status::default()));

        let stopped: Status =
            quick_xml::de::from_str(fake_player::fixtures::status_stopped()).unwrap();
        assert!(!stopped.same_track(&stopped.clone()));

        let blank = Status {
            title1: Some(String::new()),
            file: Some("  ".into()),
            ..Default::default()
        };
        assert!(!blank.same_track(&blank.clone()));
    }

    /// A group master. Built from the shapes the official controller's own
    /// parser reads — `<slave id port>` and `<master port reconnecting>ip` —
    /// rather than captured, because only one player has been available. The
    /// surrounding attributes are from a real capture.
    const MASTER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SyncStatus etag="109" syncStat="109" id="192.0.2.155:11000" volume="31" name="Powernode" model="N330" schemaVersion="34" mac="AA:BB:CC:DD:EE:FF"><slave id="192.0.2.9" port="11000"></slave><slave id="192.0.2.10" port="11000"></slave><zoneOptions multi="true"><option zoneMaster="true">front</option></zoneOptions></SyncStatus>"#;

    /// A slave, and one that has lost its master.
    const SLAVE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SyncStatus etag="12" syncStat="12" id="192.0.2.9" port="11010" volume="20" name="Kitchen" model="N125" schemaVersion="34"><master port="11000" reconnecting="true">192.0.2.155</master></SyncStatus>"#;

    #[test]
    fn reads_a_group_from_the_master_side() {
        let s: SyncStatus = quick_xml::de::from_str(MASTER).unwrap();

        assert!(s.is_grouped());
        assert!(s.is_master());
        assert!(!s.is_slave());
        assert_eq!(s.master_id(), None);

        let slaves: Vec<_> = s.slave_ids().collect();
        assert_eq!(slaves.len(), 2);
        // `id` on a <slave> is a bare host, so the port comes from beside it.
        assert_eq!(slaves[0].to_string(), "192.0.2.9:11000");
        assert_eq!(slaves[1].to_string(), "192.0.2.10:11000");

        assert_eq!(s.zone_options.unwrap().multi, Some(true));
    }

    #[test]
    fn reads_a_group_from_the_slave_side() {
        let s: SyncStatus = quick_xml::de::from_str(SLAVE).unwrap();

        assert!(s.is_slave());
        assert!(!s.is_master());
        // The master's address is the element's text, not an attribute.
        assert_eq!(
            s.master_id().map(|m| m.to_string()).as_deref(),
            Some("192.0.2.155:11000")
        );
        // ...and it is not currently reachable.
        assert!(s.master.as_ref().unwrap().is_reconnecting());

        // Here `id` is a bare host with the port beside it, and on a port that
        // is not the default, so the attribute has to be what supplies it.
        let reached_at = "192.0.2.9:11000".parse().unwrap();
        assert_eq!(s.device_id(reached_at).to_string(), "192.0.2.9:11010");

        // A port in `id` itself is the port, whatever sits beside it.
        let both: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="1" id="192.0.2.9:11020" port="11000" name="A" model="X"></SyncStatus>"#,
        )
        .unwrap();
        assert_eq!(both.device_id(reached_at).to_string(), "192.0.2.9:11020");
    }

    /// One blank number used to fail the whole document, and every field in it
    /// with the one that was empty.
    #[test]
    fn a_blank_number_is_one_the_player_did_not_say() {
        let s: Status = quick_xml::de::from_str(
            r#"<status etag="1"><secs></secs><totlen/><volume>31</volume><song>soon</song><state>play</state><actions><action name="skip" url="/Action?skip" state=""></action></actions></status>"#,
        )
        .expect("the rest of the document still reads");
        assert_eq!(s.secs, None);
        assert_eq!(s.totlen, None);
        assert_eq!(s.song, None, "not a number is not said either");
        assert_eq!(s.volume, Some(31));
        assert_eq!(s.state.as_deref(), Some("play"));
        assert_eq!(s.action("skip").unwrap().state, None);

        // Attributes are read the same way.
        let sync: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="1" id="192.0.2.9" port="" volume="" name="A" model="X"></SyncStatus>"#,
        )
        .expect("reads");
        assert_eq!(sync.port, None);
        assert_eq!(sync.volume, None);
        let reached_at = "192.168.1.1:11000".parse().unwrap();
        assert_eq!(sync.device_id(reached_at).to_string(), "192.0.2.9:11000");
    }

    #[test]
    fn a_player_claiming_to_be_localhost_is_not_believed() {
        // Some players report 127.0.0.1, which is true where they are standing
        // and useless from here. The address it answered on wins.
        let s: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="1" id="127.0.0.1:11000" name="Odd" model="X"></SyncStatus>"#,
        )
        .unwrap();
        let reached_at = "192.168.1.155:11000".parse().unwrap();
        assert_eq!(s.device_id(reached_at), reached_at);

        // A sensible address is taken at its word.
        let ordinary: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="1" id="192.168.1.7:11000" name="Fine" model="X"></SyncStatus>"#,
        )
        .unwrap();
        assert_eq!(
            ordinary.device_id(reached_at).to_string(),
            "192.168.1.7:11000"
        );
    }

    #[test]
    fn an_ungrouped_player_is_neither_master_nor_slave() {
        let s: SyncStatus = quick_xml::de::from_str(SYNC_STATUS).unwrap();
        assert!(!s.is_grouped());
        assert!(!s.is_master());
        assert!(!s.is_slave());
        assert_eq!(s.master_id(), None);
        assert_eq!(s.slave_ids().count(), 0);
    }

    #[test]
    fn an_input_can_neither_skip_nor_go_back() {
        let s: Status = quick_xml::de::from_str(STATUS).unwrap();
        // The player lists `back`, but without a URL, and sets streamUrl to its
        // capture device. Both halves of the rule say no.
        assert_eq!(s.actions().len(), 1);
        assert_eq!(s.action("back").map(|a| a.name.as_str()), Some("back"));
        assert!(s.action("back").unwrap().url.is_none());
        assert!(!s.can_go_back());
        assert!(!s.can_skip());
    }

    #[test]
    fn a_queue_can_skip_and_a_listed_action_wins() {
        // Playing from the queue: no streamUrl, so the fallback allows it.
        let queued = Status {
            stream_url: None,
            ..Default::default()
        };
        assert!(queued.can_skip());
        assert!(queued.can_go_back());

        // A stream that explicitly offers skip with a URL can skip, despite
        // having a streamUrl.
        let stream = Status {
            stream_url: Some("http://example.invalid/live".into()),
            actions: Some(Actions {
                actions: vec![Action {
                    name: "skip".into(),
                    url: Some("/Action?service=X&action=skip".into()),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        assert!(stream.can_skip());
        // ...but nothing said it could go back.
        assert!(!stream.can_go_back());
    }

    #[test]
    fn an_empty_sleep_element_means_off() {
        let off: Status = quick_xml::de::from_str(STATUS).unwrap();
        // The player sends <sleep></sleep>, not nothing at all.
        assert_eq!(off.sleep.as_deref(), Some(""));
        assert_eq!(off.sleep_minutes(), None);

        let set = Status {
            sleep: Some("30".into()),
            ..Default::default()
        };
        assert_eq!(set.sleep_minutes(), Some(30));

        // Never reported at all reads the same as off.
        assert_eq!(Status::default().sleep_minutes(), None);
    }

    #[test]
    fn progress_needs_both_ends() {
        let mut s: Status = quick_xml::de::from_str(STATUS).unwrap();
        s.secs = Some(30);
        s.totlen = Some(120.0);
        assert_eq!(s.progress(), Some(0.25));
        // Past the end — a player can report this briefly at a track change.
        s.secs = Some(200);
        assert_eq!(s.progress(), Some(1.0));
    }

    #[test]
    fn empty_artist_falls_back_to_title2() {
        let s: Status = quick_xml::de::from_str(
            r#"<status etag="1"><title1>Song</title1><artist></artist><title2>Band</title2></status>"#,
        )
        .unwrap();
        assert_eq!(s.now_playing().as_deref(), Some("Song — Band"));
    }

    #[test]
    fn action_with_empty_url_is_not_available() {
        let s: Status = quick_xml::de::from_str(
            r#"<status etag="1"><streamUrl>http://example.invalid/live</streamUrl><actions><action name="skip" url=""/></actions></status>"#,
        )
        .unwrap();
        assert!(!s.can_skip());
    }

    #[test]
    fn device_id_rejects_mapped_loopback_unspecified_multicast_broadcast_and_port_zero() {
        let reached_at: DeviceId = "192.168.1.155:11000".parse().unwrap();
        for xml in [
            r#"<SyncStatus etag="1" id="[::ffff:127.0.0.1]:11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="::ffff:127.0.0.1" port="11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="0.0.0.0:11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="::" port="11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="224.0.0.1:11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="255.255.255.255:11000" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="192.168.1.7:0" name="A" model="X"/>"#,
            r#"<SyncStatus etag="1" id="192.168.1.7" port="0" name="A" model="X"/>"#,
        ] {
            let sync: SyncStatus = quick_xml::de::from_str(xml).unwrap();
            assert_eq!(sync.device_id(reached_at), reached_at, "for {xml}");
        }
    }

    #[test]
    fn peer_device_ids_canonicalize_mapped_v6_and_reject_invalid_addresses() {
        let sync: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="1" id="192.0.2.155:11000" name="A" model="X">
                <master port="11000">::ffff:192.0.2.10</master>
                <slave id="::ffff:192.0.2.11" port="11000"/>
                <slave id="127.0.0.1" port="11001"/>
                <slave id="0.0.0.0" port="11000"/>
                <slave id="224.0.0.1" port="11000"/>
                <slave id="255.255.255.255" port="11000"/>
                <slave id="192.0.2.12" port="0"/>
            </SyncStatus>"#,
        )
        .unwrap();

        assert_eq!(
            sync.master_id().map(|id| id.to_string()).as_deref(),
            Some("192.0.2.10:11000")
        );
        let slaves: Vec<String> = sync.slave_ids().map(|id| id.to_string()).collect();
        assert_eq!(slaves, vec!["192.0.2.11:11000", "127.0.0.1:11001"]);
    }

    #[test]
    fn parses_fixed_group_master_slave_and_hardware_sync_fields() {
        let master: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="12" id="192.0.2.10:11000" name="Flex L" model="P100"
                modelName="PULSE FLEX" zone="Living Room" zoneMaster="true" zoneController="true"
                zoneUngroup="/RemoveSlave?slaves=192.0.2.11&amp;ports=11000"
                channelMode="left" channelName="Left" volume="-1" hasSubwoofer="true"
                initialized="true">
                <zoneSlave id="192.0.2.11" port="11000" channelMode="right" channelName="Right"
                    modelName="PULSE FLEX" icon="/images/players/P100.png" upgrading="true" zoneSlave="true">
                    <UpgradeStatusStage2 name="Flex R" model="P100" step="2" total="4" percent="50"/>
                </zoneSlave>
                <audioPresetUrl url="/Settings?id=audioModes"/>
                <externalSource id="1" name="HDMI" isBluos="false">
                    <item id="0" name="BluOS" isBluos="true"/>
                    <item id="1" name="HDMI" isBluos="false"/>
                </externalSource>
                <lrSwap url="/lrSwap" testSound="/PlayTestSound?sound=1"/>
                <bluetoothOutput name="HD 650" codec="aptX"/>
                <pairWithSub/>
                <battery icon="/images/battery_80.png"/>
            </SyncStatus>"#,
        )
        .unwrap();

        assert!(master.is_fixed_group_master());
        assert_eq!(master.display_name(), "Living Room");
        assert_eq!(
            master.fixed_group_kind(),
            Some(crate::zones::FixedGroupKind::Stereo)
        );
        assert!(master.is_zone_controller());
        assert!(master.is_fixed_volume());
        assert!(master.can_pair_with_sub());
        assert!(master.supports_bluetooth_output());
        assert!(master.can_swap_channels());
        assert_eq!(
            master.effective_audio_preset_url(),
            Some("/Settings?id=audioModes")
        );
        assert_eq!(master.effective_icon(), Some("/images/battery_80.png"));
        assert_eq!(master.zone_slaves.len(), 1);
        assert_eq!(
            master.zone_slaves[0].device_id().unwrap().to_string(),
            "192.0.2.11:11000"
        );
        assert!(master.zone_slaves[0].is_upgrading());
        let up = master.zone_slaves[0].upgrade_progress().unwrap();
        assert!(up.second_stage);
        assert_eq!(up.bar(), Some(50));
        assert_eq!(master.external_source.as_ref().unwrap().items.len(), 2);

        let slave: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="12" id="192.0.2.11:11000" name="Flex R" model="P100"
                zoneSlave="true" managedZoneSlave="true" channelMode="right" channelName="Right"
                distance="1.6" initialized="true">
                <master port="11000" reconnecting="false">192.0.2.10</master>
                <slaveVolume>-2.0</slaveVolume>
            </SyncStatus>"#,
        )
        .unwrap();
        assert!(slave.is_fixed_group_slave());
        assert!(slave.has_zone_slave_marker());
        assert!(slave.is_in_fixed_group());
        assert_eq!(slave.distance, Some(1.6));
        assert_eq!(slave.slave_volume_db(), Some(-2.0));
    }

    #[test]
    fn parses_status_move_playback_dolby_and_interval_actions() {
        let s: Status = quick_xml::de::from_str(
            r#"<status etag="9">
                <volume>-1</volume>
                <canMovePlayback>true</canMovePlayback>
                <dolbyProcessing>dolbyAtmos</dolbyProcessing>
                <autofill>1</autofill>
                <actions>
                    <action name="back" interval="15" url="/Action?back=15"/>
                    <action name="skip" interval="30" url="/Action?skip=30"/>
                </actions>
            </status>"#,
        )
        .unwrap();
        assert!(s.is_fixed_volume());
        assert!(s.can_move_playback());
        assert_eq!(s.dolby_processing.as_deref(), Some("dolbyAtmos"));
        assert_eq!(s.autofill, Some(1));
        assert_eq!(s.interval_action("back"), Some(("/Action?back=15", 15)));
        assert_eq!(s.interval_action("skip"), Some(("/Action?skip=30", 30)));
    }

    #[test]
    fn fixed_group_slave_display_non_finite_floats_and_hidden_or_negative_intervals() {
        let slave: SyncStatus = quick_xml::de::from_str(
            r#"<SyncStatus etag="5" id="192.0.2.11:11000" name="Flex R" model="P100"
                zone="Living Room" zoneSlave="true" db="NaN" distance="inf"
                channelMode="right" channelName="Right">
                <master port="11000">192.0.2.10</master>
            </SyncStatus>"#,
        )
        .unwrap();
        assert!(!slave.is_fixed_group_master());
        assert!(slave.is_fixed_group_slave());
        assert_eq!(slave.display_name(), "Flex R");
        assert_eq!(slave.db, None);
        assert_eq!(slave.distance, None);

        let st: Status = quick_xml::de::from_str(
            r#"<status etag="6">
                <db>-inf</db>
                <totlen>NaN</totlen>
                <actions>
                    <action name="back" interval="-15" url="/Back?interval=15"/>
                    <action name="skip" interval="30" hide="1" url="/Skip?interval=30"/>
                </actions>
            </status>"#,
        )
        .unwrap();
        assert_eq!(st.db, None);
        assert_eq!(st.totlen, None);
        assert_eq!(st.interval_action("back"), Some(("/Back?interval=15", 15)));
        assert_eq!(st.interval_action("skip"), None);
        assert!(!st.can("skip"));
    }
}
