// SPDX-License-Identifier: GPL-3.0-or-later
//! M17-ready `PageRegistry` and `SlotModel` for declarative plugin slot extensions in `ucc-ui`.

use std::collections::BTreeMap;

pub const MAX_PLUGIN_SLOTS_PER_ANCHOR: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotAnchor {
    OverviewSummary,
    CoolingControls,
    PowerTelemetry,
    PeripheralsExtra,
    SettingsSection,
    DiagnosticsPanel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDescriptor {
    pub id: String,
    pub route_index: usize,
    pub builtin: bool,
    pub plugin_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotContribution {
    pub id: String,
    pub plugin_id: String,
    pub anchor: SlotAnchor,
    pub title: String,
    pub priority: i32,
}

#[derive(Debug, Clone, Default)]
pub struct PageRegistry {
    pages: Vec<PageDescriptor>,
    slots: BTreeMap<SlotAnchor, Vec<SlotContribution>>,
    next_route_index: usize,
}

impl PageRegistry {
    pub fn builtin() -> Self {
        // Must stay aligned 1:1 with `settings::HUBS` (indices 0..=9).
        let builtin_ids = [
            "overview",
            "profiles",
            "cooling",
            "power",
            "peripherals",
            "extensions",
            "settings",
            "utility",
            "messages",
            "dgpu",
        ];
        let next_route_index = builtin_ids.len();
        let pages = builtin_ids
            .iter()
            .enumerate()
            .map(|(route_index, id)| PageDescriptor {
                id: (*id).to_string(),
                route_index,
                builtin: true,
                plugin_id: None,
            })
            .collect();
        Self {
            pages,
            slots: BTreeMap::new(),
            next_route_index,
        }
    }

    pub fn pages(&self) -> &[PageDescriptor] {
        &self.pages
    }

    pub fn register_plugin_page(
        &mut self,
        id: impl Into<String>,
        plugin_id: impl Into<String>,
    ) -> Result<usize, String> {
        let id = id.into();
        let plugin_id = plugin_id.into();
        if id.is_empty() || plugin_id.is_empty() {
            return Err("page id and plugin_id must be non-empty".to_string());
        }
        if self.pages.iter().any(|p| p.id == id) {
            return Err(format!("duplicate page id `{id}`"));
        }
        let route_index = self.next_route_index;
        self.next_route_index += 1;
        self.pages.push(PageDescriptor {
            id,
            route_index,
            builtin: false,
            plugin_id: Some(plugin_id),
        });
        Ok(route_index)
    }

    pub fn register_slot(&mut self, contrib: SlotContribution) -> Result<(), String> {
        if contrib.id.is_empty() || contrib.plugin_id.is_empty() {
            return Err("slot id and plugin_id must be non-empty".to_string());
        }
        let bucket = self.slots.entry(contrib.anchor).or_default();
        if bucket.len() >= MAX_PLUGIN_SLOTS_PER_ANCHOR {
            return Err(format!(
                "slot anchor {:?} reached max capacity ({MAX_PLUGIN_SLOTS_PER_ANCHOR})",
                contrib.anchor
            ));
        }
        if bucket.iter().any(|s| s.id == contrib.id) {
            return Err(format!("duplicate slot contribution id `{}`", contrib.id));
        }
        bucket.push(contrib);
        bucket.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        Ok(())
    }

    pub fn slots_for(&self, anchor: SlotAnchor) -> &[SlotContribution] {
        self.slots.get(&anchor).map_or(&[], Vec::as_slice)
    }

    pub fn unregister_plugin(&mut self, plugin_id: &str) {
        self.pages
            .retain(|p| p.builtin || p.plugin_id.as_deref() != Some(plugin_id));
        for bucket in self.slots.values_mut() {
            bucket.retain(|s| s.plugin_id != plugin_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_and_slot_ordering_work() {
        let mut reg = PageRegistry::builtin();
        assert_eq!(reg.pages().len(), crate::settings::HUBS.len());
        assert_eq!(reg.pages()[4].id, "peripherals");
        assert_eq!(reg.pages()[5].id, "extensions");
        assert_eq!(reg.pages()[8].id, "messages");
        assert_eq!(reg.pages()[9].id, "dgpu");
        assert!(reg.register_plugin_page("overview", "acme.p1").is_err());
        let idx_a = reg
            .register_plugin_page("plugin.thermal", "acme.p1")
            .expect("register page a");
        assert_eq!(idx_a, 10);
        let idx_b = reg
            .register_plugin_page("plugin.extra", "acme.p2")
            .expect("register page b");
        assert_eq!(idx_b, 11);

        reg.register_slot(SlotContribution {
            id: "s2".into(),
            plugin_id: "acme.p1".into(),
            anchor: SlotAnchor::CoolingControls,
            title: "PID Gain".into(),
            priority: 20,
        })
        .expect("slot s2");
        reg.register_slot(SlotContribution {
            id: "s1".into(),
            plugin_id: "acme.p1".into(),
            anchor: SlotAnchor::CoolingControls,
            title: "Sensor".into(),
            priority: 10,
        })
        .expect("slot s1");
        let slots = reg.slots_for(SlotAnchor::CoolingControls);
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].id, "s1");

        reg.unregister_plugin("acme.p1");
        assert_eq!(reg.pages().len(), 11);
        assert!(reg.slots_for(SlotAnchor::CoolingControls).is_empty());
        let idx_c = reg
            .register_plugin_page("plugin.new", "acme.p3")
            .expect("register page c");
        assert_eq!(idx_c, 12);
    }
}
