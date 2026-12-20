// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{ipc::Route, model::*, settings::HUBS};
use serde_json::Value;
use ucc_i18n::Message::{self as M, *};

pub fn valid_route(r: Route) -> bool {
    TABS.get(r.0).is_some_and(|tabs| r.1 < tabs.len().max(1)) || r == Route(1, 3)
}

pub(super) const TABS: [&[M]; HUBS.len()] = [
    &[Summary, Monitor],
    &[ProfilesTab, Cores, AutoProfile],
    &[Fans, Curves, Cooler],
    &[PowerTab, DevicesTab],
    &[Keyboard, Bar, Logo],
    &[Plugins, Input, Automation],
    &[General, Appearance, Experimental],
    &[Health, About],
    &[],
    &[],
];

pub fn results(v: &Vm) -> Vec<(Route, M)> {
    let query = v
        .search
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let mut out = vec![];
    for (hub, keys) in TABS.iter().enumerate() {
        let mut targets = vec![(0, HUBS[hub])];
        targets.extend(keys.iter().copied().enumerate());
        match hub {
            6 => targets.extend([
                (0, Lang),
                (0, Shortcut),
                (1, Navigation),
                (1, Start),
                (1, Theme),
                (1, Window),
                (1, Sidebar),
                (1, Motion),
            ]),
            1 => targets.extend([
                (0, Screenshot),
                (0, KeysLevel),
                (0, Ranges),
                (0, CompareProfiles),
            ]),
            4 => targets.extend([(0, LightingProfiles), (0, Effect)]),
            2 => targets.push((2, Pump)),
            3 => targets.extend([(0, ChargeFrom), (0, ChargeTo)]),
            9 => targets.extend([(0, NvidiaProcesses), (0, GpuLimits), (0, DisplayMux)]),
            _ => {}
        }
        for (tab, m) in targets {
            let group_ok = match v.search_group {
                1 => matches!(hub, 6 | 3 | 9),
                2 => hub == 1,
                3 => hub == 2,
                4 => hub == 5,
                _ => true,
            };
            if group_ok
                && ((query.is_empty() && m == HUBS[hub])
                    || (!query.is_empty()
                        && [ucc_i18n::Language::En, ucc_i18n::Language::Ru]
                            .iter()
                            .any(|lang| lang.text(m).to_lowercase().contains(&query))))
            {
                out.push((Route(hub, tab), m))
            }
        }
    }
    if matches!(v.search_group, 0 | 2 | 4)
        && "rapl pid".contains(&query)
        && (!query.is_empty() || v.search_group == 4)
    {
        out.push((Route(1, 3), Experimental))
    }
    out
}

pub fn device_order(v: &Value) -> usize {
    let text = format!("{} {}", v["name"], v["type"]).to_lowercase();
    ["nvidia", "wi-fi", "audio", "usb"]
        .iter()
        .position(|k| text.contains(k) || (*k == "wi-fi" && text.contains("wifi")))
        .unwrap_or(4)
}
