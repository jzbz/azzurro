//! Custom Installation — bulk room renaming across all discovered players,
//! mirroring BluOS Controller's Custom Installation → Room Names view.

use bluos::DeviceId;

use crate::SettingData;
use crate::glyphs::Glyph;
use crate::zones::PlayerSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RoomSort {
    #[default]
    Name,
    Ip,
}

#[derive(Debug, Clone)]
pub(crate) enum CustomInstallAction {
    ToggleSort,
    Rename(DeviceId),
    Refresh,
}

#[derive(Default)]
pub(crate) struct CustomInstallPage {
    pub sort: RoomSort,
    pub actions: Vec<CustomInstallAction>,
    pub from: Option<Box<crate::Pane>>,
}

pub(crate) fn build_custom_install_view(
    page: &CustomInstallPage,
    players: &[PlayerSnapshot],
) -> (String, Vec<SettingData>, Vec<CustomInstallAction>) {
    let mut rows = Vec::new();
    let mut actions = Vec::new();
    fn push_action(
        rows: &mut Vec<SettingData>,
        actions: &mut Vec<CustomInstallAction>,
        mut row: SettingData,
        action: CustomInstallAction,
    ) {
        row.index = actions.len() as i32;
        actions.push(action);
        rows.push(row);
    }

    rows.push(SettingData {
        label: "Room Names".to_owned(),
        heading: true,
        available: true,
        ..SettingData::blank()
    });

    push_action(
        &mut rows,
        &mut actions,
        SettingData {
            label: "Sort order".to_owned(),
            detail: "Order players by room name or IP address".to_owned(),
            glyph: Some(Glyph::Settings),
            control: "list",
            options: vec!["Room Name".to_owned(), "IP Address".to_owned()],
            option_index: match page.sort {
                RoomSort::Name => 0,
                RoomSort::Ip => 1,
            },
            available: true,
            ..SettingData::blank()
        },
        CustomInstallAction::ToggleSort,
    );

    let mut list: Vec<&PlayerSnapshot> = players.iter().filter(|p| p.reachable).collect();
    match page.sort {
        RoomSort::Name => list.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        }),
        RoomSort::Ip => list.sort_by_key(|p| p.id),
    }

    if list.is_empty() {
        rows.push(SettingData {
            label: "No reachable players".to_owned(),
            detail: "Wait for players to respond on the network, then refresh.".to_owned(),
            available: false,
            ..SettingData::blank()
        });
    } else {
        rows.push(SettingData {
            label: "Players (press Enter to rename)".to_owned(),
            heading: true,
            available: true,
            ..SettingData::blank()
        });
        for p in list {
            let role = p
                .sync
                .as_ref()
                .and_then(|s| s.channel_name.as_deref())
                .filter(|c| !c.is_empty())
                .map(|c| format!(" · {c}"))
                .unwrap_or_default();
            push_action(
                &mut rows,
                &mut actions,
                SettingData {
                    label: format!("{} ({})", p.name, p.id.host),
                    detail: format!("{}{role}", p.model),
                    glyph: Some(Glyph::Speaker),
                    control: "text",
                    value: p.name.clone(),
                    available: !p.upgrading,
                    ..SettingData::blank()
                },
                CustomInstallAction::Rename(p.id),
            );
        }
    }

    push_action(
        &mut rows,
        &mut actions,
        SettingData {
            label: "Refresh player list".to_owned(),
            detail: "Re-read room names from every player".to_owned(),
            glyph: Some(Glyph::Rescan),
            control: "button",
            value: "Refresh".to_owned(),
            available: true,
            ..SettingData::blank()
        },
        CustomInstallAction::Refresh,
    );

    ("Custom Installation · Room Names".to_owned(), rows, actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(ip: &str, name: &str) -> PlayerSnapshot {
        PlayerSnapshot {
            id: format!("{ip}:11000").parse().unwrap(),
            name: name.to_owned(),
            model: "NODE".to_owned(),
            reachable: true,
            upgrading: false,
            volume: 30,
            sync: None,
        }
    }

    #[test]
    fn sorts_by_name_and_by_ip() {
        let players = vec![snap("192.0.2.20", "Bedroom"), snap("192.0.2.5", "Kitchen")];
        let mut page = CustomInstallPage::default();
        let (_, _, actions_name) = build_custom_install_view(&page, &players);
        assert!(matches!(
            actions_name[1],
            CustomInstallAction::Rename(id) if id == players[0].id
        ));
        page.sort = RoomSort::Ip;
        let (_, _, actions_ip) = build_custom_install_view(&page, &players);
        assert!(matches!(
            actions_ip[1],
            CustomInstallAction::Rename(id) if id == players[1].id
        ));
    }
}
