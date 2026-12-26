//! Fixed groups (Stereo Pairs, Home Theater / Surround Groups, and Named
//! Multi-Player Groups) plus Subwoofer+ and secondary-speaker pairing UI state.
//!
//! All steps render through the existing `SettingData` row model so the pane
//! shares the same accessible keyboard navigation, sliders, toggles, and
//! typography as Settings and Alarms, while storing a typed `Vec<ZoneAction>`
//! beside the rows so clicks and edits never rely on brittle magic indices.

use std::collections::{BTreeMap, BTreeSet};

use bluos::DeviceId;
use bluos::status::SyncStatus;
use bluos::zones::{
    ChannelMode, FixedGroupKind, SlaveVolume, UnpairedSlave, can_be_surround_front_master,
    can_join_multi_group, can_join_stereo_pair, can_join_surround, has_valid_stereo_pair,
    has_valid_surround_group, valid_stereo_selection, valid_surround_selection,
};

use crate::SettingData;
use crate::glyphs::Glyph;

/// Lightweight snapshot of one tracked player read under `registry.lock()`.
#[derive(Debug, Clone)]
pub(crate) struct PlayerSnapshot {
    pub(crate) id: DeviceId,
    pub(crate) name: String,
    pub(crate) model: String,
    pub(crate) reachable: bool,
    pub(crate) upgrading: bool,
    pub(crate) volume: i32,
    pub(crate) sync: Option<SyncStatus>,
}

/// Snapshot of an active fixed group (master + member info) for editing.
#[derive(Debug, Clone)]
pub(crate) struct FixedGroupSnapshot {
    pub(crate) master_id: DeviceId,
    pub(crate) name: String,
    pub(crate) kind: FixedGroupKind,
    pub(crate) zone_controller: bool,
    pub(crate) zone_ungroup: Option<String>,
    pub(crate) lr_swap_url: Option<String>,
    pub(crate) lr_test_url: Option<String>,
    pub(crate) master_volume: i32,
    pub(crate) master_fixed_volume: bool,
    /// `(member_id, display_label, channel_mode, is_master)`
    pub(crate) members: Vec<FixedGroupMember>,
}

