// SPDX-License-Identifier: GPL-3.0-or-later
use super::list;
use crate::{
    model::Vm,
    settings::{HOME_BATTERY, HOME_CHART, HOME_COOLING, HOME_CPU, HOME_GPU, HOME_LEASES},
};
use slint::Model;
use ucc_i18n::Message::*;
use ucc_ui::{HomeCell, HomeModuleData, HomeRow, Shell};

fn columns(id: u8) -> u8 {
    match id {
        HOME_CPU | HOME_GPU | HOME_BATTERY => 3,
        HOME_CHART | HOME_COOLING => 2,
        _ => 1,
    }
}

fn row(items: &[HomeModuleData]) -> HomeRow {
    // At default sizes leave extra room for GPU model names and the graph.
    let weight = |m: &HomeModuleData| {
        if items.iter().all(|i| i.size == 1) {
            match m.id as u8 {
                HOME_CPU => 34,
                HOME_GPU => 39,
                HOME_BATTERY => 27,
                HOME_CHART => 55,
                HOME_COOLING => 45,
                _ => 1,
            }
        } else {
            m.size
        }
    };
    let total = items.iter().map(weight).sum::<i32>().max(1) as f32;
    HomeRow {
        cells: list(
            items
                .iter()
                .map(|m| HomeCell {
                    id: m.id,
                    fraction: weight(m) as f32 / total,
                })
                .collect(),
        ),
    }
}

fn layout(modules: &[HomeModuleData]) -> Vec<HomeRow> {
    let mut rows = vec![];
    let mut visible: &[HomeModuleData] = &modules
        .iter()
        .filter(|m| m.visible)
        .cloned()
        .collect::<Vec<_>>();
    while let Some(first) = visible.first() {
        let mut used = 0;
        let n = visible
            .iter()
            .take_while(|m| {
                used += m.size;
                m.columns == first.columns && used <= first.columns
            })
            .count()
            .max(1);
        rows.push(row(&visible[..n]));
        visible = &visible[n..];
    }
    rows
}

pub(super) fn update(ui: &Shell, v: &Vm) {
    let modules: Vec<_> = v
        .pref
        .home_order
        .iter()
        .filter_map(|&id| {
            let title = match id {
                0 => v.t(ModuleHero),
                HOME_CPU => "CPU",
                HOME_GPU => "dGPU / iGPU",
                HOME_BATTERY => v.t(Battery),
                HOME_CHART => v.t(Thermals),
                HOME_COOLING => v.t(Cooling),
                3 => v.t(ChargeLimit),
                4 => v.t(FanBoost),
                5 => v.t(Lighting),
                6 => v.t(Screenshot),
                HOME_LEASES => v.t(Leases),
                11 => v.t(PinnedWord),
                12 => v.t(QuickRules),
                13 => v.t(DeviceBatteries),
                14 => "RAPL PID",
                _ => return None,
            };
            let cols = columns(id);
            Some(HomeModuleData {
                title: title.into(),
                id: i32::from(id),
                visible: *v.pref.home_modules.get(id as usize)?,
                size: i32::from(v.pref.home_sizes[id as usize].clamp(1, cols)),
                columns: i32::from(cols),
            })
        })
        .collect();
    if !ui.get_home_modules().iter().eq(modules.iter().cloned()) {
        ui.set_home_rows(list(layout(&modules)));
        ui.set_home_modules(list(modules));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn cards_wrap_and_fill_rows_without_empty_slots() {
        let mut tiles =
            [HOME_CPU, HOME_GPU, HOME_BATTERY, HOME_CHART, HOME_COOLING].map(|id| HomeModuleData {
                id: i32::from(id),
                visible: true,
                size: 1,
                columns: i32::from(columns(id)),
                ..Default::default()
            });
        assert_eq!(layout(&tiles).len(), 2);
        tiles[1].size = 2;
        tiles[3].size = 2;
        let rows = layout(&tiles);
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert!((row.cells.iter().map(|c| c.fraction).sum::<f32>() - 1.).abs() < 0.0001);
        }
        tiles[2].visible = false;
        assert_eq!(layout(&tiles).len(), 3);
        for card in &mut tiles {
            card.visible = false;
        }
        assert!(layout(&tiles).is_empty());
    }
}
