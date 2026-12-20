// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::ValidationError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// System profile power state, identifying the currently applicable configuration mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProfileState {
    /// AC mains power ("power_ac")
    Ac,
    /// Battery power ("power_bat")
    Bat,
    /// Water cooler connected profile state ("power_wc")
    Wc,
    /// USB Type-C Power Delivery ("power_type_c")
    TypeC,
}

impl ProfileState {
    /// Canonical configuration wire string (e.g. "power_ac").
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "power_ac",
            Self::Bat => "power_bat",
            Self::Wc => "power_wc",
            Self::TypeC => "power_type_c",
        }
    }

    /// Short mode identifier (e.g. "ac", "type_c", "bat").
    pub const fn mode_name(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::Bat => "bat",
            Self::Wc => "wc",
            Self::TypeC => "type_c",
        }
    }

    /// Rank for automatic elevation hierarchy: AC (3) > Type-C (2) > Bat (1).
    pub const fn rank(self) -> u8 {
        match self {
            Self::Ac => 3,
            Self::TypeC => 2,
            Self::Bat => 1,
            Self::Wc => 0,
        }
    }
}

impl fmt::Display for ProfileState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProfileState {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "power_ac" | "ac" => Ok(Self::Ac),
            "power_bat" | "bat" => Ok(Self::Bat),
            "power_wc" | "wc" => Ok(Self::Wc),
            "power_type_c" | "type_c" => Ok(Self::TypeC),
            other => Err(ValidationError::InvalidProfileState(other.to_string())),
        }
    }
}

impl Serialize for ProfileState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProfileState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProfileStateVisitor;
        impl<'de> serde::de::Visitor<'de> for ProfileStateVisitor {
            type Value = ProfileState;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid profile state string")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse().map_err(E::custom)
            }
        }
        deserializer.deserialize_str(ProfileStateVisitor)
    }
}

/// Power modes applicable as physical supply or operational modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PowerMode {
    Ac,
    TypeC,
    Bat,
}

impl PowerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::TypeC => "type_c",
            Self::Bat => "bat",
        }
    }

    pub const fn rank(self) -> u8 {
        match self {
            Self::Ac => 3,
            Self::TypeC => 2,
            Self::Bat => 1,
        }
    }

    pub const fn to_profile_state(self) -> ProfileState {
        match self {
            Self::Ac => ProfileState::Ac,
            Self::TypeC => ProfileState::TypeC,
            Self::Bat => ProfileState::Bat,
        }
    }
}

impl fmt::Display for PowerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PowerMode {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ac" => Ok(Self::Ac),
            "type_c" => Ok(Self::TypeC),
            "bat" => Ok(Self::Bat),
            other => Err(ValidationError::InvalidPowerMode(other.to_string())),
        }
    }
}

impl Serialize for PowerMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PowerMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PowerModeVisitor;
        impl<'de> serde::de::Visitor<'de> for PowerModeVisitor {
            type Value = PowerMode;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid power mode string")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse().map_err(E::custom)
            }
        }
        deserializer.deserialize_str(PowerModeVisitor)
    }
}

/// Manual power mode override, allowing "auto" or a forced power mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ManualPowerMode {
    #[default]
    Auto,
    Ac,
    TypeC,
    Bat,
}

impl ManualPowerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ac => "ac",
            Self::TypeC => "type_c",
            Self::Bat => "bat",
        }
    }
}

impl fmt::Display for ManualPowerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ManualPowerMode {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "ac" => Ok(Self::Ac),
            "type_c" => Ok(Self::TypeC),
            "bat" => Ok(Self::Bat),
            other => Err(ValidationError::InvalidPowerMode(other.to_string())),
        }
    }
}

impl Serialize for ManualPowerMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ManualPowerMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ManualPowerModeVisitor;
        impl<'de> serde::de::Visitor<'de> for ManualPowerModeVisitor {
            type Value = ManualPowerMode;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid manual power mode string")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse().map_err(E::custom)
            }
        }
        deserializer.deserialize_str(ManualPowerModeVisitor)
    }
}

/// Registered application power mode request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPowerRequest {
    pub reason: String,
    pub mode: String,
}

/// Zero-allocation evaluation decision produced by `PowerPolicy::evaluate_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyStateDecision {
    pub source: ProfileState,
    pub effective: ProfileState,
    pub profile_state: ProfileState,
    pub manual_mode: ManualPowerMode,
    pub water_cooler_connected: bool,
    pub revision: u64,
}

/// Evaluation decision produced by `PowerPolicy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDecision {
    /// Physical supply detected (or source profile state)
    pub source: ProfileState,
    /// Effective operational power mode (AC, Type-C, or Bat)
    pub effective: ProfileState,
    /// Final selected profile state (may be WC if cooler connected and not overridden)
    pub profile_state: ProfileState,
    /// Status JSON payload matching D-Bus contract
    pub status: serde_json::Value,
}

