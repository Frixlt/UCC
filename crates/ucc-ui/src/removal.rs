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
    pub keyboard: bool,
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
            keyboard: false,
            builtin,
            id: id.into(),
            name: entry["name"].as_str()?.into(),
            entry: entry.clone(),
        })
    }

    fn keyboard(v: &Vm, id: &str) -> Option<Self> {
        if let Some(idx) = id
            .strip_prefix("preset:")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&i| i < crate::effects::PRESETS.len())
        {
            if v.pref
                .hidden_builtin_lighting_presets
                .iter()
                .any(|h| h == id)
            {
                return None;
            }
            return Some(Self {
                fan: false,
                keyboard: true,
                builtin: true,
                id: id.into(),
                name: crate::effects::theme_title(idx, v.pref.english).into(),
                entry: Value::Null,
            });
        }
        let row = crate::keyboard::saved(v).find(|r| r["id"] == id)?;
        let item = Self {
            fan: false,
            keyboard: true,
            builtin: false,
            id: id.into(),
            name: row["name"].as_str()?.into(),
            entry: row.clone(),
        };
        let draft = v
            .draft
            .profile
            .as_ref()
            .map(crate::keyboard::linked)
            .unwrap_or_default();
        (v.online
            && !id.is_empty()
            && !item.refers(draft)
            && !item.used(v.get("GetProfilesJSON"))
            && !item.used(&serde_json::json!([v.get("GetActiveProfileJSON")])))
        .then_some(item)
    }
    fn refers(&self, s: &str) -> bool {
        !s.is_empty() && (s == self.id || s.eq_ignore_ascii_case(&self.name))
    }
    fn used(&self, rows: &Value) -> bool {
        rows.as_array().is_none_or(|profiles| {
            profiles.iter().any(|p| {
                [
                    &p["selectedKeyboardProfile"],
                    &p["keyboard"]["keyboardProfileId"],
                ]
                .iter()
                .any(|val| val.as_str().is_some_and(|s| self.refers(s)))
            })
        })
    }
    pub fn method(&self, restore: bool) -> &'static str {
        if self.keyboard {
            return if restore {
                "SaveCustomKeyboardProfile"
            } else {
                "DeleteCustomKeyboardProfile"
            };
        }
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
        let read = if self.keyboard {
            "GetCustomKeyboardProfilesJSON"
        } else if self.fan {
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
        if self.keyboard
            && !restore
            && (self.used(&Call::Read("GetProfilesJSON").checked(client)?)
                || self.used(&serde_json::json!([
                    Call::Read("GetActiveProfileJSON").checked(client)?
                ])))
        {
            return Err("Keyboard profile in use".into());
        }
        let method = self.method(restore);
        let req = if !restore {
            Call::Text(
                method,
                if self.fan || self.keyboard {
                    "id"
                } else {
                    "profileId"
                },
                self.id.clone(),
            )
        } else if self.keyboard {
            Call::SaveKeys(
                self.id.clone(),
                self.name.clone(),
                self.entry["json"].to_string(),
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
    pub fn ask_keyboard_removal(&mut self, id: &str) -> Option<()> {
        self.confirm_removal = Removal::keyboard(self, id);
        if self.confirm_removal.is_none() {
            self.message = Some(ucc_i18n::Message::LightInUse);
        }
        Some(())
    }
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
        if !restore
            && (if item.keyboard {
                Removal::keyboard(self, &item.id)
            } else {
                Removal::lookup(self, item.fan, &item.id)
            })
            .as_ref()
                != Some(item)
        {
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
        let hidden = if item.keyboard {
            &mut self.pref.hidden_builtin_lighting_presets
        } else if item.fan {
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
        if item.keyboard && self.draft.key_id == item.id {
            self.draft.key_id.clear();
        }
        if !item.fan
            && !item.keyboard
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
                self.draft.load_profile(next);
            }
        }
        self.undo_removal = Some(item);
    }
}
