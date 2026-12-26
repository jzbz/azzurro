//! Per-player hardware controls pane: Audio Settings shortcut, Move Playback,
//! Audio Presets (listening modes), Chassis Inputs (NAD / DALI Sound Hub),
//! Bluetooth Headphones pairing (`/BTDevices`), uninitialized player setup
//! (`/Name` + `/SetInitialized`), and Fixed Group / Subwoofer+ shortcuts.

use bluos::DeviceId;
use bluos::status::SyncStatus;
use bluos::zones::{AudioPreset, BluetoothDevices};

use crate::SettingData;
use crate::glyphs::Glyph;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayerToolsStep {
    Overview,
    Bluetooth,
    Setup,
}

#[derive(Debug, Clone)]
pub(crate) enum PlayerToolAction {
    OpenAudioSettings(DeviceId),
    OpenAllSettings(DeviceId),
    MovePlaybackHere(DeviceId),
    SelectAudioPreset {
        url: String,
        field_name: String,
        option_names: Vec<String>,
    },
    SelectChassisInput {
        item_ids: Vec<String>,
    },
    OpenBluetooth,
    BluetoothRefresh,
    BluetoothConnect(String),
    BluetoothDisconnect,
    BluetoothUnpair(String),
    OpenSetup,
    SetSetupName,
    FinishSetup,
    CheckUpgrade(DeviceId),
    OpenFixedGroup(DeviceId),
    OpenPairSubwoofer(DeviceId),
    OpenPairSecondary(DeviceId),
}

pub(crate) struct PlayerToolsPage {
    pub(crate) device: DeviceId,
    pub(crate) name: String,
    pub(crate) step: PlayerToolsStep,
    pub(crate) audio_preset: Option<AudioPreset>,
    pub(crate) loading_preset: bool,
    pub(crate) bluetooth: Option<BluetoothDevices>,
    pub(crate) loading_bt: bool,
    pub(crate) bt_busy: bool,
    pub(crate) bt_error: Option<String>,
    pub(crate) setup_name: String,
    pub(crate) actions: Vec<PlayerToolAction>,
}

impl PlayerToolsPage {
    pub(crate) fn new(device: DeviceId, name: String, has_preset: bool) -> Self {
        Self {
            device,
            setup_name: name.clone(),
            name,
            step: PlayerToolsStep::Overview,
            audio_preset: None,
            loading_preset: has_preset,
            bluetooth: None,
            loading_bt: false,
            bt_busy: false,
            bt_error: None,
            actions: Vec::new(),
        }
    }
}

