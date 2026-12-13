// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for F-34 (`A1-RC-008`, `WP-A1-5`):
//! - ITE `048D:CE00` (`FourZone` on `0xFF12`): mandatory stop/reset sequence
//!   (`0x08 0x05`, `0x08 0x01`, `30 ms` delay) before writing palette slots and applying static FX.
//! - ITE `048D:7000` (`HIDLightbar4`):
//!   - `0x08` apply after `0x14` in `write_lightbar_color` and `write_lightbar_zones`,
//!   - `0x08 0x05` global stop before `0x08 0x01` per-zone off in `write_lightbar_brightness(0)`
//!     when lid logo is inactive (and skipped when lid logo is active to avoid extinguishing logo),
//!   - `500 ms` static-mode repeat of `0x08 0x22` for `Base` zone in `write_lightbar_brightness(> 0)`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_lighting::hid_transport::{
    MockHidEvent, ITE_7000_BASE_REPEAT_DELAY, ITE_CE00_STOP_RESET_DELAY,
};
use ucc_lighting::{
    HidDeviceInfo, HidDeviceTransport, LightingError, LightingTransport, MockHidTransport,
    RgbColor, UniwillHidTransport, ITE_KEYBOARD_PRODUCT_ID_CE00, ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
    ITE_LIGHTBAR_PRODUCT_ID_5ZONE, ITE_USAGE_PAGE_4ZONE, ITE_USAGE_PAGE_PER_KEY, ITE_VENDOR_ID,
};

fn feature_event(path: &str, bytes: &[u8]) -> MockHidEvent {
    MockHidEvent::FeatureReport {
        path: path.to_string(),
        report: bytes.to_vec(),
    }
}

#[test]
fn f34_ce00_four_zone_emits_stop_reset_30ms_delay_then_colors_and_apply() {
    let path = "/dev/hidraw-ce00-4z";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_KEYBOARD_PRODUCT_ID_CE00,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_4ZONE);

    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    let caps = transport.detect_keyboard().unwrap().unwrap();
    assert_eq!(caps.zones, 4);

    transport.write_keyboard_brightness(200).unwrap();
    mock.clear_reports();

    let colors = [
        RgbColor::new(255, 0, 0),
        RgbColor::new(0, 255, 0),
        RgbColor::new(0, 0, 255),
        RgbColor::new(255, 128, 64),
    ];
    transport.write_keyboard_zones(&colors).unwrap();

    let expected_lvl = UniwillHidTransport::scale_keyboard_brightness(200);
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            MockHidEvent::Delay(ITE_CE00_STOP_RESET_DELAY),
            feature_event(path, &[0x14, 0x00, 0x01, 255, 0, 0, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x02, 0, 255, 0, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x03, 0, 0, 255, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x04, 255, 128, 64, 0x00, 0x00]),
            feature_event(
                path,
                &[0x08, 0x02, 0x01, 0x00, expected_lvl, 0x08, 0x00, 0x00],
            ),
        ]
    );
    assert_eq!(mock.recorded_delays(), vec![Duration::from_millis(30)]);
}

#[test]
fn f34_ce00_four_zone_zero_brightness_emits_stop_reset_30ms_without_apply() {
    let path = "/dev/hidraw-ce00-4z-off";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_KEYBOARD_PRODUCT_ID_CE00,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_4ZONE);

    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    transport.write_keyboard_brightness(0).unwrap();
    mock.clear_reports();

    transport
        .write_keyboard_zones(&[RgbColor::new(10, 20, 30); 4])
        .unwrap();

    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            MockHidEvent::Delay(Duration::from_millis(30)),
            feature_event(path, &[0x14, 0x00, 0x01, 10, 20, 30, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x02, 10, 20, 30, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x03, 10, 20, 30, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x00, 0x04, 10, 20, 30, 0x00, 0x00]),
        ]
    );
}

