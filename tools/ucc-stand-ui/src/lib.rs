// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-stand-ui`: Interactive TUI & CPU-only Graphical UI for the UCC Simulation Stand
//! (`STAND.TUI`, `STAND.GUI`, `G-GUI`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

pub mod gui;
pub mod session;
pub mod tui;

pub use gui::{build_gui_frame_model, render_gui_html, GuiFrameModel};
pub use session::{InspectorView, StandSession, StandUiError, TimelineFrame};
pub use tui::{apply_tui_action, parse_tui_command, render_tui_frame, TuiAction};

#[cfg(test)]
mod tests {
    use super::*;
    use ucc_sim_runtime::{AdversarialProfile, FaultKind, FaultPoint};

    #[test]
    fn replay_seek_and_time_travel_branching_are_bit_exact() {
        let mut session = StandSession::new(0xC0DE_1234, "phase3-stand-ui-smoke");
        session.run_steps(6).unwrap();
        let sha_at_3 = session.seek_to_step(3).unwrap().snapshot_sha256.clone();

        // Fork a branch at step 3, inject a fault + adversarial profile, and step forward.
        session.create_branch("fault-exp").unwrap();
        session.inject_fault(
            Some("fan_mode".to_string()),
            FaultPoint::AfterStartBeforeEffect,
            FaultKind::Timeout,
            Some(1),
        );
        session.apply_adversarial_profile(AdversarialProfile::WorstCaseAmbient {
            ambient_temp_c: 42.0,
        });
        session.run_steps(3).unwrap();
        assert_eq!(session.inspector_view().active_branch, "fault-exp");
        assert_eq!(session.inspector_view().current_step, 6);

        // Switch back to main and verify step 3 SHA is bit-exact.
        session.switch_branch("main").unwrap();
        let restored = session.seek_to_step(3).unwrap();
        assert_eq!(restored.snapshot_sha256, sha_at_3);
    }

    #[test]
    fn tui_and_gui_renderers_produce_valid_outputs() {
        let mut session = StandSession::new(42, "ui-render-check");
        assert!(apply_tui_action(&mut session, parse_tui_command("n").unwrap()).unwrap());
        assert!(apply_tui_action(&mut session, parse_tui_command("n").unwrap()).unwrap());
        assert!(apply_tui_action(&mut session, parse_tui_command("seek 1").unwrap()).unwrap());
        assert_eq!(session.current_step(), 1);

        let tui_out = render_tui_frame(&session, 80);
        assert!(tui_out.contains("UCC Simulation Stand TUI"));
        assert!(tui_out.contains("Step: 1/2"));

        let html = render_gui_html(&session);
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("<polyline"));
        assert!(html.contains("ui-render-check"));

        let model = build_gui_frame_model(&session);
        assert_eq!(model.cpu_temp_series.len(), 3);
        assert!(!apply_tui_action(&mut session, parse_tui_command("q").unwrap()).unwrap());
    }
}