pub(crate) fn build_player_tools_view(
    page: &PlayerToolsPage,
    sync: Option<&SyncStatus>,
    can_move_here: bool,
) -> (String, Vec<SettingData>, Vec<PlayerToolAction>) {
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
                       actions: &mut Vec<PlayerToolAction>,
                       mut data: SettingData,
                       act: PlayerToolAction| {
        let idx = actions.len() as i32;
        data.index = idx;
        rows.push(data);
        actions.push(act);
    };

    match page.step {
        PlayerToolsStep::Overview => {
            let model = sync.map_or("BluOS Player", SyncStatus::display_model);
            push_heading(&mut rows, &format!("{} · {model}", page.name));

            if can_move_here {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Move playback here".to_owned(),
                        detail: "Transfer the active queue and playback to this player".to_owned(),
                        glyph: Some(Glyph::Swap),
                        control: "button",
                        value: "Transfer".to_owned(),
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::MovePlaybackHere(page.device),
                );
            }

            if let Some(preset) = page.audio_preset.as_ref()
                && !preset.options.is_empty()
                && let Some(url) = preset.url.as_ref()
            {
                let current_idx = preset
                    .current
                    .as_deref()
                    .and_then(|c| preset.options.iter().position(|o| o.name == c))
                    .unwrap_or(0) as i32;
                let labels: Vec<String> = preset
                    .options
                    .iter()
                    .map(|o| o.display_name.clone())
                    .collect();
                let names: Vec<String> = preset.options.iter().map(|o| o.name.clone()).collect();
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: preset.display_name.clone(),
                        detail: "Listening mode / audio preset".to_owned(),
                        glyph: Some(Glyph::Tone),
                        control: "list",
                        options: labels,
                        option_index: current_idx,
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::SelectAudioPreset {
                        url: url.clone(),
                        field_name: preset.name.clone(),
                        option_names: names,
                    },
                );
            } else if page.loading_preset {
                rows.push(SettingData {
                    index: -1,
                    label: "Loading audio presets…".to_owned(),
                    glyph: Some(Glyph::Tone),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            }

            if let Some(ext) = sync.and_then(|s| s.external_source.as_ref())
                && !ext.items.is_empty()
            {
                let current_idx = ext
                    .id
                    .and_then(|cur| ext.items.iter().position(|it| it.id == Some(cur)))
                    .unwrap_or(0) as i32;
                let labels: Vec<String> = ext.items.iter().map(|i| i.name.clone()).collect();
                let ids: Vec<String> = ext
                    .items
                    .iter()
                    .filter_map(|i| i.id.map(|id| id.to_string()))
                    .collect();
                if ids.len() == labels.len() {
                    push_action(
                        &mut rows,
                        &mut actions,
                        SettingData {
                            label: "Chassis Input".to_owned(),
                            detail: "Switch external amplifier or hub input".to_owned(),
                            glyph: Some(Glyph::Cable),
                            control: "list",
                            options: labels,
                            option_index: current_idx,
                            available: true,
                            ..SettingData::blank()
                        },
                        PlayerToolAction::SelectChassisInput { item_ids: ids },
                    );
                }
            }

            if sync.is_some_and(SyncStatus::supports_bluetooth_output) {
                let connected_desc = sync
                    .and_then(|s| s.bluetooth_output.as_ref())
                    .and_then(|bt| bt.name.as_deref())
                    .filter(|n| !n.is_empty())
                    .map_or_else(
                        || "Pair or connect Bluetooth headphones".to_owned(),
                        |name| format!("Connected: {name}"),
                    );
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Bluetooth Headphones".to_owned(),
                        detail: connected_desc,
                        glyph: Some(Glyph::Bluetooth),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::OpenBluetooth,
                );
            }

            if sync.is_some_and(|s| s.initialized == Some(false)) {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Set Up Player".to_owned(),
                        detail: "Name this player and finish initial setup".to_owned(),
                        glyph: Some(Glyph::Settings),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::OpenSetup,
                );
            }

            if sync.is_some_and(SyncStatus::is_fixed_group_master) {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Edit Fixed Group".to_owned(),
                        detail: "Adjust channel trim, swap L/R, or dissolve this group".to_owned(),
                        glyph: Some(Glyph::Grouped),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::OpenFixedGroup(page.device),
                );
            }

            if sync.is_some_and(SyncStatus::is_subwoofer) {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Pair Subwoofer+".to_owned(),
                        detail: "Bond this subwoofer wirelessly to a player".to_owned(),
                        glyph: Some(Glyph::Group),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::OpenPairSubwoofer(page.device),
                );
            }

            if sync.is_some_and(SyncStatus::needs_secondary_player) {
                push_action(
                    &mut rows,
                    &mut actions,
                    SettingData {
                        label: "Pair Secondary Speaker".to_owned(),
                        detail: "Link with a companion speaker".to_owned(),
                        glyph: Some(Glyph::Group),
                        control: "link",
                        available: true,
                        ..SettingData::blank()
                    },
                    PlayerToolAction::OpenPairSecondary(page.device),
                );
            }

            push_heading(&mut rows, "Settings");
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Audio Settings".to_owned(),
                    detail: "Tone controls, volume limits, and output settings".to_owned(),
                    glyph: Some(Glyph::Tone),
                    control: "link",
                    available: true,
                    ..SettingData::blank()
                },
                PlayerToolAction::OpenAudioSettings(page.device),
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "All Player Settings".to_owned(),
                    detail: "Open every setting page for this player".to_owned(),
                    glyph: Some(Glyph::Settings),
                    control: "link",
                    available: true,
                    ..SettingData::blank()
                },
                PlayerToolAction::OpenAllSettings(page.device),
            );

            (page.name.clone(), rows, actions)
        }

        PlayerToolsStep::Bluetooth => {
            push_heading(&mut rows, "Bluetooth Headphones");
            let busy = page.loading_bt || page.bt_busy;
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Scan for devices".to_owned(),
                    detail: "Search for nearby Bluetooth headphones in pairing mode".to_owned(),
                    glyph: Some(Glyph::Rescan),
                    control: "button",
                    value: if page.loading_bt {
                        "Scanning…"
                    } else {
                        "Scan"
                    }
                    .to_owned(),
                    available: !busy,
                    ..SettingData::blank()
                },
                PlayerToolAction::BluetoothRefresh,
            );

            if let Some(bt) = page.bluetooth.as_ref() {
                let paired: Vec<_> = bt
                    .devices
                    .iter()
                    .filter(|d| d.paired || d.connected || d.connecting)
                    .collect();
                let available: Vec<_> = bt
                    .devices
                    .iter()
                    .filter(|d| !d.paired && !d.connected && !d.connecting)
                    .collect();

                if !paired.is_empty() {
                    push_heading(&mut rows, "Paired devices");
                    for dev in paired {
                        let status = if dev.connected {
                            "Connected"
                        } else if dev.connecting {
                            "Connecting…"
                        } else {
                            "Paired"
                        };
                        if dev.connected {
                            push_action(
                                &mut rows,
                                &mut actions,
                                SettingData {
                                    label: dev.name.clone(),
                                    detail: status.to_owned(),
                                    glyph: Some(Glyph::Headphones),
                                    control: "button",
                                    value: "Disconnect".to_owned(),
                                    available: !busy,
                                    ..SettingData::blank()
                                },
                                PlayerToolAction::BluetoothDisconnect,
                            );
                        } else {
                            push_action(
                                &mut rows,
                                &mut actions,
                                SettingData {
                                    label: dev.name.clone(),
                                    detail: status.to_owned(),
                                    glyph: Some(Glyph::Headphones),
                                    control: "button",
                                    value: "Connect".to_owned(),
                                    available: !dev.connecting && !busy,
                                    ..SettingData::blank()
                                },
                                PlayerToolAction::BluetoothConnect(dev.id.clone()),
                            );
                        }
                        push_action(
                            &mut rows,
                            &mut actions,
                            SettingData {
                                label: format!("Forget {}", dev.name),
                                detail: "Unpair from this player".to_owned(),
                                glyph: Some(Glyph::Clear),
                                control: "button",
                                value: "Forget".to_owned(),
                                available: !busy,
                                ..SettingData::blank()
                            },
                            PlayerToolAction::BluetoothUnpair(dev.id.clone()),
                        );
                    }
                }

                if !available.is_empty() {
                    push_heading(&mut rows, "Available devices");
                    for dev in available {
                        push_action(
                            &mut rows,
                            &mut actions,
                            SettingData {
                                label: dev.name.clone(),
                                detail: dev.mac.clone().unwrap_or_else(|| dev.id.clone()),
                                glyph: Some(Glyph::Bluetooth),
                                control: "button",
                                value: "Pair".to_owned(),
                                available: !busy,
                                ..SettingData::blank()
                            },
                            PlayerToolAction::BluetoothConnect(dev.id.clone()),
                        );
                    }
                }

                if bt.devices.is_empty() && !page.loading_bt {
                    rows.push(SettingData {
                        index: -1,
                        label: "No Bluetooth devices found".to_owned(),
                        detail: "Put your headphones in pairing mode and press Scan".to_owned(),
                        control: "none",
                        available: false,
                        ..SettingData::blank()
                    });
                }
            } else if page.loading_bt {
                rows.push(SettingData {
                    index: -1,
                    label: "Loading Bluetooth devices…".to_owned(),
                    glyph: Some(Glyph::Bluetooth),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            } else if let Some(err) = page.bt_error.as_ref() {
                rows.push(SettingData {
                    index: -1,
                    label: "Could not read Bluetooth devices".to_owned(),
                    detail: err.clone(),
                    glyph: Some(Glyph::Info),
                    control: "none",
                    available: false,
                    ..SettingData::blank()
                });
            }

            (format!("{} · Bluetooth", page.name), rows, actions)
        }

        PlayerToolsStep::Setup => {
            push_heading(&mut rows, "Initial player setup");
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Room name".to_owned(),
                    detail: "Choose a name for this player".to_owned(),
                    glyph: Some(Glyph::Edit),
                    control: "text",
                    value: page.setup_name.clone(),
                    available: true,
                    as_typed: true,
                    ..SettingData::blank()
                },
                PlayerToolAction::SetSetupName,
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Finish setup".to_owned(),
                    detail: "Save room name and mark player ready".to_owned(),
                    glyph: Some(Glyph::Check),
                    control: "button",
                    value: "Save & Finish".to_owned(),
                    available: !page.setup_name.trim().is_empty(),
                    ..SettingData::blank()
                },
                PlayerToolAction::FinishSetup,
            );
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: "Check for firmware update".to_owned(),
                    detail: "Verify whether newer firmware is available before use".to_owned(),
                    glyph: Some(Glyph::Rescan),
                    control: "link",
                    available: true,
                    ..SettingData::blank()
                },
                PlayerToolAction::CheckUpgrade(page.device),
            );

            (format!("Set Up {}", page.name), rows, actions)
        }
    }
}