#[test]
fn f34_ce00_per_key_rev003_does_not_emit_four_zone_stop_reset_delay() {
    let path = "/dev/hidraw-ce00-pk";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_KEYBOARD_PRODUCT_ID_CE00,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
    mock.set_device_version_number(path, 0x0003);
    mock.set_device_output_report_byte_length(path, 65);

    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    assert_eq!(transport.detect_keyboard().unwrap().unwrap().zones, 126);
    mock.clear_reports();

    transport
        .write_keyboard_zones(&[RgbColor::new(1, 2, 3)])
        .unwrap();

    assert!(
        mock.recorded_delays().is_empty(),
        "per-key 048D:CE00 rev 0.03 must not emit 30 ms 4-zone stop/reset delay"
    );
    assert!(
        !mock
            .recorded_reports()
            .iter()
            .any(|(_, r)| r == &vec![0x08, 0x05, 0, 0, 0, 0, 0, 0]),
        "per-key 048D:CE00 rev 0.03 must not emit 4-zone 0x08 0x05"
    );
}

#[test]
fn f34_ite7000_brightness_on_emits_500ms_base_repeat_when_base_present() {
    for topo_code in [4u8, 6u8] {
        let path = format!("/dev/hidraw-7000-topo-{topo_code}");
        let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path.clone(),
        }]));
        mock.set_device_usage_page(&path, ITE_USAGE_PAGE_PER_KEY);
        mock.set_feature_response(&path, 0xA2, vec![0xA2, topo_code, 0, 0, 0, 0, 0, 0]);

        let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
        assert!(transport.detect_lightbar().unwrap().is_some());
        mock.clear_reports();

        transport.write_lightbar_brightness(255).unwrap();

        assert_eq!(
            mock.recorded_events(),
            vec![
                feature_event(&path, &[0x08, 0x21, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
                feature_event(&path, &[0x08, 0x22, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
                MockHidEvent::Delay(ITE_7000_BASE_REPEAT_DELAY),
                feature_event(&path, &[0x08, 0x22, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
            ],
            "topology {topo_code} must repeat Base (0x22) 0x08 apply after 500 ms"
        );
        assert_eq!(mock.recorded_delays(), vec![Duration::from_millis(500)]);
    }
}

#[test]
fn f34_ite7000_brightness_on_skips_base_repeat_when_topology_has_no_base() {
    for topo_code in [0u8, 1u8, 5u8] {
        let path = format!("/dev/hidraw-7000-nobase-{topo_code}");
        let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path.clone(),
        }]));
        mock.set_device_usage_page(&path, ITE_USAGE_PAGE_PER_KEY);
        mock.set_feature_response(&path, 0xA2, vec![0xA2, topo_code, 0, 0, 0, 0, 0, 0]);

        let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
        assert!(transport.detect_lightbar().unwrap().is_some());
        mock.clear_reports();

        transport.write_lightbar_brightness(128).unwrap();
        let expected_lvl = UniwillHidTransport::scale_keyboard_brightness(128);

        assert_eq!(
            mock.recorded_events(),
            vec![feature_event(
                &path,
                &[0x08, 0x21, 0x01, 0x01, expected_lvl, 0x01, 0x00, 0x00],
            )],
            "topology {topo_code} without Base zone must not emit 500 ms Base repeat"
        );
        assert!(mock.recorded_delays().is_empty());
    }
}

