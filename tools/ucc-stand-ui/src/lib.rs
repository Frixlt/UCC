// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-stand-ui`: Interactive TUI & CPU-only Graphical UI for the UCC Simulation Stand
//! (`STAND.TUI`, `STAND.GUI`, `G-GUI`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

pub mod gui;
pub mod server;
pub mod session;
pub mod tui;

pub use gui::{build_gui_frame_model, render_gui_html, GuiFrameModel};
pub use server::{
    GuiActionRequest, InteractiveGuiController, InteractiveGuiServer, InteractiveGuiState,
    StandFixturePreset, INTERACTIVE_GUI_HTML,
};
pub use session::{
    InspectorView, OperationStatus, PlaybackClock, PlaybackControl, PlaybackPhase, PlaybackSignal,
    StandSession, StandUiError, TimelineFrame, DEFAULT_MAX_BRANCHES, DEFAULT_MAX_FRAMES_PER_BRANCH,
};
pub use tui::{
    apply_tui_action, parse_tui_command, render_tui_frame, run_interactive_tui,
    run_interactive_tui_with_clock, sanitize_terminal_text, TuiAction, TuiRunSummary,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use ucc_sim_runtime::{
        AdversarialProfile, FaultKind, FaultPoint, ProfileTxStep, ResourceKey, ResourceValue,
        Verdict, PLANT_SNAPSHOT_RESOURCE_KEY,
    };

    #[test]
    fn replay_seek_and_time_travel_branching_are_bit_exact() {
        let mut session = StandSession::new(0xC0DE_1234, "phase3-stand-ui-smoke");
        session.run_steps(6).unwrap();
        let sha_at_3 = session.seek_to_step(3).unwrap().snapshot_sha256.clone();

        // Fork a branch at step 3, inject a fault + adversarial profile, and step forward.
        session.create_branch("fault-exp").unwrap();
        let rule_id = session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::AfterStartBeforeEffect,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        assert_eq!(rule_id, 0);
        assert_eq!(session.inspector_view().pending_faults, 1);

        session
            .apply_adversarial_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 42.0,
            })
            .unwrap();
        assert_eq!(
            session.inspector_view().active_profiles,
            vec!["worst_case_ambient".to_string()]
        );

        session.run_steps(3).unwrap();
        let view = session.inspector_view();
        assert_eq!(view.active_branch, "fault-exp");
        assert_eq!(view.current_step, 6);
        assert_eq!(view.fired_faults, 1);
        assert_eq!(view.pending_faults, 0);

        // Switch back to main and verify step 3 SHA is bit-exact and unaffected by child mutations.
        session.switch_branch("main").unwrap();
        let restored = session.seek_to_step(3).unwrap();
        assert_eq!(restored.snapshot_sha256, sha_at_3);
        assert!(session.inspector_view().active_profiles.is_empty());
        assert_eq!(session.inspector_view().pending_faults, 0);
        assert_eq!(session.inspector_view().fired_faults, 0);
    }

    #[test]
    fn fault_firing_removal_clearing_and_explicit_profile_tx() {
        let mut session = StandSession::new(7, "fault-lifecycle");
        let r1 = session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::AfterStartBeforeEffect,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        let r2 = session
            .inject_fault(
                Some("pwup".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(2),
            )
            .unwrap();
        assert_eq!(session.inspector_view().pending_faults, 2);
        assert_eq!(session.inspector_view().pending_fault_rules.len(), 2);

        // Remove r2 before it fires.
        session.remove_fault(r2).unwrap();
        assert_eq!(session.inspector_view().pending_faults, 1);
        assert_eq!(
            session.remove_fault(r2),
            Err(StandUiError::UnknownFaultId(r2))
        );

        // Explicit execute_profile_tx triggers r1 immediately and captures into current frame.
        let report = session
            .execute_profile_tx(&[ProfileTxStep {
                resource: ResourceKey::FanMode,
                target_value: ResourceValue::Text("manual".to_owned()),
            }])
            .unwrap();
        assert_ne!(report.entries.len(), 0);
        assert_eq!(session.inspector_view().fired_faults, 1);
        assert_eq!(session.inspector_view().pending_faults, 0);

        // Inject another rule and clear all faults.
        let r3 = session
            .inject_fault(None, FaultPoint::BeforeStart, FaultKind::Timeout, None)
            .unwrap();
        assert_ne!(r3, r1);
        assert_eq!(session.inspector_view().pending_faults, 1);
        session.clear_faults();
        assert_eq!(session.inspector_view().pending_faults, 0);
        assert!(session.inspector_view().pending_fault_rules.is_empty());
        // Historical fired count is preserved.
        assert_eq!(session.inspector_view().fired_faults, 1);
    }

    #[test]
    fn mutations_while_rewound_truncate_future_and_persist_across_seek_and_switch() {
        let mut session = StandSession::new(99, "rewind-persist");
        session.run_steps(5).unwrap();
        assert_eq!(session.active_frames().len(), 6);

        // Fork a clean control branch at step 5.
        session.create_branch("control").unwrap();
        session.switch_branch("main").unwrap();

        // Rewind main to step 2 and apply FanStuckZero + fault.
        session.seek_to_step(2).unwrap();
        session
            .apply_adversarial_profile(AdversarialProfile::FanStuckZero)
            .unwrap();
        // Future frames 3..=5 must be truncated.
        assert_eq!(session.active_frames().len(), 3);
        assert_eq!(session.inspector_view().fan_duty_pct, 0.0);
        assert_eq!(
            session.inspector_view().active_profiles,
            vec!["fan_stuck_zero".to_string()]
        );

        let sha_after_mutation = session.inspector_view().snapshot_sha256;
        // Switch away to control and back to main; mutation must persist!
        session.switch_branch("control").unwrap();
        assert!(session.inspector_view().active_profiles.is_empty());
        assert_eq!(session.inspector_view().fan_duty_pct, 30.0);

        session.switch_branch("main").unwrap();
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.inspector_view().snapshot_sha256, sha_after_mutation);
        assert_eq!(session.inspector_view().fan_duty_pct, 0.0);
        assert_eq!(
            session.inspector_view().active_profiles,
            vec!["fan_stuck_zero".to_string()]
        );

        // Step forward and verify seeking back to step 2 preserves the mutation,
        // and reset_profiles restores nominal fan duty.
        session.step_forward().unwrap();
        session.seek_to_step(2).unwrap();
        assert_eq!(session.inspector_view().fan_duty_pct, 0.0);
        session.reset_profiles();
        assert_eq!(session.active_frames().len(), 3);
        assert!(session.inspector_view().active_profiles.is_empty());
        assert_eq!(session.inspector_view().fan_duty_pct, 30.0);
    }

    #[test]
    fn inspector_view_matches_world_snapshot_and_oracle_audit_parity() {
        let mut session = StandSession::new(123, "parity-check");
        // Drive extreme thermal load with FanStuckZero to trigger OracleAudit Violation.
        session
            .apply_adversarial_profile(AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 220.0,
                gpu_power_w: 150.0,
            })
            .unwrap();
        session
            .apply_adversarial_profile(AdversarialProfile::FanStuckZero)
            .unwrap();
        session.run_steps(40).unwrap();

        let view = session.inspector_view();
        let rt = session.runtime();
        let snap = rt.snapshot();

        assert_eq!(view.snapshot_sha256, snap.digest_sha256_hex());
        assert_eq!(view.cpu_temp_c, rt.plant.cpu_temp_c);
        assert_eq!(view.cpu_temp_c, rt.ports.hardware.cpu_temp_c);
        assert_eq!(view.cpu_temp_c, snap.hardware_state.cpu_temp_c);
        assert_eq!(view.gpu_temp_c, rt.plant.gpu_temp_c);
        assert_eq!(view.heatsink_temp_c, rt.plant.heatsink_temp_c);
        assert_eq!(
            view.fan_duty_pct,
            f64::from(rt.plant.effective_fan_duty_pct())
        );
        assert_eq!(view.fan_duty_pct, 0.0);
        assert_eq!(view.verdict, rt.oracle.verdict);
        assert_eq!(view.verdict, snap.oracle_state.verdict);
        assert!(
            matches!(view.verdict, Verdict::Violation { .. }),
            "expected thermal ceiling violation, got {:?}",
            view.verdict
        );
    }

    #[test]
    fn error_variants_validation_and_caps() {
        let mut session = StandSession::new(5, "validation").with_limits(4, 2);

        // Invalid branch names.
        assert!(matches!(
            session.create_branch(""),
            Err(StandUiError::InvalidBranchName(_))
        ));
        assert!(matches!(
            session.create_branch("bad name"),
            Err(StandUiError::InvalidBranchName(_))
        ));
        assert!(matches!(
            session.create_branch("bad\nname"),
            Err(StandUiError::InvalidBranchName(_))
        ));
        for bidi_name in [
            "bad\u{061C}name",
            "bad\u{200E}name",
            "bad\u{200F}name",
            "bad\u{202E}name",
            "bad\u{2066}name",
            "bad\u{2069}name",
        ] {
            assert!(
                matches!(
                    session.create_branch(bidi_name),
                    Err(StandUiError::InvalidBranchName(_))
                ),
                "expected InvalidBranchName for BiDi name"
            );
        }
        assert!(matches!(
            session.create_branch("a".repeat(129)),
            Err(StandUiError::InvalidBranchName(_))
        ));

        // Duplicate branch and branch cap.
        assert_eq!(
            session.create_branch("main"),
            Err(StandUiError::BranchAlreadyExists("main".to_string()))
        );
        session.create_branch("b1").unwrap();
        // Arc sharing check: step 0 frame is shared O(1) before mutation.
        let b1_frame0 = Arc::clone(&session.active_frames()[0]);
        session.switch_branch("main").unwrap();
        assert!(Arc::ptr_eq(&b1_frame0, &session.active_frames()[0]));

        assert_eq!(
            session.create_branch("b2"),
            Err(StandUiError::BranchLimitExceeded { max_branches: 2 })
        );

        // Unknown branch.
        assert_eq!(
            session.switch_branch("missing").unwrap_err(),
            StandUiError::UnknownBranch("missing".to_string())
        );

        // Step out of range.
        assert_eq!(
            session.seek_to_step(99).unwrap_err(),
            StandUiError::StepOutOfRange {
                step: 99,
                max_step: 0
            }
        );

        // Frame cap (max 4 frames = initial + 3 steps).
        session.run_steps(3).unwrap();
        assert_eq!(
            session.step_forward().unwrap_err(),
            StandUiError::FrameLimitExceeded {
                branch: "main".to_string(),
                max_frames: 4,
            }
        );

        // SimulationFailed propagation (extreme dt triggers solver non-convergence).
        let mut diverge_session = StandSession::new(5, "solver-diverge").with_step_dt_ns(u64::MAX);
        assert!(matches!(
            diverge_session.step_forward().unwrap_err(),
            StandUiError::SimulationFailed(_)
        ));

        // Clock overflow via checked_add.
        let mut overflow_session = StandSession::new(5, "clock-overflow");
        overflow_session.step_forward().unwrap();
        overflow_session.set_step_dt_ns(u64::MAX);
        assert_eq!(
            overflow_session.step_forward().unwrap_err(),
            StandUiError::ClockOverflow
        );

        // Invalid AdversarialProfile params (NaN, infinity, negative powers, resistance < 1.0).
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: f64::NAN,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: f64::INFINITY,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::DustCloggedHeatsink {
                resistance_multiplier: 0.5,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::DustCloggedHeatsink {
                resistance_multiplier: f64::NAN,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::SuddenLoadStep {
                cpu_power_w: -10.0,
                gpu_power_w: 20.0,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));
        assert!(matches!(
            session.apply_adversarial_profile(AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 20.0,
                gpu_power_w: f64::NEG_INFINITY,
            }),
            Err(StandUiError::InvalidProfileParameter(_))
        ));

        // Invalid fault rules & unknown fault ID.
        assert!(matches!(
            session.inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(0),
            ),
            Err(StandUiError::InvalidFaultRule(_))
        ));
        assert!(matches!(
            session.inject_fault(
                Some("   ".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            ),
            Err(StandUiError::InvalidFaultRule(_))
        ));
        assert!(matches!(
            session.inject_fault(
                Some("fan mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            ),
            Err(StandUiError::InvalidFaultRule(_))
        ));
        assert_eq!(
            session.remove_fault(999),
            Err(StandUiError::UnknownFaultId(999))
        );
    }

    #[test]
    fn gui_html_escapes_xss_and_guards_nan_svg_polylines() {
        let mut session = StandSession::new(42, "<script>alert('xss')</script>&\"test\"");
        session.run_steps(2).unwrap();
        let html = render_gui_html(&session);
        assert!(!html.contains("<script>"));
        assert!(html
            .contains("&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;&amp;&quot;test&quot;"));
        assert!(html.contains("awake=<code>"));
        assert!(html.contains("boot=<code>"));
        assert!(html.contains("Profiles: nominal"));

        // Direct unit checks on escape_html and svg_polyline edge cases.
        assert_eq!(
            gui::escape_html("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&#x27;f"
        );
        assert_eq!(
            gui::escape_html("ok\u{202E}spoof\u{2066}bid\u{2069}\u{061C}"),
            "okspoofbid"
        );
        assert_eq!(gui::svg_polyline(&[(0.0, 10.0)], 0.0, 100.0, 100.0), "");
        assert_eq!(gui::svg_polyline(&[(0.0, 10.0)], -5.0, 100.0, 100.0), "");
        assert_eq!(
            gui::svg_polyline(&[(0.0, 10.0)], f64::NAN, 100.0, 100.0),
            ""
        );
        let poly = gui::svg_polyline(
            &[
                (0.0, 50.0),
                (f64::NAN, 60.0),
                (1.0, f64::INFINITY),
                (2.0, 100.0),
            ],
            100.0,
            200.0,
            100.0,
        );
        assert!(!poly.contains("NaN"));
        assert!(!poly.contains("inf"));
        assert_eq!(poly, "0.0,50.0 200.0,0.0");
    }

    #[test]
    fn tui_sanitizes_ansi_bidi_clamps_width_and_parses_commands() {
        // ANSI CSI, OSC, raw control chars, and BiDi overrides are stripped.
        let dirty = "\x1b[31mRED\x1b[0m\x1b]0;title\x07\x1b]2;c1st\u{009C}\x1bPdcs\x1b\\\x1b_apc\u{009C}\x1b^pm\x1b\\\x1bXsos\u{009C}\u{202E}spoof\u{2066}\n\r\tOK";
        assert_eq!(sanitize_terminal_text(dirty), "REDspoofOK");

        let mut session = StandSession::new(42, "\x1b[31mattack\x1b[0m\u{202E}scenario");
        session.run_steps(2).unwrap();
        let narrow = render_tui_frame(&session, 10);
        for line in narrow.lines() {
            assert!(
                line.chars().count() <= 60,
                "line exceeded clamped width 60: {line}"
            );
        }
        assert!(!narrow.contains('\x1b'));
        assert!(!narrow.contains('\u{202E}'));
        assert!(narrow.contains("attackscenario"));

        let huge = render_tui_frame(&session, 99_999);
        assert_eq!(huge.lines().next().unwrap().chars().count(), 512);

        // Command parser edge cases with whitespace/tabs and extra tokens.
        assert_eq!(parse_tui_command(""), Some(TuiAction::StepForward));
        assert_eq!(parse_tui_command("   \t  "), Some(TuiAction::StepForward));
        assert_eq!(parse_tui_command("  n  "), Some(TuiAction::StepForward));
        assert_eq!(parse_tui_command("step"), Some(TuiAction::StepForward));
        assert_eq!(parse_tui_command("p"), Some(TuiAction::StepBack));
        assert_eq!(parse_tui_command("back"), Some(TuiAction::StepBack));
        assert_eq!(parse_tui_command("seek\t1"), Some(TuiAction::Seek(1)));
        assert_eq!(
            parse_tui_command("  branch   exp1  "),
            Some(TuiAction::CreateBranch("exp1".to_string()))
        );
        assert_eq!(
            parse_tui_command("switch\tmain"),
            Some(TuiAction::SwitchBranch("main".to_string()))
        );
        assert_eq!(
            parse_tui_command("fault-clear"),
            Some(TuiAction::ClearFaults)
        );
        assert_eq!(
            parse_tui_command("profile-reset"),
            Some(TuiAction::ResetProfiles)
        );
        assert_eq!(parse_tui_command("q"), Some(TuiAction::Quit));
        assert_eq!(parse_tui_command("quit"), Some(TuiAction::Quit));

        // Reject malformed commands and extra tokens.
        assert_eq!(parse_tui_command("seek"), None);
        assert_eq!(parse_tui_command("seek -1"), None);
        assert_eq!(parse_tui_command("seek 1 extra"), None);
        assert_eq!(parse_tui_command("branch a b"), None);
        assert_eq!(parse_tui_command("switch"), None);
        assert_eq!(parse_tui_command("n extra"), None);
        assert_eq!(parse_tui_command("fault-clear extra"), None);
        assert_eq!(parse_tui_command("profile-reset extra"), None);
        assert_eq!(parse_tui_command("unknown"), None);

        // End-to-end TUI action dispatch for fault-clear and profile-reset.
        session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        session
            .apply_adversarial_profile(AdversarialProfile::FanStuckZero)
            .unwrap();
        assert!(apply_tui_action(&mut session, parse_tui_command("fault-clear").unwrap()).unwrap());
        assert_eq!(session.inspector_view().pending_faults, 0);
        assert!(
            apply_tui_action(&mut session, parse_tui_command("profile-reset").unwrap()).unwrap()
        );
        assert!(session.inspector_view().active_profiles.is_empty());
        assert!(!apply_tui_action(&mut session, parse_tui_command("q").unwrap()).unwrap());
    }

    #[test]
    fn step_forward_is_atomic_and_recovers_after_failed_step() {
        let mut session = StandSession::new(77, "atomic-step");
        session.step_forward().unwrap();

        let pre_sha = session.runtime().snapshot().digest_sha256_hex();
        let pre_view = session.inspector_view();
        let pre_frames = session.active_frames().len();
        assert!(matches!(pre_view.verdict, Verdict::Inconclusive { .. }));

        // Trigger a mid-step solver failure (checked_add succeeds, step_adversarial_plant fails).
        session.set_step_dt_ns(u64::MAX - pre_view.awake_ns);
        assert!(matches!(
            session.step_forward().unwrap_err(),
            StandUiError::SimulationFailed(_)
        ));

        // Live runtime and recorded timeline must remain completely unchanged.
        assert_eq!(session.runtime().snapshot().digest_sha256_hex(), pre_sha);
        assert_eq!(session.active_frames().len(), pre_frames);
        assert_eq!(session.inspector_view().awake_ns, pre_view.awake_ns);
        assert_eq!(session.inspector_view().verdict, pre_view.verdict);

        // Restoring a valid step duration allows subsequent steps to proceed cleanly.
        session.set_step_dt_ns(500_000_000);
        let next = session.step_forward().unwrap();
        assert_eq!(next.step_index, 2);
        assert_eq!(next.awake_ns, 1_000_000_000);
        assert!(matches!(next.verdict, Verdict::Inconclusive { .. }));
    }

    #[test]
    fn inject_fault_rejects_non_canonical_and_reserved_resources() {
        let mut session = StandSession::new(11, "fault-resource-validation");

        for bad in [
            "bogus_resource",
            "fan_duty_abc",
            "fan_duty_00",
            "fan_duty_+0",
            "cpu_tdp_01",
            "cpu_tdp_999",
            PLANT_SNAPSHOT_RESOURCE_KEY,
            "custom:__plant_envelope_state",
        ] {
            assert!(
                matches!(
                    session.inject_fault(
                        Some(bad.to_string()),
                        FaultPoint::BeforeStart,
                        FaultKind::Timeout,
                        Some(1),
                    ),
                    Err(StandUiError::InvalidFaultRule(_))
                ),
                "expected InvalidFaultRule for `{bad}`"
            );
        }
        assert_eq!(session.inspector_view().pending_faults, 0);

        // Valid canonical labels (including non-reserved custom resources) are accepted.
        for good in ["fan_mode", "fan_duty_0", "custom:sensor_bus"] {
            session
                .inject_fault(
                    Some(good.to_string()),
                    FaultPoint::BeforeStart,
                    FaultKind::Timeout,
                    Some(1),
                )
                .unwrap();
        }
        assert_eq!(session.inspector_view().pending_faults, 3);
    }

    #[test]
    fn multi_resource_faults_do_not_starve_behind_indefinite_rule() {
        let mut session = StandSession::new(29, "fault-non-starvation");
        // `fan_mode` sorts before `pwup` and `custom:vrm_rail` in `ResourceKey::Ord`.
        session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                None,
            )
            .unwrap();
        session
            .inject_fault(
                Some("pwup".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        session
            .inject_fault(
                Some("custom:vrm_rail".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();

        session.step_forward().unwrap();
        let view = session.inspector_view();
        assert_eq!(view.fired_faults, 3);
        assert_eq!(view.pending_faults, 1);

        let fired_resources: Vec<&str> = session
            .runtime()
            .faults
            .fired_log()
            .iter()
            .map(|f| f.resource.as_str())
            .collect();
        assert!(fired_resources.contains(&"fan_mode"));
        assert!(fired_resources.contains(&"pwup"));
        assert!(fired_resources.contains(&"custom:vrm_rail"));

        // On a second step, only the indefinite `fan_mode` fault fires again.
        session.step_forward().unwrap();
        assert_eq!(session.inspector_view().fired_faults, 4);
        assert_eq!(session.inspector_view().pending_faults, 1);
    }

    #[test]
    fn noop_clear_faults_and_reset_profiles_preserve_future_frames_while_rewound() {
        let mut session = StandSession::new(53, "noop-rewind-preserve");
        session.run_steps(5).unwrap();
        assert_eq!(session.active_frames().len(), 6);
        let sha_step_5 = session.active_frames()[5].snapshot_sha256.clone();

        // Rewind to step 2 with no faults or profiles active; no-op clears must not truncate.
        session.seek_to_step(2).unwrap();
        session.clear_faults();
        assert_eq!(session.active_frames().len(), 6);
        assert_eq!(session.current_step(), 2);

        session.reset_profiles();
        assert_eq!(session.active_frames().len(), 6);
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.seek_to_step(5).unwrap().snapshot_sha256, sha_step_5);

        // When a fault or profile IS active while rewound, clearing/resetting DOES truncate.
        session.seek_to_step(1).unwrap();
        session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                None,
            )
            .unwrap();
        session.run_steps(3).unwrap();
        assert_eq!(session.active_frames().len(), 5);
        session.seek_to_step(2).unwrap();
        session.clear_faults();
        assert_eq!(session.active_frames().len(), 3);
        assert_eq!(session.inspector_view().pending_faults, 0);

        session
            .apply_adversarial_profile(AdversarialProfile::FanStuckZero)
            .unwrap();
        session.run_steps(2).unwrap();
        assert_eq!(session.active_frames().len(), 5);
        session.seek_to_step(3).unwrap();
        session.reset_profiles();
        assert_eq!(session.active_frames().len(), 4);
        assert!(session.inspector_view().active_profiles.is_empty());
        assert_eq!(session.inspector_view().fan_duty_pct, 30.0);
    }

    #[test]
    fn clear_faults_while_rewound_with_only_exhausted_rules_is_noop() {
        let mut session = StandSession::new(61, "exhausted-fault-noop-clear");
        session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        session.run_steps(4).unwrap();
        assert_eq!(session.active_frames().len(), 5);

        let sha_step_2 = session.active_frames()[2].snapshot_sha256.clone();
        let sha_step_4 = session.active_frames()[4].snapshot_sha256.clone();

        // Rewind to step 2 where the one-shot rule has already been exhausted (remaining_triggers == Some(0)).
        session.seek_to_step(2).unwrap();
        assert_eq!(session.inspector_view().fired_faults, 1);
        assert_eq!(session.inspector_view().pending_faults, 0);
        assert!(session
            .runtime()
            .faults
            .snapshot_state()
            .rules
            .values()
            .any(|rule| rule.remaining_triggers == Some(0)));

        // Clearing faults with only exhausted rules remaining must be a true no-op.
        session.clear_faults();
        assert_eq!(session.active_frames().len(), 5);
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.inspector_view().snapshot_sha256, sha_step_2);
        assert_eq!(session.seek_to_step(4).unwrap().snapshot_sha256, sha_step_4);
    }

    #[test]
    fn empty_execute_profile_tx_while_rewound_preserves_future_frames() {
        let mut session = StandSession::new(67, "empty-tx-noop");
        session.run_steps(4).unwrap();
        assert_eq!(session.active_frames().len(), 5);
        let sha_step_4 = session.active_frames()[4].snapshot_sha256.clone();

        session.seek_to_step(1).unwrap();
        let report = session.execute_profile_tx(&[]).unwrap();
        assert!(report.entries.is_empty());
        assert_eq!(session.active_frames().len(), 5);
        assert_eq!(session.current_step(), 1);
        assert_eq!(session.seek_to_step(4).unwrap().snapshot_sha256, sha_step_4);

        // Also verify a 128-char branch name is accepted (boundary check).
        session.create_branch("b".repeat(128)).unwrap();
    }

    #[test]
    fn run_steps_is_atomic_when_exceeding_max_frames_per_branch() {
        let mut session = StandSession::new(71, "run-steps-atomic-limit").with_limits(4, 4);
        session.run_steps(2).unwrap();
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.active_frames().len(), 3);

        // Rewind to step 1 (1 recorded frame ahead); requesting 3 steps needs 2 new frames -> 5 > 4.
        session.seek_to_step(1).unwrap();
        let sha_at_1 = session.inspector_view().snapshot_sha256;
        assert_eq!(
            session.run_steps(3).unwrap_err(),
            StandUiError::FrameLimitExceeded {
                branch: "main".to_string(),
                max_frames: 4,
            }
        );
        assert_eq!(session.current_step(), 1);
        assert_eq!(session.active_frames().len(), 3);
        assert_eq!(session.inspector_view().snapshot_sha256, sha_at_1);

        // At tail (step 2), requesting 2 more steps needs 2 new frames -> 5 > 4; must not advance.
        session.seek_to_step(2).unwrap();
        assert_eq!(
            session.run_steps(2).unwrap_err(),
            StandUiError::FrameLimitExceeded {
                branch: "main".to_string(),
                max_frames: 4,
            }
        );
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.active_frames().len(), 3);
    }

    #[test]
    fn inject_fault_rejects_bidi_controls_and_empty_custom_resource() {
        let mut session = StandSession::new(73, "fault-bidi-and-empty-custom");
        for bad in [
            "custom:",
            "custom:foo\u{202E}bar",
            "custom:\u{061C}x",
            "custom:a\u{200E}b",
            "custom:a\u{200F}b",
            "custom:a\u{2066}b",
            "custom:a\u{2069}b",
        ] {
            assert!(
                matches!(
                    session.inject_fault(
                        Some(bad.to_string()),
                        FaultPoint::BeforeStart,
                        FaultKind::Timeout,
                        Some(1),
                    ),
                    Err(StandUiError::InvalidFaultRule(_))
                ),
                "expected InvalidFaultRule for `{bad:?}`"
            );
        }
        assert_eq!(session.inspector_view().pending_faults, 0);
    }

    #[test]
    fn remove_fault_rejects_missing_or_exhausted_rule_without_mutating_or_truncating() {
        let mut session = StandSession::new(79, "remove-fault-exhausted-guard");
        let rule_id = session
            .inject_fault(
                Some("fan_mode".to_string()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        session.run_steps(4).unwrap();
        assert_eq!(session.active_frames().len(), 5);

        let sha_step_2 = session.active_frames()[2].snapshot_sha256.clone();
        let sha_step_4 = session.active_frames()[4].snapshot_sha256.clone();

        // Rewind to step 2 where `rule_id` is already exhausted (`remaining_triggers == Some(0)`).
        session.seek_to_step(2).unwrap();
        assert_eq!(session.inspector_view().fired_faults, 1);
        assert_eq!(session.inspector_view().pending_faults, 0);
        assert!(session
            .runtime()
            .faults
            .snapshot_state()
            .rules
            .contains_key(&rule_id));

        // Removing an exhausted rule must fail with UnknownFaultId without removing or truncating.
        assert_eq!(
            session.remove_fault(rule_id).unwrap_err(),
            StandUiError::UnknownFaultId(rule_id)
        );
        assert_eq!(session.active_frames().len(), 5);
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.inspector_view().snapshot_sha256, sha_step_2);
        assert!(session
            .runtime()
            .faults
            .snapshot_state()
            .rules
            .contains_key(&rule_id));

        // Removing a completely unknown id must also preserve future frames.
        assert_eq!(
            session.remove_fault(999_999).unwrap_err(),
            StandUiError::UnknownFaultId(999_999)
        );
        assert_eq!(session.active_frames().len(), 5);
        assert_eq!(session.seek_to_step(4).unwrap().snapshot_sha256, sha_step_4);

        // Rewinding to step 0 where `rule_id` IS still pending removes it and truncates future frames.
        session.seek_to_step(0).unwrap();
        assert_eq!(session.inspector_view().pending_faults, 1);
        session.remove_fault(rule_id).unwrap();
        assert_eq!(session.active_frames().len(), 1);
        assert_eq!(session.inspector_view().pending_faults, 0);
    }

    #[test]
    fn apply_adversarial_profile_nominal_preserves_future_on_noop_and_resets_when_active() {
        let mut session = StandSession::new(89, "nominal-profile-noop");
        session.run_steps(4).unwrap();
        assert_eq!(session.active_frames().len(), 5);
        let sha_step_2 = session.active_frames()[2].snapshot_sha256.clone();
        let sha_step_4 = session.active_frames()[4].snapshot_sha256.clone();

        // Applying Nominal when no profile is active while rewound must be a no-op.
        session.seek_to_step(2).unwrap();
        session
            .apply_adversarial_profile(AdversarialProfile::Nominal)
            .unwrap();
        assert_eq!(session.active_frames().len(), 5);
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.inspector_view().snapshot_sha256, sha_step_2);
        assert_eq!(session.seek_to_step(4).unwrap().snapshot_sha256, sha_step_4);

        // Applying Nominal when an adversarial profile IS active resets it and truncates future frames.
        session.seek_to_step(1).unwrap();
        session
            .apply_adversarial_profile(AdversarialProfile::FanStuckZero)
            .unwrap();
        session.run_steps(3).unwrap();
        assert_eq!(session.active_frames().len(), 5);

        session.seek_to_step(2).unwrap();
        assert!(!session.inspector_view().active_profiles.is_empty());
        session
            .apply_adversarial_profile(AdversarialProfile::Nominal)
            .unwrap();
        assert_eq!(session.active_frames().len(), 3);
        assert_eq!(session.current_step(), 2);
        assert!(session.inspector_view().active_profiles.is_empty());
        assert_eq!(session.inspector_view().fan_duty_pct, 30.0);
    }
}
