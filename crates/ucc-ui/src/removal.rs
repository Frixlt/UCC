// SPDX-License-Identifier: GPL-3.0-or-later
//! Confirm a specific catalog entry. Keep the last successful removal for undo.
use crate::{
    ipc::{Call, Client, Reply},
    model::{array, Vm},
};
use serde_json::Value;
use ucc_i18n::Message::{Busy, Done, Protect};

#[derive(Clone, Debug, PartialEq)]
pub struct Removal {
    pub fan: bool,
    pub builtin: bool,
    pub id: String,
    pub name: String,
    entry: Value,
}

impl Removal {
    fn lookup(vm: &Vm, fan: bool, id: &str) -> Option<Self> {
        if id.is_empty() || !vm.online {
            return None;
        }
        let (entry, builtin) = if fan {
            if let Some(row) = array(vm.get("GetCustomFanProfilesJSON"))
                .iter()
                .find(|f| f["id"] == id)
            {
                (row, false)
            } else {
                (vm.visible_builtins().find(|f| f["id"] == id)?, true)
            }
        } else {
            let row = array(vm.get("GetProfilesJSON"))
                .iter()
                .find(|p| p["id"] == id)?;
            let custom = vm.get("GetCustomProfilesJSON").as_array()?;
            (row, !custom.iter().any(|p| p["id"] == id))
        };
        Some(Self {
            fan,
            builtin,
            id: id.into(),
            name: entry["name"].as_str()?.into(),
            entry: entry.clone(),
        })
    }

    pub fn method(&self, restore: bool) -> &'static str {
        match (self.fan, restore) {
            (true, false) => "DeleteCustomFanProfile",
            (false, false) => "DeleteCustomProfile",
            (true, true) => "SaveCustomFanProfile",
            (false, true) => "SaveCustomProfile",
        }
    }

    // Re-read on the IPC worker. Do not delete a revised entry or overwrite a reused ID.
    pub fn execute(&self, client: &mut impl Client, restore: bool) -> Reply {
        if self.builtin {
            return Err("builtin".into());
        }
        let read = if self.fan {
            "GetCustomFanProfilesJSON"
        } else {
            "GetCustomProfilesJSON"
        };
        let rows = Call::Read(read).checked(client)?;
        let current = rows
            .as_array()
            .ok_or(read)?
            .iter()
            .find(|p| p["id"] == self.id);
        if current != (!restore).then_some(&self.entry) {
            return Err(read.into());
        }
        let method = self.method(restore);
        let req = if !restore {
            Call::Text(
                method,
                if self.fan { "id" } else { "profileId" },
                self.id.clone(),
            )
        } else if self.fan {
            let payload = &self.entry["json"];
            let json = payload
                .as_str()
                .map_or_else(|| payload.to_string(), String::from);
            Call::SaveFan(self.id.clone(), self.name.clone(), json)
        } else {
            Call::Profile {
                method,
                json: self.entry.to_string(),
                keys: None,
            }
        };
        req.checked(client)
    }
}

impl Vm {
    pub fn ask_removal(&mut self, fan: bool, id: &str) -> Option<()> {
        let item = Removal::lookup(self, fan, id)?;
        let editing = if fan {
            self.draft.dirty.contains(&2)
                && self
                    .draft
                    .fans
                    .as_ref()
                    .is_some_and(|f| f.id == id || f.name == id || f.name == item.name)
        } else {
            self.draft.dirty.contains(&1)
        };
        if editing {
            self.message = Some(Protect);
            return None;
        }
        self.confirm_removal = Some(item);
        Some(())
    }

    pub fn remove_or_restore(&mut self, restore: bool, call: &mut Option<Call>) -> Option<()> {
        let item = if restore {
            self.undo_removal.as_ref()?
        } else {
            self.confirm_removal.as_ref()?
        };
        if !item.builtin && self.pending {
            self.message = Some(Busy);
            return None;
        }
        if !restore && Removal::lookup(self, item.fan, &item.id).as_ref() != Some(item) {
            self.confirm_removal = None;
            return None;
        }
        let item = if restore {
            self.undo_removal.clone()?
        } else {
            self.confirm_removal.take()?
        };
        if !item.builtin {
            *call = Some(Call::Catalog { item, restore });
            return Some(());
        }
        let hidden = if item.fan {
            &mut self.pref.hidden_builtin_fan_profiles
        } else {
            &mut self.pref.hidden_builtin_profiles
        };
        if restore {
            hidden.retain(|id| id != &item.id);
            self.undo_removal = None;
        } else {
            hidden.push(item.id.clone());
            self.after_removal(item);
        }
        self.message = Some(Done);
        Some(())
    }

    pub fn after_removal(&mut self, item: Removal) {
        if !item.fan
            && !self.draft.dirty.contains(&1)
            && self.draft.profile.as_ref().is_some_and(|p| p.id == item.id)
        {
            let next = array(self.get("GetProfilesJSON"))
                .iter()
                .filter(|p| {
                    p["id"] != item.id
                        && !self
                            .pref
                            .hidden_builtin_profiles
                            .iter()
                            .any(|id| p["id"] == *id)
                })
                .find_map(|p| serde_json::from_value(p.clone()).ok());
            if let Some(next) = next {
                self.draft.load_profile_with(
                    next,
                    self.data
                        .get("GetCustomKeyboardProfilesJSON")
                        .unwrap_or(&serde_json::Value::Null),
                );
            }
        }
        self.undo_removal = Some(item);
    }
}