#[test]
fn f34_ite7000_brightness_off_emits_0x08_0x05_when_logo_inactive_and_skips_when_logo_active() {
    let path = "/dev/hidraw-7000-off";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
    mock.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);

    let ec_power = Arc::new(Mutex::new(Vec::<bool>::new()));
    let ec_power_cb = Arc::clone(&ec_power);
    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _).with_ec_lightbar_power_hook(
        Arc::new(move |on| {
            ec_power_cb.lock().unwrap().push(on);
            Ok(())
        }),
    );

    assert!(transport.detect_lightbar().unwrap().is_some());
    transport.write_lightbar_brightness(255).unwrap();
    mock.clear_reports();

    // Case 1: Lid logo inactive -> must emit global stop (0x08 0x05) before per-zone off (0x08 0x01).
    transport.write_lightbar_brightness(0).unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00]),
        ]
    );
    assert_eq!(*ec_power.lock().unwrap(), vec![true, false]);

    // Case 2: Lid logo active -> turning off front lightbar must skip 0x08 0x05 to preserve Logo zone.
    transport
        .write_lid_logo(true, RgbColor::new(0, 200, 255), 255)
        .unwrap();
    transport.write_lightbar_brightness(200).unwrap();
    mock.clear_reports();

    transport.write_lightbar_brightness(0).unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x08, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00]),
        ]
    );
    // EC rail remains powered while lid logo is active.
    assert_eq!(*ec_power.lock().unwrap(), vec![true, false, true]);
}

#[test]
fn f34_ite7000_write_lightbar_color_and_zones_emit_0x08_apply_without_500ms_stall() {
    let path = "/dev/hidraw-7000-apply";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
    mock.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);

    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    assert!(transport.detect_lightbar().unwrap().is_some());
    transport.write_lightbar_brightness(150).unwrap();
    let lvl = UniwillHidTransport::scale_keyboard_brightness(150);
    mock.clear_reports();

    // write_lightbar_color emits 0x14 for Hinge+Base then 0x08 apply for Hinge+Base (no 500 ms stall).
    transport
        .write_lightbar_color(RgbColor::new(11, 22, 33))
        .unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x14, 0x01, 0x01, 11, 22, 33, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x02, 0x01, 11, 22, 33, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x21, 0x01, 0x01, lvl, 0x01, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x22, 0x01, 0x01, lvl, 0x01, 0x00, 0x00]),
        ]
    );
    assert!(mock.recorded_delays().is_empty());

    // write_lightbar_zones emits 0x14 for all 3 zones then 0x08 apply for each non-black zone.
    mock.clear_reports();
    transport
        .write_lightbar_zones(&[
            RgbColor::new(1, 2, 3),
            RgbColor::new(4, 5, 6),
            RgbColor::new(7, 8, 9),
        ])
        .unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x14, 0x01, 0x01, 1, 2, 3, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x02, 0x01, 4, 5, 6, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x03, 0x01, 7, 8, 9, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x21, 0x01, 0x01, lvl, 0x01, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x22, 0x01, 0x01, lvl, 0x01, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x23, 0x01, 0x01, lvl, 0x01, 0x00, 0x00]),
        ]
    );
    assert!(mock.recorded_delays().is_empty());
}

#[test]
fn f34_custom_delay_hook_receives_exact_30ms_and_500ms_durations() {
    let kbd_path = "/dev/hidraw-ce00-hook";
    let lb_path = "/dev/hidraw-7000-hook";
    let mock = Arc::new(MockHidTransport::new(vec![
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID_CE00,
            path: kbd_path.to_string(),
        },
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: lb_path.to_string(),
        },
    ]));
    mock.set_device_usage_page(kbd_path, ITE_USAGE_PAGE_4ZONE);
    mock.set_device_usage_page(lb_path, ITE_USAGE_PAGE_PER_KEY);
    mock.set_feature_response(lb_path, 0xA2, vec![0xA2, 0x06, 0, 0, 0, 0, 0, 0]);

    let observed = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let observed_cb = Arc::clone(&observed);

    let transport =
        UniwillHidTransport::new(Arc::clone(&mock) as _).with_delay_hook(Arc::new(move |dur| {
            observed_cb.lock().unwrap().push(dur);
        }));

    transport
        .write_keyboard_zones(&[RgbColor::WHITE; 4])
        .unwrap();
    transport.write_lightbar_brightness(255).unwrap();

    assert_eq!(
        *observed.lock().unwrap(),
        vec![Duration::from_millis(30), Duration::from_millis(500)]
    );
    // Custom delay hook overrides MockHidTransport::sleep_protocol_delay.
    assert!(mock.recorded_delays().is_empty());
}