#[derive(Debug, Clone)]
pub(crate) struct FixedGroupMember {
    pub(crate) id: DeviceId,
    pub(crate) name: String,
    pub(crate) channel_mode: Option<String>,
    pub(crate) is_master: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SecondaryPairing {
    pub(crate) primary_id: DeviceId,
    pub(crate) primary_name: String,
    pub(crate) slaves: Vec<UnpairedSlave>,
    pub(crate) loading: bool,
    pub(crate) selected_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZonesStep {
    List,
    SelectPlayers,
    NameZone,
    StereoOrigin,
    SurroundFront,
    SurroundRearOrigin,
    SurroundDistances,
    EditFixedGroup,
    PairSubwoofer,
    PairSecondary,
}

/// Action bound to a `SettingData` row inside `Pane::Zones`.
#[derive(Debug, Clone)]
pub(crate) enum ZoneAction {
    OpenFixedGroup(DeviceId),
    StartCreate(FixedGroupKind),
    ToggleCandidate(DeviceId),
    PlayersNext,
    SetName,
    NameNext,
    ReplayStereoSound,
    PickStereoMasterChannel(ChannelMode),
    PickSurroundFront(DeviceId),
    ReplayRearSound,
    PickRearChannel(ChannelMode),
    SetDistance(DeviceId),
    CreateSurround,
    OpenPlayerZoneSettings(DeviceId),
    OpenPlayerAudioSettings(DeviceId),
    SetMasterLevel(DeviceId),
    SetSlaveTrim(DeviceId),
    TogglePinkNoise(DeviceId, String),
    SwapChannels(DeviceId, String),
    PlayLrTest(DeviceId, String),
    AskRemoveFixedGroup,
    ConfirmRemoveFixedGroup,
    CancelRemoveFixedGroup,
    StartPairSubwoofer(DeviceId),
    CommitPairSubwoofer {
        sub: DeviceId,
        target: DeviceId,
    },
    StartPairSecondary(DeviceId),
    RefreshUnpaired(DeviceId),
    SelectUnpairedSlave(usize),
    CommitPairSecondary {
        primary: DeviceId,
        pair_url: String,
        master_channel: ChannelMode,
    },
    FinishEditing,
}

pub(crate) struct ZonesPage {
    pub(crate) step: ZonesStep,
    pub(crate) kind: Option<FixedGroupKind>,
    pub(crate) selected: Vec<DeviceId>,
    pub(crate) last_selection_for_name: Vec<DeviceId>,
    pub(crate) name: String,
    pub(crate) name_edited: bool,
    pub(crate) master: Option<DeviceId>,
    pub(crate) rear_probe: Option<DeviceId>,
    pub(crate) playing_rear_noise: bool,
    pub(crate) channels: BTreeMap<DeviceId, ChannelMode>,
    pub(crate) distances: BTreeMap<DeviceId, f32>,
    pub(crate) editing: Option<FixedGroupSnapshot>,
    pub(crate) trims: BTreeMap<DeviceId, SlaveVolume>,
    pub(crate) loading_trims: bool,
    pub(crate) creating: bool,
    pub(crate) test_channels: BTreeSet<DeviceId>,
    pub(crate) confirming_remove: bool,
    pub(crate) pairing_sub: Option<DeviceId>,
    pub(crate) secondary: Option<SecondaryPairing>,
    pub(crate) from: Option<Box<crate::Pane>>,
    pub(crate) actions: Vec<ZoneAction>,
}

impl Default for ZonesPage {
    fn default() -> Self {
        Self::new()
    }
}

impl ZonesPage {
    pub(crate) fn new() -> Self {
        Self {
            step: ZonesStep::List,
            kind: None,
            selected: Vec::new(),
            last_selection_for_name: Vec::new(),
            name: String::new(),
            name_edited: false,
            master: None,
            rear_probe: None,
            playing_rear_noise: false,
            channels: BTreeMap::new(),
            distances: BTreeMap::new(),
            editing: None,
            trims: BTreeMap::new(),
            loading_trims: false,
            creating: false,
            test_channels: BTreeSet::new(),
            confirming_remove: false,
            pairing_sub: None,
            secondary: None,
            from: None,
            actions: Vec::new(),
        }
    }

    pub(crate) fn reset_wizard(&mut self) {
        self.step = ZonesStep::List;
        self.kind = None;
        self.selected.clear();
        self.last_selection_for_name.clear();
        self.name.clear();
        self.name_edited = false;
        self.master = None;
        self.rear_probe = None;
        self.playing_rear_noise = false;
        self.channels.clear();
        self.distances.clear();
        self.editing = None;
        self.trims.clear();
        self.loading_trims = false;
        self.creating = false;
        self.test_channels.clear();
        self.confirming_remove = false;
        self.pairing_sub = None;
        self.secondary = None;
    }

    /// Which player currently has a test sound playing (if any) when stepping
    /// back or leaving the pane.
    pub(crate) fn active_sound_device(&self) -> Option<DeviceId> {
        match self.step {
            ZonesStep::StereoOrigin => self.master,
            ZonesStep::SurroundRearOrigin if self.playing_rear_noise => self.rear_probe,
            ZonesStep::EditFixedGroup if !self.test_channels.is_empty() => {
                self.editing.as_ref().map(|e| e.master_id)
            }
            _ => None,
        }
    }
}

/// Collect all active fixed groups from a registry snapshot.
pub(crate) fn collect_fixed_groups(players: &[PlayerSnapshot]) -> Vec<FixedGroupSnapshot> {
    let by_id: BTreeMap<DeviceId, &PlayerSnapshot> = players.iter().map(|p| (p.id, p)).collect();
    let mut groups = Vec::new();

    for p in players {
        let Some(sync) = p.sync.as_ref() else {
            continue;
        };
        if !sync.is_fixed_group_master() {
            continue;
        }
        let kind = sync
            .fixed_group_kind()
            .unwrap_or(FixedGroupKind::MultiPlayer);
        let mut members = Vec::new();
        members.push(FixedGroupMember {
            id: p.id,
            name: sync.name.clone(),
            channel_mode: sync.channel_mode.clone(),
            is_master: true,
        });

        // Modern zone slaves (`<zoneSlave>`), falling back to pre-3.16 `<slave>`
        // entries whose SyncStatus marks them as zone slaves.
        if !sync.zone_slaves.is_empty() {
            for zs in &sync.zone_slaves {
                if let Some(sid) = zs.device_id() {
                    let sname = by_id
                        .get(&sid)
                        .and_then(|sp| sp.sync.as_ref().map(|s| s.name.clone()))
                        .or_else(|| zs.model_name.clone())
                        .unwrap_or_else(|| sid.host.to_string());
                    members.push(FixedGroupMember {
                        id: sid,
                        name: sname,
                        channel_mode: zs.channel_mode.clone(),
                        is_master: false,
                    });
                }
            }
        } else {
            for sid in sync.slave_ids() {
                let is_zone_member = by_id
                    .get(&sid)
                    .and_then(|sp| sp.sync.as_ref())
                    .is_some_and(|s| s.is_fixed_group_slave() || s.has_zone_slave_marker());
                if is_zone_member {
                    let sp = by_id[&sid];
                    let ssync = sp.sync.as_ref();
                    members.push(FixedGroupMember {
                        id: sid,
                        name: ssync.map_or_else(|| sp.name.clone(), |s| s.name.clone()),
                        channel_mode: ssync.and_then(|s| s.channel_mode.clone()),
                        is_master: false,
                    });
                }
            }
        }

        groups.push(FixedGroupSnapshot {
            master_id: p.id,
            name: sync.display_name().to_owned(),
            kind,
            zone_controller: sync.is_zone_controller(),
            zone_ungroup: sync.zone_ungroup.clone(),
            lr_swap_url: sync.lr_swap.as_ref().and_then(|l| l.url.clone()),
            lr_test_url: sync.lr_swap.as_ref().and_then(|l| l.test_sound.clone()),
            master_volume: p.volume,
            master_fixed_volume: sync.is_fixed_volume(),
            members,
        });
    }

    groups.sort_by_key(|a| a.name.to_lowercase());
    groups
}

/// Build the title, `SettingData` rows, and matching `ZoneAction` table for
/// the current `ZonesPage` step.
pub(crate) fn build_zones_view(
    page: &ZonesPage,
    players: &[PlayerSnapshot],
) -> (String, Vec<SettingData>, Vec<ZoneAction>) {
    let mut rows = Vec::new();
    let mut actions = Vec::new();

    let push_heading = |rows: &mut Vec<SettingData>, title: &str| {
        rows.push(SettingData {
            index: -1,
            label: title.to_owned(),
            heading: true,
            available: true,
            ..SettingData::blank()
        });
    };

    let push_action = |rows: &mut Vec<SettingData>,
                       actions: &mut Vec<ZoneAction>,
                       mut data: SettingData,
                       act: ZoneAction| {
        let idx = actions.len() as i32;
        data.index = idx;
        rows.push(data);
        actions.push(act);
    };

    match page.step {
        ZonesStep::List => {
            let fixed = collect_fixed_groups(players);
            push_heading(&mut rows, "Fixed groups");
            if fixed.is_empty() {
                rows.push(SettingData {
                    index: -1,
                    label: "No fixed groups configured".to_owned(),
                    detail: "Create a stereo pair, home theater group, or named multi-player group below".to_owned(),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            } else {
                for fg in &fixed {
                    let names: Vec<String> = fg
                        .members
                        .iter()
                        .map(
                            |m| match m.channel_mode.as_deref().and_then(ChannelMode::parse) {
                                Some(mode) if mode != ChannelMode::Default => {
                                    format!("{} ({})", m.name, mode.display_label())
                                }
                                _ => m.name.clone(),
                            },
                        )
                        .collect();
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: fg.name.clone(),
                            detail: format!("{} · {}", fg.kind.label(), names.join(" + ")),
                            glyph: Some(match fg.kind {
                                FixedGroupKind::Surround => Glyph::Tv,
                                FixedGroupKind::Stereo | FixedGroupKind::MultiPlayer => {
                                    Glyph::Grouped
                                }
                            }),
                            control: "link",
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::OpenFixedGroup(fg.master_id),
                    );
                }
            }

            // Standalone candidates for availability hints.
            let syncs: Vec<&SyncStatus> = players
                .iter()
                .filter(|p| p.reachable && !p.upgrading)
                .filter_map(|p| p.sync.as_ref())
                .collect();
            let stereo_pool: Vec<&SyncStatus> = syncs
                .iter()
                .copied()
                .filter(|s| can_join_stereo_pair(s))
                .collect();
            let multi_pool: Vec<&SyncStatus> = syncs
                .iter()
                .copied()
                .filter(|s| can_join_multi_group(s))
                .collect();
            let surround_pool: Vec<&SyncStatus> = syncs
                .iter()
                .copied()
                .filter(|s| can_join_surround(s))
                .collect();

            let can_stereo = has_valid_stereo_pair(&stereo_pool);
            let can_multi = multi_pool.len() >= 2;
            let can_surround = has_valid_surround_group(&surround_pool);

            push_heading(&mut rows, "Create fixed group");
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Stereo Pair".to_owned(),
                    detail: if can_stereo {
                        "Pair two compatible speakers as Left and Right".to_owned()
                    } else {
                        "Needs two ungrouped speakers that support Left/Right pairing".to_owned()
                    },
                    glyph: Some(Glyph::Group),
                    control: "link",
                    available: can_stereo,
                    ..SettingData::blank()
                },
                ZoneAction::StartCreate(FixedGroupKind::Stereo),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Multi-Player Group".to_owned(),
                    detail: if can_multi {
                        "Create a persistent named group (e.g. Downstairs)".to_owned()
                    } else {
                        "Needs at least two ungrouped players".to_owned()
                    },
                    glyph: Some(Glyph::Grouped),
                    control: "link",
                    available: can_multi,
                    ..SettingData::blank()
                },
                ZoneAction::StartCreate(FixedGroupKind::MultiPlayer),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Home Theater Group".to_owned(),
                    detail: if can_surround {
                        "Bond a TV front player with rear surround speakers".to_owned()
                    } else {
                        "Needs a front master player plus compatible rear speakers".to_owned()
                    },
                    glyph: Some(Glyph::Tv),
                    control: "link",
                    available: can_surround,
                    ..SettingData::blank()
                },
                ZoneAction::StartCreate(FixedGroupKind::Surround),
            );

            // Hardware pairing entries when relevant players are present.
            let subs: Vec<&PlayerSnapshot> = players
                .iter()
                .filter(|p| {
                    p.reachable
                        && !p.upgrading
                        && p.sync.as_ref().is_some_and(SyncStatus::is_subwoofer)
                })
                .collect();
            let waiting_secondary: Vec<&PlayerSnapshot> = players
                .iter()
                .filter(|p| {
                    p.reachable
                        && !p.upgrading
                        && p.sync
                            .as_ref()
                            .is_some_and(SyncStatus::needs_secondary_player)
                })
                .collect();

            if !subs.is_empty() || !waiting_secondary.is_empty() {
                push_heading(&mut rows, "Hardware pairing");
                for sub in subs {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: format!("Pair Subwoofer+ ({})", sub.name),
                            detail: format!("{} · connect wirelessly to a player", sub.model),
                            glyph: Some(Glyph::Group),
                            control: "link",
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::StartPairSubwoofer(sub.id),
                    );
                }
                for primary in waiting_secondary {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: format!("Pair Secondary Speaker ({})", primary.name),
                            detail: "Waiting to link with a companion speaker".to_owned(),
                            glyph: Some(Glyph::Group),
                            control: "link",
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::StartPairSecondary(primary.id),
                    );
                }
            }

            ("Fixed Groups".to_owned(), rows, actions)
        }

        ZonesStep::SelectPlayers => {
            let kind = page.kind.unwrap_or(FixedGroupKind::MultiPlayer);
            let eligible: Vec<&PlayerSnapshot> = players
                .iter()
                .filter(|p| p.reachable && !p.upgrading)
                .filter(|p| {
                    p.sync.as_ref().is_some_and(|s| match kind {
                        FixedGroupKind::Stereo => can_join_stereo_pair(s),
                        FixedGroupKind::MultiPlayer => can_join_multi_group(s),
                        FixedGroupKind::Surround => can_join_surround(s),
                    })
                })
                .collect();

            let prompt = match kind {
                FixedGroupKind::Stereo => "Select the two speakers to pair",
                FixedGroupKind::MultiPlayer => "Select two or more players for the named group",
                FixedGroupKind::Surround => "Select the front player and 1 or 2 rear speakers",
            };
            push_heading(&mut rows, prompt);

            for p in &eligible {
                let checked = page.selected.contains(&p.id);
                let at_cap = !checked
                    && ((kind == FixedGroupKind::Stereo && page.selected.len() >= 2)
                        || (kind == FixedGroupKind::Surround && page.selected.len() >= 3));
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: p.name.clone(),
                        detail: p.model.clone(),
                        glyph: Some(Glyph::Speaker),
                        control: "boolean",
                        on: checked,
                        available: !at_cap,
                        ..SettingData::blank()
                    },
                    ZoneAction::ToggleCandidate(p.id),
                );
            }

            let chosen_syncs: Vec<&SyncStatus> = page
                .selected
                .iter()
                .filter_map(|id| players.iter().find(|p| p.id == *id))
                .filter_map(|p| p.sync.as_ref())
                .collect();
            let valid = match kind {
                FixedGroupKind::Stereo => valid_stereo_selection(&chosen_syncs),
                FixedGroupKind::MultiPlayer => chosen_syncs.len() >= 2,
                FixedGroupKind::Surround => valid_surround_selection(&chosen_syncs),
            };

            let hint = if valid {
                format!("{} selected", page.selected.len())
            } else {
                match kind {
                    FixedGroupKind::Stereo => {
                        format!(
                            "{} selected · pick two speakers supporting Left and Right",
                            page.selected.len()
                        )
                    }
                    FixedGroupKind::MultiPlayer => {
                        format!(
                            "{} selected · pick at least two players",
                            page.selected.len()
                        )
                    }
                    FixedGroupKind::Surround => {
                        format!(
                            "{} selected · pick a front master plus 1 or 2 rear speakers",
                            page.selected.len()
                        )
                    }
                }
            };
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Continue".to_owned(),
                    detail: hint,
                    control: "button",
                    value: "Next".to_owned(),
                    available: valid,
                    ..SettingData::blank()
                },
                ZoneAction::PlayersNext,
            );

            (kind.label().to_owned(), rows, actions)
        }

        ZonesStep::NameZone => {
            let kind = page.kind.unwrap_or(FixedGroupKind::MultiPlayer);
            push_heading(&mut rows, "Name your fixed group");
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Group name".to_owned(),
                    detail: "Shown as one room in the player list".to_owned(),
                    glyph: Some(Glyph::Edit),
                    control: "text",
                    value: page.name.clone(),
                    available: !page.creating,
                    as_typed: true,
                    ..SettingData::blank()
                },
                ZoneAction::SetName,
            );

            let (row_label, button_label) = match kind {
                FixedGroupKind::MultiPlayer => (
                    "Create fixed group",
                    if page.creating {
                        "Creating…"
                    } else {
                        "Create"
                    },
                ),
                FixedGroupKind::Stereo | FixedGroupKind::Surround => ("Continue", "Next"),
            };
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: row_label.to_owned(),
                    detail: if page.name.trim().is_empty() {
                        "Enter a name to continue".to_owned()
                    } else {
                        format!("{} · {} players", kind.label(), page.selected.len())
                    },
                    glyph: Some(Glyph::Check),
                    control: "button",
                    value: button_label.to_owned(),
                    available: !page.creating && !page.name.trim().is_empty(),
                    ..SettingData::blank()
                },
                ZoneAction::NameNext,
            );

            (kind.label().to_owned(), rows, actions)
        }

        ZonesStep::StereoOrigin => {
            let master_name = page
                .master
                .and_then(|id| players.iter().find(|p| p.id == id))
                .map_or("The speaker", |p| p.name.as_str());
            push_heading(&mut rows, "Where is the sound coming from?");
            rows.push(SettingData {
                index: -1,
                label: format!("Playing a test tone on {master_name}"),
                detail: "Pick whether that speaker sits on your Left or your Right".to_owned(),
                glyph: Some(Glyph::Sounding),
                control: "none",
                available: true,
                ..SettingData::blank()
            });
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Left Speaker".to_owned(),
                    detail: format!("{master_name} is on the left"),
                    glyph: Some(Glyph::Speaker),
                    control: "button",
                    value: "Left".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::PickStereoMasterChannel(ChannelMode::Left),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Right Speaker".to_owned(),
                    detail: format!("{master_name} is on the right"),
                    glyph: Some(Glyph::Speaker),
                    control: "button",
                    value: "Right".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::PickStereoMasterChannel(ChannelMode::Right),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Test tone".to_owned(),
                    detail: "Play the identification sound again".to_owned(),
                    glyph: Some(Glyph::Play),
                    control: "button",
                    value: "Play again".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::ReplayStereoSound,
            );

            ("Stereo Pair".to_owned(), rows, actions)
        }

        ZonesStep::SurroundFront => {
            push_heading(&mut rows, "Which player is connected to your TV?");
            let selected_players: Vec<&PlayerSnapshot> = page
                .selected
                .iter()
                .filter_map(|id| players.iter().find(|p| p.id == *id))
                .collect();
            for p in &selected_players {
                let others: Vec<&SyncStatus> = selected_players
                    .iter()
                    .filter(|o| o.id != p.id)
                    .filter_map(|o| o.sync.as_ref())
                    .collect();
                let eligible_front = p
                    .sync
                    .as_ref()
                    .is_some_and(|s| can_be_surround_front_master(s, &others));
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: p.name.clone(),
                        detail: if eligible_front {
                            format!("{} · front channel master", p.model)
                        } else {
                            format!("{} · rear speaker", p.model)
                        },
                        glyph: Some(if eligible_front {
                            Glyph::Tv
                        } else {
                            Glyph::Speaker
                        }),
                        control: "link",
                        available: eligible_front,
                        ..SettingData::blank()
                    },
                    ZoneAction::PickSurroundFront(p.id),
                );
            }

            ("Home Theater Group".to_owned(), rows, actions)
        }

        ZonesStep::SurroundRearOrigin => {
            let probe_name = page
                .rear_probe
                .and_then(|id| players.iter().find(|p| p.id == id))
                .map_or("One rear speaker", |p| p.name.as_str());
            push_heading(&mut rows, "Which rear speaker is making a sound?");
            rows.push(SettingData {
                index: -1,
                label: if page.playing_rear_noise {
                    format!("Playing pink noise on {probe_name}")
                } else {
                    format!("Identify {probe_name}")
                },
                detail: if page.playing_rear_noise {
                    "Pick whether that speaker sits on your Left Rear or Right Rear".to_owned()
                } else {
                    "Press Play again to hear pink noise, then pick Left Rear or Right Rear"
                        .to_owned()
                },
                glyph: Some(if page.playing_rear_noise {
                    Glyph::Sounding
                } else {
                    Glyph::Volume
                }),
                control: "none",
                available: true,
                ..SettingData::blank()
            });
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Left Rear".to_owned(),
                    detail: format!("{probe_name} is the left surround speaker"),
                    glyph: Some(Glyph::Speaker),
                    control: "button",
                    value: "Left".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::PickRearChannel(ChannelMode::SideLeft),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Right Rear".to_owned(),
                    detail: format!("{probe_name} is the right surround speaker"),
                    glyph: Some(Glyph::Speaker),
                    control: "button",
                    value: "Right".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::PickRearChannel(ChannelMode::SideRight),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Pink noise".to_owned(),
                    detail: "Play the identification sound again".to_owned(),
                    glyph: Some(Glyph::Play),
                    control: "button",
                    value: "Play again".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::ReplayRearSound,
            );

            ("Home Theater Group".to_owned(), rows, actions)
        }

        ZonesStep::SurroundDistances => {
            push_heading(&mut rows, "Speaker distance from listening position");
            for &id in &page.selected {
                let name = players
                    .iter()
                    .find(|p| p.id == id)
                    .map_or_else(|| id.host.to_string(), |p| p.name.clone());
                let role = page
                    .channels
                    .get(&id)
                    .map_or("Speaker", |m| m.display_label());
                let dist = page.distances.get(&id).copied().unwrap_or(1.6);
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: format!("{name} ({role})"),
                        detail: "Distance in meters".to_owned(),
                        glyph: Some(Glyph::Gauge),
                        control: "range",
                        value: format!("{dist:.1}"),
                        number: dist,
                        minimum: 0.5,
                        maximum: 10.0,
                        step: 0.1,
                        units: "m".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::SetDistance(id),
                );
            }
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: format!("Create {}", page.name.trim()),
                    detail: "Bond these speakers into a Home Theater Group".to_owned(),
                    glyph: Some(Glyph::Check),
                    control: "button",
                    value: if page.creating {
                        "Creating…"
                    } else {
                        "Create"
                    }
                    .to_owned(),
                    available: !page.creating
                        && !page.name.trim().is_empty()
                        && page.master.is_some(),
                    ..SettingData::blank()
                },
                ZoneAction::CreateSurround,
            );

            ("Home Theater Group".to_owned(), rows, actions)
        }

        ZonesStep::EditFixedGroup => {
            let Some(saved_fg) = page.editing.as_ref() else {
                return ("Fixed Group".to_owned(), rows, actions);
            };
            // Re-read the live snapshot from `players` so channel swaps,
            // renames, or volume changes reflect immediately without re-opening.
            let live_fg = collect_fixed_groups(players)
                .into_iter()
                .find(|g| g.master_id == saved_fg.master_id);
            let fg = live_fg.as_ref().unwrap_or(saved_fg);
            push_heading(&mut rows, fg.kind.label());

            // Modern firmware exposes full zone settings at `/Settings?id=zone`.
            if fg.zone_controller {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Zone Settings".to_owned(),
                        detail: "Open player-hosted stereo / surround configuration".to_owned(),
                        glyph: Some(Glyph::Settings),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::OpenPlayerZoneSettings(fg.master_id),
                );
            }

            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Audio Settings".to_owned(),
                    detail: "Tone controls, subwoofer crossover, and output settings".to_owned(),
                    glyph: Some(Glyph::Tone),
                    control: "link",
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::OpenPlayerAudioSettings(fg.master_id),
            );

            if let Some(test_url) = fg.lr_test_url.as_ref() {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Test Left / Right Sound".to_owned(),
                        detail: "Play speaker identification tone".to_owned(),
                        glyph: Some(Glyph::Sounding),
                        control: "button",
                        value: "Test".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::PlayLrTest(fg.master_id, test_url.clone()),
                );
            }

            if let Some(swap_url) = fg.lr_swap_url.as_ref() {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Swap Left / Right".to_owned(),
                        detail: "Reverse which speaker plays Left and Right".to_owned(),
                        glyph: Some(Glyph::Swap),
                        control: "button",
                        value: "Swap".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::SwapChannels(fg.master_id, swap_url.clone()),
                );
            }

            // Per-channel level / dB trim controls.
            push_heading(&mut rows, "Channel levels & trim");
            for member in &fg.members {
                let role = member
                    .channel_mode
                    .as_deref()
                    .and_then(ChannelMode::parse)
                    .map_or("", ChannelMode::display_label);
                let label = if role.is_empty() {
                    member.name.clone()
                } else {
                    format!("{} ({role})", member.name)
                };

                if member.is_master {
                    let level = fg.master_volume.clamp(0, 100);
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label,
                            detail: if fg.master_fixed_volume {
                                "Master output is fixed".to_owned()
                            } else {
                                "Master level".to_owned()
                            },
                            glyph: Some(Glyph::Volume),
                            control: "range",
                            value: level.to_string(),
                            number: level as f32,
                            minimum: 0.0,
                            maximum: 100.0,
                            step: 1.0,
                            units: "%".to_owned(),
                            available: !fg.master_fixed_volume && fg.master_volume >= 0,
                            ..SettingData::blank()
                        },
                        ZoneAction::SetMasterLevel(member.id),
                    );
                } else if let Some(sv) = page.trims.get(&member.id) {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label,
                            detail: "Channel trim".to_owned(),
                            glyph: Some(Glyph::Volume),
                            control: "range",
                            value: format!("{:+.1}", sv.db),
                            number: sv.db,
                            minimum: sv.min,
                            maximum: sv.max,
                            step: sv.step,
                            units: "dB".to_owned(),
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::SetSlaveTrim(member.id),
                    );
                } else {
                    rows.push(SettingData {
                        index: -1,
                        label,
                        detail: if page.loading_trims {
                            "Loading channel trim…".to_owned()
                        } else {
                            "Bonded member".to_owned()
                        },
                        glyph: Some(Glyph::Speaker),
                        control: "none",
                        available: !page.loading_trims,
                        ..SettingData::blank()
                    });
                }

                if fg.kind == FixedGroupKind::Surround
                    && let Some(ch) = member.channel_mode.as_deref()
                    && !ch.eq_ignore_ascii_case("subwoofer")
                {
                    let playing = page.test_channels.contains(&member.id);
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: format!("Pink noise · {}", member.name),
                            detail: if playing {
                                "Playing calibration noise on this channel".to_owned()
                            } else {
                                "Test this channel's balance".to_owned()
                            },
                            glyph: Some(if playing {
                                Glyph::Sounding
                            } else {
                                Glyph::Play
                            }),
                            control: "button",
                            value: if playing { "Stop" } else { "Test" }.to_owned(),
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::TogglePinkNoise(member.id, ch.to_owned()),
                    );
                }
            }

            push_heading(&mut rows, "Dissolve fixed group");
            if page.confirming_remove {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: format!("Confirm removing {}?", fg.name),
                        detail: "Each speaker will return as an independent player".to_owned(),
                        glyph: Some(Glyph::Ungroup),
                        control: "button",
                        value: "Remove".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::ConfirmRemoveFixedGroup,
                );
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Keep fixed group".to_owned(),
                        control: "button",
                        value: "Cancel".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::CancelRemoveFixedGroup,
                );
            } else {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Remove Fixed Group".to_owned(),
                        detail: "Unbond these speakers".to_owned(),
                        glyph: Some(Glyph::Ungroup),
                        control: "button",
                        value: "Remove".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::AskRemoveFixedGroup,
                );
            }

            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Finish editing".to_owned(),
                    detail: "Return to Fixed Groups".to_owned(),
                    glyph: Some(Glyph::Check),
                    control: "button",
                    value: "Done".to_owned(),
                    available: true,
                    ..SettingData::blank()
                },
                ZoneAction::FinishEditing,
            );

            (fg.name.clone(), rows, actions)
        }

        ZonesStep::PairSubwoofer => {
            let Some(sub_id) = page.pairing_sub else {
                return ("Pair Subwoofer+".to_owned(), rows, actions);
            };
            let sub_name = players
                .iter()
                .find(|p| p.id == sub_id)
                .map_or("Subwoofer+", |p| p.name.as_str());
            push_heading(&mut rows, &format!("Pair {sub_name} to a player"));

            let targets: Vec<&PlayerSnapshot> = players
                .iter()
                .filter(|p| {
                    p.id != sub_id
                        && p.reachable
                        && !p.upgrading
                        && p.sync.as_ref().is_some_and(|s| {
                            s.is_selectable() && !s.is_subwoofer() && s.can_pair_with_sub()
                        })
                })
                .collect();

            if targets.is_empty() {
                rows.push(SettingData {
                    index: -1,
                    label: "No compatible players found".to_owned(),
                    detail: "No reachable player currently advertises wireless Subwoofer+ pairing"
                        .to_owned(),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            } else {
                for target in targets {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: target.name.clone(),
                            detail: target.model.clone(),
                            glyph: Some(Glyph::Speaker),
                            control: "button",
                            value: "Pair".to_owned(),
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::CommitPairSubwoofer {
                            sub: sub_id,
                            target: target.id,
                        },
                    );
                }
            }

            ("Pair Subwoofer+".to_owned(), rows, actions)
        }

        ZonesStep::PairSecondary => {
            let Some(sec) = page.secondary.as_ref() else {
                return ("Pair Secondary Speaker".to_owned(), rows, actions);
            };
            push_heading(
                &mut rows,
                &format!("Companion speakers for {}", sec.primary_name),
            );
            if sec.loading {
                rows.push(SettingData {
                    index: -1,
                    label: "Searching for unpaired speakers…".to_owned(),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            } else if sec.slaves.is_empty() {
                rows.push(SettingData {
                    index: -1,
                    label: "No unpaired companion speakers found".to_owned(),
                    detail: "Make sure the second speaker is powered on and in pairing mode"
                        .to_owned(),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Search again".to_owned(),
                        detail: "Ask this speaker to scan for nearby companions".to_owned(),
                        glyph: Some(Glyph::Rescan),
                        control: "button",
                        value: "Scan".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::RefreshUnpaired(sec.primary_id),
                );
            } else if let Some(sel) = sec.selected_index.and_then(|i| sec.slaves.get(i)) {
                rows.push(SettingData {
                    index: -1,
                    label: format!("Choose position for {}", sec.primary_name),
                    detail: format!("Pairing with {} ({})", sel.model_name, sel.mac),
                    glyph: Some(Glyph::Speaker),
                    control: "none",
                    available: true,
                    ..SettingData::blank()
                });
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: format!("{} is Left", sec.primary_name),
                        control: "button",
                        value: "Pair Left".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::CommitPairSecondary {
                        primary: sec.primary_id,
                        pair_url: sel.pair_url.clone(),
                        master_channel: ChannelMode::Left,
                    },
                );
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: format!("{} is Right", sec.primary_name),
                        control: "button",
                        value: "Pair Right".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    ZoneAction::CommitPairSecondary {
                        primary: sec.primary_id,
                        pair_url: sel.pair_url.clone(),
                        master_channel: ChannelMode::Right,
                    },
                );
            } else {
                for (i, s) in sec.slaves.iter().enumerate() {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: if s.model_name.is_empty() {
                                s.model.clone()
                            } else {
                                s.model_name.clone()
                            },
                            detail: format!("{} · {}", s.mac, s.version),
                            glyph: Some(Glyph::Speaker),
                            control: "link",
                            available: true,
                            ..SettingData::blank()
                        },
                        ZoneAction::SelectUnpairedSlave(i),
                    );
                }
            }

            ("Pair Secondary Speaker".to_owned(), rows, actions)
        }
    }
}
