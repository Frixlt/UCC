// SPDX-License-Identifier: GPL-3.0-or-later
use super::{decode, Call, Client, Reply};

#[derive(Default)]
pub struct Live;

impl Live {
    pub fn fallback(&self) -> Option<bool> {
        use windows::System::Power::{PowerManager, PowerSupplyStatus};
        Some(PowerManager::PowerSupplyStatus().ok()? != PowerSupplyStatus::Adequate)
    }
}

impl Client for Live {
    fn backup_power(&self) -> Option<bool> {
        self.fallback()
    }

    fn call(&mut self, q: &Call) -> Reply {
        if crate::ipc::is_read_only_preview() && q.is_mutating() {
            return Err("Read-only preview mode: mutating action blocked".into());
        }
        use ucc_dbus::*;
        if matches!(q, Call::Session(_) | Call::Terminate(..)) {
            return Err("Linux".into());
        }
        let mut pipe =
            Win32NamedPipeClient::connect(WINDOWS_NAMED_PIPE_PATH).map_err(|e| e.to_string())?;
        let reply = pipe
            .call_with_timeout(
                &IpcRequest {
                    id: 1,
                    method: q.name().into(),
                    params: q.params(),
                },
                35000,
            )
            .map_err(|e| e.to_string())?;
        if !reply.ok || reply.id != 1 {
            return Err(reply.error.unwrap_or_default());
        }
        let v = reply.result.unwrap_or_default();
        if matches!(q, Call::History(_)) {
            return decode(&serde_json::from_value::<Vec<u8>>(v).map_err(|e| e.to_string())?);
        }
        Ok(v)
    }
}