#[test]
fn f34_ite7000_base_repeat_failure_rolls_back_ec_power_rail() {
    struct FailOnNthWriteHid {
        dev: HidDeviceInfo,
        writes: AtomicUsize,
        fail_on_write_idx: usize,
        delays: Mutex<Vec<Duration>>,
    }

    impl HidDeviceTransport for FailOnNthWriteHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(vec![self.dev.clone()])
        }

        fn send_feature_report(&self, _path: &str, report: &[u8]) -> Result<(), LightingError> {
            if report.first() == Some(&0xA2) {
                return Ok(());
            }
            let idx = self.writes.fetch_add(1, Ordering::SeqCst);
            if idx == self.fail_on_write_idx {
                return Err(LightingError::WriteFailed("base repeat failed".into()));
            }
            Ok(())
        }

        fn get_feature_report(&self, _path: &str, _len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0xA2, 0x06, 0, 0, 0, 0, 0, 0])
        }

        fn device_usage_page(&self, _path: &str) -> Option<u16> {
            Some(ITE_USAGE_PAGE_PER_KEY)
        }

        fn sleep_protocol_delay(&self, duration: Duration) {
            self.delays.lock().unwrap().push(duration);
        }
    }

    let hid = Arc::new(FailOnNthWriteHid {
        dev: HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: "/dev/hidraw-7000-fail".to_string(),
        },
        writes: AtomicUsize::new(0),
        // Write 0 = Hinge 0x08 0x21, Write 1 = Base 0x08 0x22, Write 2 = Base repeat 0x08 0x22
        fail_on_write_idx: 2,
        delays: Mutex::new(Vec::new()),
    });

    let ec_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let ec_cb = Arc::clone(&ec_events);
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _).with_ec_lightbar_power_hook(
        Arc::new(move |on| {
            ec_cb.lock().unwrap().push(on);
            Ok(())
        }),
    );

    // Cold cache (not cached yet) + non-transient WriteFailed -> single attempt, fails on write 2.
    let err = transport.write_lightbar_brightness(255).unwrap_err();
    assert!(matches!(err, LightingError::WriteFailed(_)));
    assert_eq!(
        *hid.delays.lock().unwrap(),
        vec![Duration::from_millis(500)]
    );
    assert_eq!(
        *ec_events.lock().unwrap(),
        vec![true, false],
        "EC power rail turned on for brightness must roll back when Base 500 ms repeat fails"
    );
}