/// Power policy manager maintaining manual overrides and ephemeral client requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerPolicy {
    manual_mode: ManualPowerMode,
    revision: u64,
    requests: BTreeMap<(String, String), AppPowerRequest>,
}

impl Default for PowerPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerPolicy {
    pub fn new() -> Self {
        Self {
            manual_mode: ManualPowerMode::Auto,
            revision: 0,
            requests: BTreeMap::new(),
        }
    }

    pub fn manual_mode(&self) -> ManualPowerMode {
        self.manual_mode
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn requests(&self) -> &BTreeMap<(String, String), AppPowerRequest> {
        &self.requests
    }

    /// Sets the manual power mode override ("auto", "ac", "type_c", "bat").
    /// Rejects invalid modes (e.g. "power_wc" or unknown strings).
    pub fn set_manual_mode(&mut self, mode_str: &str) -> bool {
        let parsed = match mode_str.parse::<ManualPowerMode>() {
            Ok(m) => m,
            Err(_) => return false,
        };

        if self.manual_mode != parsed {
            self.manual_mode = parsed;
            self.revision = self.revision.wrapping_add(1);
        }
        true
    }

    /// Registers or updates an application power mode request.
    ///
    /// Validates owner length 1..=256, name length 1..=128, reason length <= 512,
    /// and mode is either empty or one of {"ac", "type_c", "bat"}.
    /// Enforces max 256 total requests and max 32 requests per owner.
    pub fn register_request(&mut self, owner: &str, name: &str, reason: &str, mode: &str) -> bool {
        if owner.is_empty()
            || owner.len() > 256
            || name.is_empty()
            || name.len() > 128
            || reason.len() > 512
        {
            return false;
        }

        if !mode.is_empty() && mode != "ac" && mode != "type_c" && mode != "bat" {
            return false;
        }

        if let Some((_, existing)) = self
            .requests
            .iter_mut()
            .find(|((o, n), _)| o == owner && n == name)
        {
            if existing.reason != reason || existing.mode != mode {
                existing.reason.clear();
                existing.reason.push_str(reason);
                existing.mode.clear();
                existing.mode.push_str(mode);
                self.revision = self.revision.wrapping_add(1);
            }
            return true;
        }

        if self.requests.len() >= 256 {
            return false;
        }
        let owner_count = self.requests.keys().filter(|k| k.0 == owner).count();
        if owner_count >= 32 {
            return false;
        }

        self.requests.insert(
            (owner.to_string(), name.to_string()),
            AppPowerRequest {
                reason: reason.to_string(),
                mode: mode.to_string(),
            },
        );
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Unregisters an existing application request.
    pub fn unregister_request(&mut self, owner: &str, name: &str) -> bool {
        let before = self.requests.len();
        self.requests.retain(|k, _| !(k.0 == owner && k.1 == name));
        let removed = self.requests.len() != before;
        if removed {
            self.revision = self.revision.wrapping_add(1);
        }
        removed
    }

    /// Removes all requests belonging to the given owner (e.g. when D-Bus client disconnects).
    pub fn remove_owner(&mut self, owner: &str) {
        let before = self.requests.len();
        self.requests.retain(|k, _| k.0 != owner);
        if self.requests.len() != before {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Evaluates current effective power mode and profile state without allocating JSON payloads.
    pub fn evaluate_state(
        &self,
        source: ProfileState,
        water_cooler_connected: bool,
    ) -> PolicyStateDecision {
        let mut effective = match source {
            ProfileState::Wc => ProfileState::Ac,
            other => other,
        };

        let manual_overridden = self.manual_mode != ManualPowerMode::Auto;
        match self.manual_mode {
            ManualPowerMode::Ac => {
                effective = ProfileState::Ac;
            }
            ManualPowerMode::TypeC => {
                effective = ProfileState::TypeC;
            }
            ManualPowerMode::Bat => {
                effective = ProfileState::Bat;
            }
            ManualPowerMode::Auto => {
                if effective.rank() < PowerMode::Ac.rank() {
                    let mut minimum_rank = 0u8;
                    for req in self.requests.values() {
                        let rank = match req.mode.as_str() {
                            "ac" => PowerMode::Ac.rank(),
                            "type_c" => PowerMode::TypeC.rank(),
                            "bat" => PowerMode::Bat.rank(),
                            _ => 0,
                        };
                        if rank > minimum_rank {
                            minimum_rank = rank;
                            if minimum_rank >= PowerMode::Ac.rank() {
                                break;
                            }
                        }
                    }
                    if minimum_rank > effective.rank() {
                        effective = match minimum_rank {
                            3 => ProfileState::Ac,
                            2 => ProfileState::TypeC,
                            _ => ProfileState::Bat,
                        };
                    }
                }
            }
        }

        let profile_state =
            if !manual_overridden && water_cooler_connected && effective != ProfileState::Bat {
                ProfileState::Wc
            } else {
                effective
            };

        PolicyStateDecision {
            source,
            effective,
            profile_state,
            manual_mode: self.manual_mode,
            water_cooler_connected,
            revision: self.revision,
        }
    }

    /// Evaluates current effective power mode and profile state given physical supply and cooler connection.
    pub fn evaluate(&self, source: ProfileState, water_cooler_connected: bool) -> PolicyDecision {
        let state = self.evaluate_state(source, water_cooler_connected);
        let mut registered_apps = Vec::with_capacity(self.requests.len());

        for ((owner, name), req) in &self.requests {
            registered_apps.push(serde_json::json!({
                "owner": owner,
                "name": name,
                "reason": req.reason,
                "force_mode": req.mode,
            }));
        }

        let status = serde_json::json!({
            "real_power_source": state.source.mode_name(),
            "current_mode": state.effective.mode_name(),
            "manual_mode": state.manual_mode.as_str(),
            "profile_state": state.profile_state.as_str(),
            "water_cooler_connected": state.water_cooler_connected,
            "registered_apps": registered_apps,
            "revision": state.revision,
        });

        PolicyDecision {
            source: state.source,
            effective: state.effective,
            profile_state: state.profile_state,
            status,
        }
    }

    /// Evaluates current effective power mode and profile state with cross-user sensitive fields
    /// (`owner`, `name`, `reason`) redacted for public/broadcast D-Bus status surfaces.
    pub fn evaluate_redacted(
        &self,
        source: ProfileState,
        water_cooler_connected: bool,
    ) -> PolicyDecision {
        let state = self.evaluate_state(source, water_cooler_connected);
        let mut registered_apps = Vec::with_capacity(self.requests.len());

        for req in self.requests.values() {
            registered_apps.push(serde_json::json!({
                "owner": "redacted",
                "name": "redacted",
                "reason": "",
                "force_mode": req.mode,
            }));
        }

        let status = serde_json::json!({
            "real_power_source": state.source.mode_name(),
            "current_mode": state.effective.mode_name(),
            "manual_mode": state.manual_mode.as_str(),
            "profile_state": state.profile_state.as_str(),
            "water_cooler_connected": state.water_cooler_connected,
            "registered_apps": registered_apps,
            "revision": state.revision,
        });

        PolicyDecision {
            source: state.source,
            effective: state.effective,
            profile_state: state.profile_state,
            status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_mutations_increment_revision_and_app_elevation_preserves_wc() {
        let mut policy = PowerPolicy::new();
        assert_eq!(policy.revision(), 0);

        // Registering a new request increments revision.
        assert!(policy.register_request(":1.1", "game", "gaming", "type_c"));
        assert_eq!(policy.revision(), 1);

        // Identical re-registration does not mutate or bump revision.
        assert!(policy.register_request(":1.1", "game", "gaming", "type_c"));
        assert_eq!(policy.revision(), 1);

        // Updating reason/mode mutates and bumps revision.
        assert!(policy.register_request(":1.1", "game", "heavy", "ac"));
        assert_eq!(policy.revision(), 2);

        // App elevation in Auto mode elevates effective mode without suppressing ProfileState::Wc.
        let decision = policy.evaluate(ProfileState::Bat, true);
        assert_eq!(decision.effective, ProfileState::Ac);
        assert_eq!(decision.profile_state, ProfileState::Wc);

        // Manual override still suppresses ProfileState::Wc.
        assert!(policy.set_manual_mode("type_c"));
        assert_eq!(policy.revision(), 3);
        let manual_decision = policy.evaluate(ProfileState::Bat, true);
        assert_eq!(manual_decision.effective, ProfileState::TypeC);
        assert_eq!(manual_decision.profile_state, ProfileState::TypeC);

        // Unregistering existing request increments revision; missing does not.
        assert!(policy.unregister_request(":1.1", "game"));
        assert_eq!(policy.revision(), 4);
        assert!(!policy.unregister_request(":1.1", "game"));
        assert_eq!(policy.revision(), 4);

        // remove_owner increments only when at least one entry is removed.
        policy.remove_owner(":1.999");
        assert_eq!(policy.revision(), 4);
        assert!(policy.register_request(":1.2", "render", "video", "ac"));
        assert_eq!(policy.revision(), 5);
        policy.remove_owner(":1.2");
        assert_eq!(policy.revision(), 6);
    }
}