#[test]
fn r10_1_ite7001_hid_failure_after_zone2_power_on_rolls_back_ec_power_rail() {
    struct FailAfterPowerOn7001Hid {
        dev: HidDeviceInfo,
        writes: AtomicUsize,
        fail_on_write_idx: usize,
        sent_reports: Mutex<Vec<Vec<u8>>>,
    }

    impl HidDeviceTransport for FailAfterPowerOn7001Hid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(vec![self.dev.clone()])
        }

        fn send_feature_report(&self, _path: &str, report: &[u8]) -> Result<(), LightingError> {
            self.sent_reports.lock().unwrap().push(report.to_vec());
            let idx = self.writes.fetch_add(1, Ordering::SeqCst);
            if idx == self.fail_on_write_idx {
                return Err(LightingError::WriteFailed(format!(
                    "simulated 048D:7001 HID failure at write {idx}"
                )));
            }
            Ok(())
        }

        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0; len])
        }
    }

    let pwr_on_pkt = vec![0x1A, 0x02, 0x01, 0x04, 0x00, 0x00, 0x00, 0x01];

    let run_case =
        |label: &str,
         fail_on_write_idx: usize,
         op: &dyn Fn(&UniwillHidTransport) -> Result<(), LightingError>| {
            let hid = Arc::new(FailAfterPowerOn7001Hid {
                dev: HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
                    path: format!("/dev/hidraw-7001-r10-1-{label}"),
                },
                writes: AtomicUsize::new(0),
                fail_on_write_idx,
                sent_reports: Mutex::new(Vec::new()),
            });
            let ec_events = Arc::new(Mutex::new(Vec::<bool>::new()));
            let ec_cb = Arc::clone(&ec_events);
            let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
                .with_ec_lightbar_power_hook(Arc::new(move |on| {
                    ec_cb.lock().unwrap().push(on);
                    Ok(())
                }));

            let err = op(&transport).unwrap_err();
            assert!(
                matches!(err, LightingError::WriteFailed(_)),
                "{label}: expected WriteFailed, got {err:?}"
            );
            let reports = hid.sent_reports.lock().unwrap();
            assert_eq!(
                reports.first(),
                Some(&pwr_on_pkt),
                "{label}: first HID packet must be 0x1A 0x02 Zone 2 power-on"
            );
            assert_eq!(
                reports.len(),
                fail_on_write_idx + 1,
                "{label}: expected failure on write index {fail_on_write_idx}"
            );
            assert_eq!(
                *ec_events.lock().unwrap(),
                vec![true, false],
                "{label}: EC power rail 0x0748 must roll back after post-0x1A-0x02 HID failure"
            );
        };

    // 1. write_lightbar_zones: write 0 = 0x1A 0x02, write 1 = 0x14 0x02 slot 1, write 5 = 0x08 0x22 apply.
    run_case("zones_color_fail", 1, &|t| {
        t.write_lightbar_zones(&[RgbColor::new(255, 10, 20); 4])
    });
    run_case("zones_apply_fail", 5, &|t| {
        t.write_lightbar_zones(&[RgbColor::new(255, 10, 20); 4])
    });

    // 2. write_lightbar_brightness: write 0 = 0x1A 0x02, write 1 = 0x08 0x22 apply.
    run_case("brightness_apply_fail", 1, &|t| {
        t.write_lightbar_brightness(200)
    });

    // 3. write_lightbar_color: write 0 = 0x1A 0x02, write 1 = 0x14 0x02 color, write 2 = 0x08 0x22 apply.
    run_case("color_write_fail", 1, &|t| {
        t.write_lightbar_color(RgbColor::new(10, 200, 30))
    });
    run_case("color_apply_fail", 2, &|t| {
        t.write_lightbar_color(RgbColor::new(10, 200, 30))
    });
}

#[test]
fn w9_07_and_w9_11_sparse_to_compact_partial_preserves_resume_and_clamps_rgb() {
    use std::sync::{Arc, Mutex};
    use ucc_core::KeyboardBacklightState;
    use ucc_lighting::{
        KeyboardBacklightController, KeyboardCapabilities, LightbarCapabilities, LightingError,
        LightingTransport, RgbColor,
    };

    #[derive(Default)]
    struct MockKbdTransport {
        written_zones: Mutex<Vec<Vec<RgbColor>>>,
    }
    impl LightingTransport for MockKbdTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(Some(KeyboardCapabilities {
                zones: 3,
                max_brightness: 50,
                max_red: 100,
                max_green: 120,
                max_blue: 140,
                led_ids: vec![0, 5, 10],
            }))
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
            self.written_zones.lock().unwrap().push(colors.to_vec());
            Ok(())
        }
        fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
            Ok(Some(25))
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(vec![])
        }
        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            Ok(None)
        }
        fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_lightbar_color(&self, _color: RgbColor) -> Result<(), LightingError> {
            Ok(())
        }
    }

    let transport = Arc::new(MockKbdTransport::default());
    let mut ctrl = KeyboardBacklightController::new(transport.clone());
    ctrl.init().expect("init");

    // 1. Apply 12-element sparse profile (led_ids = [0, 5, 10]) with out-of-range RGB.
    let mut sparse = vec![
        KeyboardBacklightState {
            brightness: 40,
            red: 0,
            green: 0,
            blue: 0,
        };
        12
    ];
    sparse[0] = KeyboardBacklightState {
        brightness: 40,
        red: 255,
        green: 10,
        blue: 20,
    };
    sparse[5] = KeyboardBacklightState {
        brightness: 40,
        red: 30,
        green: 255,
        blue: 40,
    };
    sparse[10] = KeyboardBacklightState {
        brightness: 40,
        red: 50,
        green: 60,
        blue: 255,
    };
    ctrl.apply_states(&sparse).expect("apply sparse");

    // W9-11: RGB channels must be clamped to max_red=100, max_green=120, max_blue=140.
    let w1 = transport
        .written_zones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        w1,
        vec![
            RgbColor::new(100, 10, 20),
            RgbColor::new(30, 120, 40),
            RgbColor::new(50, 60, 140),
        ]
    );

    // 2. Apply partial update (1 zone) over sparse profile -> must collapse sparse to compact 3
    //    and update zone 0 without losing zones 1..2 on resume.
    ctrl.apply_states(&[KeyboardBacklightState {
        brightness: 30,
        red: 77,
        green: 88,
        blue: 99,
    }])
    .expect("apply partial");
    assert_eq!(ctrl.current_states().len(), 3);
    ctrl.on_resume().expect("on_resume");
    let w_resume = transport
        .written_zones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        w_resume,
        vec![
            RgbColor::new(77, 88, 99),
            RgbColor::new(30, 120, 40),
            RgbColor::new(50, 60, 140),
        ]
    );
}

#[test]
fn rev10_p3_ite7000_write_lightbar_color_black_powers_off_ec_rail() {
    use std::sync::{Arc, Mutex};
    use ucc_lighting::hid_transport::{
        HidDeviceInfo, HidDeviceTransport, UniwillHidTransport, ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        ITE_VENDOR_ID,
    };
    use ucc_lighting::{LightingError, LightingTransport, RgbColor};

    struct Mock7000Hid {
        dev: HidDeviceInfo,
    }
    impl HidDeviceTransport for Mock7000Hid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(vec![self.dev.clone()])
        }
        fn send_feature_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
            Ok(())
        }
        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            let mut resp = vec![0u8; len];
            // Valid 0xA2 topology probe response: 0x04 = Hinge + Base + Logo present.
            if resp.len() >= 2 {
                resp[0] = 0xA2;
                resp[1] = 0x04;
            }
            Ok(resp)
        }
    }

    let hid = Arc::new(Mock7000Hid {
        dev: HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: "/dev/hidraw-7000-rev10-p3".to_string(),
        },
    });
    let ec_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let ec_cb = Arc::clone(&ec_events);
    let transport =
        UniwillHidTransport::new(hid).with_ec_lightbar_power_hook(Arc::new(move |on| {
            ec_cb.lock().unwrap().push(on);
            Ok(())
        }));

    // Non-black write powers EC rail ON (cached_brightness is None -> unwrap_or(0) == 0,
    // lid_logo_active == false).
    transport
        .write_lightbar_color(RgbColor::new(255, 0, 0))
        .expect("non-black lightbar color");
    // Black write clears lightbar_7000_active_zones to 0 and must power EC rail OFF.
    transport
        .write_lightbar_color(RgbColor::BLACK)
        .expect("black lightbar color");

    assert_eq!(
        *ec_events.lock().unwrap(),
        vec![true, false],
        "048D:7000 write_lightbar_color(BLACK) must power off EC rail when logo and brightness are off"
    );
}

#[test]
fn r2_10_ite7000_lid_logo_color_applies_0x08_and_base_repeats_on_cold_activation() {
    let path = "/dev/hidraw-7000-r2-10";
    let mock = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: path.to_string(),
    }]));
    mock.set_device_usage_page(path, ITE_USAGE_PAGE_PER_KEY);
    mock.set_feature_response(path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);

    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    assert!(transport.detect_lightbar().unwrap().is_some());
    mock.clear_reports();

    // Cold write_lightbar_color (no prior write_lightbar_brightness) activates Base (0x22)
    // and must repeat 0x08 0x22 after 500 ms.
    transport
        .write_lightbar_color(RgbColor::new(10, 20, 30))
        .unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x14, 0x01, 0x01, 10, 20, 30, 0x00, 0x00]),
            feature_event(path, &[0x14, 0x02, 0x01, 10, 20, 30, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x21, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x22, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
            MockHidEvent::Delay(ITE_7000_BASE_REPEAT_DELAY),
            feature_event(path, &[0x08, 0x22, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
        ]
    );

    // Subsequent animation frame (including dip to BLACK and back) must NOT stall 500 ms.
    mock.clear_reports();
    transport.write_lightbar_color(RgbColor::BLACK).unwrap();
    transport
        .write_lightbar_color(RgbColor::new(40, 50, 60))
        .unwrap();
    assert!(mock.recorded_delays().is_empty());

    // After brightness(0) turns Base off, a cold write_lightbar_zones must repeat 0x08 0x22 again.
    transport.write_lightbar_brightness(0).unwrap();
    mock.clear_reports();
    // Cached brightness is 0 so level=0; set non-zero brightness via zones only when brightness > 0:
    // Re-create transport to test cold write_lightbar_zones with default level=50.
    let transport_zones = UniwillHidTransport::new(Arc::clone(&mock) as _);
    assert!(transport_zones.detect_lightbar().unwrap().is_some());
    mock.clear_reports();
    transport_zones
        .write_lightbar_zones(&[
            RgbColor::new(1, 2, 3),
            RgbColor::new(4, 5, 6),
            RgbColor::new(7, 8, 9),
        ])
        .unwrap();
    assert_eq!(mock.recorded_delays(), vec![ITE_7000_BASE_REPEAT_DELAY]);
    assert_eq!(
        mock.recorded_events().last(),
        Some(&feature_event(
            path,
            &[0x08, 0x22, 0x01, 0x01, 50, 0x01, 0x00, 0x00]
        ))
    );

    // write_lid_logo_color must emit 0x08 0x23 apply on non-black and 0x08 0x05 + 0x08 0x01 0x03 on black.
    mock.clear_reports();
    transport
        .write_lid_logo_color(RgbColor::new(12, 34, 56))
        .unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x14, 0x03, 0x01, 12, 34, 56, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x23, 0x01, 0x01, 50, 0x01, 0x00, 0x00]),
        ]
    );
    mock.clear_reports();
    transport.write_lid_logo_color(RgbColor::BLACK).unwrap();
    assert_eq!(
        mock.recorded_events(),
        vec![
            feature_event(path, &[0x14, 0x03, 0x01, 0, 0, 0, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x05, 0x00, 0, 0, 0, 0x00, 0x00]),
            feature_event(path, &[0x08, 0x01, 0x03, 0, 0, 0, 0x00, 0x00]),
        ]
    );

    // Without EC power hook: color -> BLACK -> write_lid_logo_color(BLACK) emits stop_fx (0x08 0x05),
    // which must reset base_7000_static_primed so the next write_lightbar_color repeats 0x08 0x22.
    let transport_no_ec = UniwillHidTransport::new(Arc::clone(&mock) as _);
    assert!(transport_no_ec.detect_lightbar().unwrap().is_some());
    transport_no_ec
        .write_lightbar_color(RgbColor::new(5, 6, 7))
        .unwrap();
    transport_no_ec
        .write_lightbar_color(RgbColor::BLACK)
        .unwrap();
    transport_no_ec
        .write_lid_logo_color(RgbColor::BLACK)
        .unwrap();
    mock.clear_reports();
    transport_no_ec
        .write_lightbar_color(RgbColor::new(8, 9, 10))
        .unwrap();
    assert_eq!(mock.recorded_delays(), vec![ITE_7000_BASE_REPEAT_DELAY]);
}
