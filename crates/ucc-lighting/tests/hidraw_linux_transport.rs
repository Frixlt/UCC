// SPDX-License-Identifier: GPL-3.0-or-later

//! Unit and mock integration tests for Linux `HidrawDeviceTransport`, extended `UniwillHidTransport`
//! (Lightbar + lid logo zone 5 + EC power hook), and `048D:600B` calibration preservation (`M14`).
//!
//! All tests run deterministically in memory or against a temporary mock sysfs directory with zero
//! host `/dev` or `/sys` I/O.

use serde_json::json;
use std::fs;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use ucc_core::KeyboardBacklightState;
use ucc_lighting::{
    hidiocgfeature_request, hidiocsfeature_request, parse_hid_id_from_uevent,
    parse_hid_report_descriptor_usage_page, select_best_lighting_transport, EcLightbarPowerHook,
    HidDeviceInfo, HidDeviceTransport, HidrawDeviceTransport, KeyboardBacklightController,
    KeyboardCapabilities, LightbarAnimation, LightbarCapabilities, LightbarController,
    LightingError, LightingTransport, MockHidTransport, MockLightingTransport, RgbColor,
    UniwillHidTransport, EC_LIGHTBAR_POWER_REG_PRIMARY, EC_LIGHTBAR_POWER_REG_SECONDARY,
    ITE_KEYBOARD_MAX_HW_BRIGHTNESS, ITE_KEYBOARD_PRODUCT_ID, ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
    ITE_LIGHTBAR_PRODUCT_ID_5ZONE, ITE_VENDOR_ID, LIGHTBAR_LID_LOGO_ZONE_ID, MECHREVO_ENTER_LED_ID,
    MECHREVO_EXPECTED_ZONES, MECHREVO_LCTRL_LED_ID, MECHREVO_LSHIFT_LED_ID,
};

#[cfg(unix)]
fn create_mock_sysfs_hidraw_parent_iface(
    root: &std::path::Path,
    hidraw_name: &str,
    usb_iface_rel: &str,
    hid_dev_name: &str,
    uevent: &str,
    iface_hex: &str,
    report_desc: Option<&[u8]>,
) {
    use std::os::unix::fs::symlink;

    let usb_iface = root.join(usb_iface_rel);
    let hid_dev = usb_iface.join(hid_dev_name);
    fs::create_dir_all(&hid_dev).expect("create hid_dev");
    fs::write(usb_iface.join("bInterfaceNumber"), format!("{iface_hex}\n"))
        .expect("write parent bInterfaceNumber");
    fs::write(hid_dev.join("uevent"), uevent).expect("write uevent");
    if let Some(desc) = report_desc {
        fs::write(hid_dev.join("report_descriptor"), desc).expect("write report_descriptor");
    }

    let hidraw_dir = root.join(hidraw_name);
    fs::create_dir_all(&hidraw_dir).expect("create hidraw dir");
    symlink(&hid_dev, hidraw_dir.join("device")).expect("symlink device");
}

#[test]
fn hidraw_ioctl_numbers_and_descriptor_parsers() {
    // Linux <linux/hidraw.h>:
    // HIDIOCSFEATURE(len) = _IOC(_IOC_WRITE|_IOC_READ, 'H', 0x06, len)
    // HIDIOCGFEATURE(len) = _IOC(_IOC_WRITE|_IOC_READ, 'H', 0x07, len)
    assert_eq!(hidiocsfeature_request(8), Some(0xC008_4806));
    assert_eq!(hidiocgfeature_request(8), Some(0xC008_4807));
    assert_eq!(hidiocsfeature_request(51), Some(0xC033_4806));
    assert_eq!(hidiocgfeature_request(64), Some(0xC040_4807));
    assert_eq!(hidiocsfeature_request(0), None);
    assert_eq!(hidiocgfeature_request(0), None);
    assert_eq!(hidiocsfeature_request(0x4000), None);
    assert_eq!(hidiocgfeature_request(0x4000), None);

    assert_eq!(
        parse_hid_id_from_uevent("DRIVER=hid-generic\nHID_ID=0003:0000048D:0000600B\n"),
        Some((ITE_VENDOR_ID, ITE_KEYBOARD_PRODUCT_ID))
    );
    assert_eq!(
        parse_hid_id_from_uevent("HID_ID=0003:0000048d:00007001\n"),
        Some((ITE_VENDOR_ID, ITE_LIGHTBAR_PRODUCT_ID_4ZONE))
    );
    assert_eq!(
        parse_hid_id_from_uevent("HID_ID=0003:0000048D:00007000\n"),
        Some((ITE_VENDOR_ID, ITE_LIGHTBAR_PRODUCT_ID_5ZONE))
    );
    assert_eq!(parse_hid_id_from_uevent("HID_NAME=NoIdHere\n"), None);
    assert_eq!(parse_hid_id_from_uevent("HID_ID=0003:ZZZZ:600B\n"), None);

    // 1-byte Generic Desktop Usage Page (0x01)
    assert_eq!(
        parse_hid_report_descriptor_usage_page(&[0x05, 0x01, 0x09, 0x06]),
        Some(0x0001)
    );
    // 2-byte vendor-defined Usage Page (0xFF89, little-endian)
    assert_eq!(
        parse_hid_report_descriptor_usage_page(&[0x06, 0x89, 0xFF, 0x09, 0x01]),
        Some(0xFF89)
    );
    // 4-byte Usage Page after a long item (0xFE)
    assert_eq!(
        parse_hid_report_descriptor_usage_page(&[
            0xFE, 0x02, 0x01, 0xAA, 0xBB, 0x07, 0x00, 0xFF, 0x00, 0x00,
        ]),
        Some(0xFF00)
    );
    // Truncated descriptor returns None without panicking
    assert_eq!(parse_hid_report_descriptor_usage_page(&[0x06, 0x89]), None);
    assert_eq!(parse_hid_report_descriptor_usage_page(&[]), None);
}

#[test]
fn hidraw_linux_enumerates_mock_sysfs_and_filters_interfaces() {
    let tmp = TempDir::new().expect("temp dir");
    let root = tmp.path();

    // Non-ITE device on hidraw0 (must be ignored by UniwillHidTransport)
    let hidraw0_dev = root.join("hidraw0/device");
    fs::create_dir_all(&hidraw0_dev).expect("create hidraw0");
    fs::write(
        hidraw0_dev.join("uevent"),
        "HID_ID=0003:0000046D:0000C077\nHID_NAME=Logitech Mouse\n",
    )
    .expect("write hidraw0 uevent");
    fs::write(hidraw0_dev.join("bInterfaceNumber"), "00\n").expect("write hidraw0 iface");

    // ITE 048D:600B interface 00 (standard boot keyboard interface, must be ignored)
    #[cfg(unix)]
    create_mock_sysfs_hidraw_parent_iface(
        root,
        "hidraw1",
        "usb/1-1:1.0",
        "0003:048D:600B.0001",
        "HID_ID=0003:0000048D:0000600B\n",
        "00",
        Some(&[0x05, 0x01, 0x09, 0x06]),
    );
    #[cfg(not(unix))]
    {
        let dev = root.join("hidraw1/device");
        fs::create_dir_all(&dev).expect("create hidraw1");
        fs::write(dev.join("uevent"), "HID_ID=0003:0000048D:0000600B\n").expect("write uevent");
        fs::write(dev.join("bInterfaceNumber"), "00\n").expect("write iface");
        fs::write(dev.join("report_descriptor"), [0x05u8, 0x01, 0x09, 0x06]).expect("write desc");
    }

    // ITE 048D:600B interface 01 (vendor lighting interface, must be selected)
    #[cfg(unix)]
    create_mock_sysfs_hidraw_parent_iface(
        root,
        "hidraw2",
        "usb/1-1:1.1",
        "0003:048D:600B.0002",
        "HID_ID=0003:0000048D:0000600B\n",
        "01",
        Some(&[0x06, 0x03, 0xFF, 0x09, 0x01]),
    );
    #[cfg(not(unix))]
    {
        let dev = root.join("hidraw2/device");
        fs::create_dir_all(&dev).expect("create hidraw2");
        fs::write(dev.join("uevent"), "HID_ID=0003:0000048D:0000600B\n").expect("write uevent");
        fs::write(dev.join("bInterfaceNumber"), "01\n").expect("write iface");
        fs::write(
            dev.join("report_descriptor"),
            [0x06u8, 0x03, 0xFF, 0x09, 0x01],
        )
        .expect("write desc");
    }

    // ITE 048D:7001 fallback device/bInterfaceNumber = 01 (4-zone front Lightbar)
    let hidraw3_dev = root.join("hidraw3/device");
    fs::create_dir_all(&hidraw3_dev).expect("create hidraw3");
    fs::write(
        hidraw3_dev.join("uevent"),
        "HID_ID=0003:0000048D:00007001\n",
    )
    .expect("write hidraw3 uevent");
    fs::write(hidraw3_dev.join("bInterfaceNumber"), "01\n").expect("write hidraw3 iface");
    fs::write(
        hidraw3_dev.join("report_descriptor"),
        [0x06u8, 0x03, 0xFF, 0x09, 0x02],
    )
    .expect("write hidraw3 desc");

    // ITE 048D:7000 on hidraw10 (tests numeric sorting after hidraw3)
    #[cfg(unix)]
    create_mock_sysfs_hidraw_parent_iface(
        root,
        "hidraw10",
        "usb/1-2:1.1",
        "0003:048D:7000.0003",
        "HID_ID=0003:0000048D:00007000\n",
        "01",
        Some(&[0x06, 0x00, 0xFF, 0x09, 0x01]),
    );
    #[cfg(not(unix))]
    {
        let dev = root.join("hidraw10/device");
        fs::create_dir_all(&dev).expect("create hidraw10");
        fs::write(dev.join("uevent"), "HID_ID=0003:0000048D:00007000\n").expect("write uevent");
        fs::write(dev.join("bInterfaceNumber"), "01\n").expect("write iface");
        fs::write(
            dev.join("report_descriptor"),
            [0x06u8, 0x00, 0xFF, 0x09, 0x01],
        )
        .expect("write desc");
    }

    let hidraw = Arc::new(HidrawDeviceTransport::with_sysfs_root(root));
    assert!(!hidraw.uses_host_sysfs());
    assert!(HidrawDeviceTransport::new().uses_host_sysfs());

    let devices = hidraw.enumerate_devices().expect("enumerate mock sysfs");
    let dev_path = |name: &str| {
        std::path::Path::new("/dev")
            .join(name)
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(devices.len(), 5);
    assert_eq!(devices[0].path, dev_path("hidraw0"));
    assert_eq!(devices[0].vendor_id, 0x046D);
    assert_eq!(devices[1].path, dev_path("hidraw1"));
    assert_eq!(devices[1].product_id, ITE_KEYBOARD_PRODUCT_ID);
    assert_eq!(devices[2].path, dev_path("hidraw2"));
    assert_eq!(devices[2].product_id, ITE_KEYBOARD_PRODUCT_ID);
    assert_eq!(devices[3].path, dev_path("hidraw3"));
    assert_eq!(devices[3].product_id, ITE_LIGHTBAR_PRODUCT_ID_4ZONE);
    assert_eq!(devices[4].path, dev_path("hidraw10"));
    assert_eq!(devices[4].product_id, ITE_LIGHTBAR_PRODUCT_ID_5ZONE);

    assert_eq!(hidraw.device_interface_number("/dev/hidraw1"), Some(0));
    assert_eq!(hidraw.device_interface_number("/dev/hidraw2"), Some(1));
    assert_eq!(hidraw.device_interface_number("/dev/hidraw3"), Some(1));
    assert_eq!(hidraw.device_interface_number("/dev/hidraw10"), Some(1));
    assert_eq!(hidraw.device_usage_page("/dev/hidraw1"), Some(0x0001));
    assert_eq!(hidraw.device_usage_page("/dev/hidraw2"), Some(0xFF03));
    assert_eq!(hidraw.device_usage_page("/dev/hidraw10"), Some(0xFF00));

    // UniwillHidTransport detects 126-zone keyboard (hidraw2) and 4-zone lightbar (hidraw3)
    let transport = UniwillHidTransport::new(hidraw);
    let kbd_caps = transport
        .detect_keyboard()
        .expect("detect keyboard")
        .expect("keyboard present");
    assert_eq!(kbd_caps.zones, MECHREVO_EXPECTED_ZONES);
    let lb_caps = transport
        .detect_lightbar()
        .expect("detect lightbar")
        .expect("lightbar present");
    assert_eq!(lb_caps.zones, 4);

    // When only non-ITE + interface 00 ITE keyboard exist, UniwillHidTransport ignores both
    let empty_tmp = TempDir::new().expect("temp dir");
    let iface0_dev = empty_tmp.path().join("hidraw0/device");
    fs::create_dir_all(&iface0_dev).expect("create iface0");
    fs::write(iface0_dev.join("uevent"), "HID_ID=0003:0000048D:0000600B\n").expect("uevent");
    fs::write(iface0_dev.join("bInterfaceNumber"), "00\n").expect("iface0");
    let non_ite_dev = empty_tmp.path().join("hidraw1/device");
    fs::create_dir_all(&non_ite_dev).expect("create non-ite");
    fs::write(
        non_ite_dev.join("uevent"),
        "HID_ID=0003:00001234:00005678\n",
    )
    .expect("uevent");
    fs::write(non_ite_dev.join("bInterfaceNumber"), "01\n").expect("iface1");

    let filtered = UniwillHidTransport::new(Arc::new(HidrawDeviceTransport::with_sysfs_root(
        empty_tmp.path(),
    )));
    assert!(filtered.detect_keyboard().expect("detect").is_none());
    assert!(filtered.detect_lightbar().expect("detect").is_none());
}

#[test]
fn mock_hid_transport_is_isolated_from_host_sysfs() {
    // 1. MockHidTransport never queries host /sys/class/hidraw even for `/dev/hidraw0`.
    let mock = Arc::new(MockHidTransport::new(vec![
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
            path: "/dev/hidraw0".to_string(),
        },
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
            path: "/dev/hidraw1".to_string(),
        },
    ]));
    assert!(!mock.uses_host_sysfs());
    assert_eq!(mock.device_interface_number("/dev/hidraw0"), None);
    assert_eq!(mock.device_usage_page("/dev/hidraw0"), None);

    // Explicit mock interface disambiguation selects hidraw1 (iface 01) over hidraw0 (iface 00).
    mock.set_device_interface_number("/dev/hidraw0", 0);
    mock.set_device_interface_number("/dev/hidraw1", 1);
    let transport = UniwillHidTransport::new(Arc::clone(&mock) as _);
    transport.write_keyboard_brightness(128).expect("write");
    let reports = mock.recorded_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, "/dev/hidraw1");

    // 2. Any minimal custom HidDeviceTransport impl inherits safe non-host-sysfs defaults.
    struct MinimalCustomMock;
    impl HidDeviceTransport for MinimalCustomMock {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(vec![HidDeviceInfo {
                vendor_id: ITE_VENDOR_ID,
                product_id: ITE_KEYBOARD_PRODUCT_ID,
                path: "/dev/hidraw0".to_string(),
            }])
        }
        fn send_feature_report(&self, _path: &str, _report: &[u8]) -> Result<(), LightingError> {
            Ok(())
        }
        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }
    }

    let custom = MinimalCustomMock;
    assert!(!custom.uses_host_sysfs());
    assert_eq!(custom.device_interface_number("/dev/hidraw0"), None);
    assert_eq!(custom.device_usage_page("/dev/hidraw0"), None);
}

#[test]
fn ite_600b_preserves_physical_calibration_and_caps_brightness_to_50() {
    assert_eq!(MECHREVO_LCTRL_LED_ID, 0);
    assert_eq!(MECHREVO_LSHIFT_LED_ID, 21);
    assert_eq!(MECHREVO_ENTER_LED_ID, 56);
    assert_eq!(ITE_KEYBOARD_MAX_HW_BRIGHTNESS, 50);

    // Brightness scaling edge cases
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(0), 0);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(128), 25);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(255), 50);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(999), 50);

    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_KEYBOARD_PRODUCT_ID,
        path: "/dev/hidraw2".to_string(),
    }]));
    mock_hid.set_device_usage_page("/dev/hidraw2", 0xFF03);

    let transport = Arc::new(UniwillHidTransport::new(Arc::clone(&mock_hid) as _));
    let mut kbd = KeyboardBacklightController::new(Arc::clone(&transport) as _);
    kbd.init().expect("init keyboard");

    let caps = kbd.capabilities().expect("keyboard capabilities");
    assert_eq!(caps.zones, MECHREVO_EXPECTED_ZONES);
    assert_eq!(caps.led_ids[MECHREVO_LCTRL_LED_ID as usize], 0);
    assert_eq!(caps.led_ids[MECHREVO_LSHIFT_LED_ID as usize], 21);
    assert_eq!(caps.led_ids[MECHREVO_ENTER_LED_ID as usize], 56);

    let mut states = vec![
        KeyboardBacklightState {
            brightness: 255,
            red: 1,
            green: 2,
            blue: 3,
        };
        MECHREVO_EXPECTED_ZONES
    ];
    states[MECHREVO_LCTRL_LED_ID as usize] = KeyboardBacklightState {
        brightness: 255,
        red: 11,
        green: 22,
        blue: 33,
    };
    states[MECHREVO_LSHIFT_LED_ID as usize] = KeyboardBacklightState {
        brightness: 255,
        red: 44,
        green: 55,
        blue: 66,
    };
    states[MECHREVO_ENTER_LED_ID as usize] = KeyboardBacklightState {
        brightness: 255,
        red: 77,
        green: 88,
        blue: 99,
    };

    kbd.apply_states(&states).expect("apply 126-key profile");

    let reports = mock_hid.recorded_reports();
    // 1 brightness (UserEffect 0x33) + 6 * (SET_ROW_INDEX 0x16 + 64-byte planar BGR row) + 1 latch = 14.
    // buffer_input acquire/release must NOT send 0x09 (SET_BRIGHTNESS).
    assert_eq!(reports.len(), 14);
    assert!(
        !reports.iter().any(|(_, r)| r.first() == Some(&0x09)),
        "buffer_input must not overwrite ITE 8291r3 brightness via command 0x09"
    );
    assert_eq!(reports[0].1, vec![0x08, 0x02, 0x33, 0x00, 50, 0, 0, 0]);
    assert_eq!(reports[13].1, vec![0x08, 0x02, 0x33, 0x00, 50, 0, 0, 0]);

    // Verify 6 rows x (8-byte SET_ROW_INDEX + 64-byte planar BGR output report)
    for row in 0..6usize {
        let sel = &reports[1 + row * 2].1;
        let data = &reports[2 + row * 2].1;
        assert_eq!(sel, &vec![0x16, 0x00, row as u8, 0, 0, 0, 0, 0]);
        assert_eq!(data.len(), 64);
        assert_eq!(data[0], 0x00);
    }

    // LCtrl = LED 0 -> row 0, col 0 (B=1+0, G=22+0, R=43+0)
    let row0 = &reports[2].1;
    assert_eq!((row0[43], row0[22], row0[1]), (11, 22, 33));
    // LShift = LED 21 -> row 1, col 0
    let row1 = &reports[4].1;
    assert_eq!((row1[43], row1[22], row1[1]), (44, 55, 66));
    // Enter = LED 56 -> row 2, col 14 (56 = 2*21 + 14)
    let row2 = &reports[6].1;
    assert_eq!((row2[43 + 14], row2[22 + 14], row2[1 + 14]), (77, 88, 99));

    assert_eq!(
        transport.read_keyboard_brightness().expect("read b"),
        Some(255)
    );
}

#[test]
fn ite_lightbar_zones_lid_logo_and_ec_power_hook() {
    assert_eq!(EC_LIGHTBAR_POWER_REG_PRIMARY, 0x0748);
    assert_eq!(EC_LIGHTBAR_POWER_REG_SECONDARY, 0x0748);
    assert_eq!(LIGHTBAR_LID_LOGO_ZONE_ID, 5);

    // 1. 4-zone front Lightbar (048D:7001): no lid logo LED
    let mock_7001 = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        path: "/dev/hidraw3".to_string(),
    }]));
    let transport_7001 = UniwillHidTransport::new(Arc::clone(&mock_7001) as _);
    assert_eq!(
        transport_7001
            .detect_lightbar()
            .expect("detect")
            .expect("present")
            .zones,
        4
    );
    assert!(!transport_7001.has_lid_logo().expect("has_lid_logo"));
    assert!(matches!(
        transport_7001.write_lid_logo_color(RgbColor::WHITE),
        Err(LightingError::Unavailable)
    ));

    let four_zones = [
        RgbColor::new(255, 0, 0),
        RgbColor::new(0, 255, 0),
        RgbColor::new(0, 0, 255),
        RgbColor::new(255, 255, 0),
    ];
    transport_7001
        .write_lightbar_zones(&four_zones)
        .expect("write 4 zones");
    let reports_7001 = mock_7001.recorded_reports();
    // 1 power_on + 4 zone colors (0x14 0x02 slot) + 1 apply (0x08 0x22) = 6
    assert_eq!(reports_7001.len(), 6);
    assert_eq!(
        reports_7001[0].1,
        vec![0x1A, 0x02, 0x01, 0x04, 0, 0, 0, 0x01]
    );
    assert_eq!(reports_7001[1].1, vec![0x14, 0x02, 1, 255, 0, 0, 0, 0]);
    assert_eq!(reports_7001[2].1, vec![0x14, 0x02, 2, 0, 255, 0, 0, 0]);
    assert_eq!(reports_7001[3].1, vec![0x14, 0x02, 3, 0, 0, 255, 0, 0]);
    assert_eq!(reports_7001[4].1, vec![0x14, 0x02, 4, 255, 255, 0, 0, 0]);
    // Default 048D:7001 power limit (39% -> budget 29_835) caps 4-zone avg sum 318 to lb_level 93.
    assert_eq!(
        reports_7001[5].1,
        vec![0x08, 0x22, 0x01, 0x01, 93, 0x01, 0, 0]
    );

    // Passing 5 zones to a 4-zone controller must be rejected
    assert!(matches!(
        transport_7001.write_lightbar_zones(&[RgbColor::WHITE; 5]),
        Err(LightingError::InvalidConfig(_))
    ));

    // 2. 5-zone Lightbar + lid logo (048D:7000) with EC power hook (0x0748)
    let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_events_cb = Arc::clone(&ec_events);
    let hook: EcLightbarPowerHook = Arc::new(move |enabled| {
        ec_events_cb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(enabled);
        Ok(())
    });

    let mock_7000 = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw4".to_string(),
    }]));
    mock_7000.set_feature_response("/dev/hidraw4", 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
    let transport_7000 =
        UniwillHidTransport::new(Arc::clone(&mock_7000) as _).with_ec_lightbar_power_hook(hook);

    assert_eq!(
        transport_7000
            .detect_lightbar()
            .expect("detect")
            .expect("present")
            .zones,
        3
    );
    assert!(transport_7000.has_lid_logo().expect("has_lid_logo"));
    mock_7000.clear_reports();

    // Turning brightness > 0 enables EC power rail, brightness == 0 disables EC power rail
    transport_7000
        .write_lightbar_brightness(200)
        .expect("brightness on");
    transport_7000
        .write_lid_logo_color(RgbColor::new(12, 34, 56))
        .expect("lid logo write");
    transport_7000
        .write_lightbar_brightness(0)
        .expect("brightness off");

    assert_eq!(
        *ec_events.lock().unwrap_or_else(|e| e.into_inner()),
        vec![true]
    );
    transport_7000
        .write_lid_logo_color(RgbColor::BLACK)
        .expect("lid logo black");
    assert_eq!(
        *ec_events.lock().unwrap_or_else(|e| e.into_inner()),
        vec![true, false]
    );
    let reports_7000 = mock_7000.recorded_reports();
    // 3 front brightness (hinge 0x21 + base 0x22 + 500ms base repeat 0x22)
    // + 2 logo color (0x14 0x03 + 0x08 0x23 apply)
    // + 2 front off (logo active -> no 0x08 0x05)
    // + 3 logo black (0x14 0x03 black + 0x08 0x05 global stop + 0x08 0x01 0x03 off) = 10
    assert_eq!(reports_7000.len(), 10);
    let expected_lvl = UniwillHidTransport::scale_keyboard_brightness(200);
    assert_eq!(
        reports_7000[0].1,
        vec![0x08, 0x21, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
    );
    assert_eq!(
        reports_7000[1].1,
        vec![0x08, 0x22, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
    );
    assert_eq!(
        reports_7000[2].1,
        vec![0x08, 0x22, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
    );
    assert_eq!(reports_7000[3].1, vec![0x14, 0x03, 0x01, 12, 34, 56, 0, 0]);
    assert_eq!(
        reports_7000[4].1,
        vec![0x08, 0x23, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
    );
    assert_eq!(reports_7000[5].1, vec![0x08, 0x01, 0x01, 0, 0, 0, 0, 0]);
    assert_eq!(reports_7000[6].1, vec![0x08, 0x01, 0x02, 0, 0, 0, 0, 0]);
    assert_eq!(reports_7000[7].1, vec![0x14, 0x03, 0x01, 0, 0, 0, 0, 0]);
    assert_eq!(reports_7000[8].1, vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]);
    assert_eq!(reports_7000[9].1, vec![0x08, 0x01, 0x03, 0, 0, 0, 0, 0]);

    // Writing all 3 zones (hinge + base + logo) re-enables EC power automatically for non-black
    mock_7000.clear_reports();
    let three_zones = [
        RgbColor::new(1, 2, 3),
        RgbColor::new(4, 5, 6),
        RgbColor::new(200, 100, 50),
    ];
    transport_7000
        .write_lightbar_zones(&three_zones)
        .expect("write 3 zones");
    assert_eq!(
        *ec_events.lock().unwrap_or_else(|e| e.into_inner()),
        vec![true, false, true]
    );
    let zone_reports = mock_7000.recorded_reports();
    assert_eq!(zone_reports.len(), 3);
    assert_eq!(zone_reports[0].1, vec![0x14, 0x01, 0x01, 1, 2, 3, 0, 0]);
    assert_eq!(zone_reports[1].1, vec![0x14, 0x02, 0x01, 4, 5, 6, 0, 0]);
    assert_eq!(
        zone_reports[2].1,
        vec![0x14, 0x03, 0x01, 200, 100, 50, 0, 0]
    );
}

#[test]
fn lightbar_controller_over_hid_preserves_all_animations_and_flash_stays_off() {
    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw4".to_string(),
    }]));
    mock_hid.set_feature_response("/dev/hidraw4", 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
    let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_cb = Arc::clone(&ec_events);
    let transport = Arc::new(
        UniwillHidTransport::new(Arc::clone(&mock_hid) as _).with_ec_lightbar_power_hook(Arc::new(
            move |enabled| {
                ec_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(enabled);
                Ok(())
            },
        )),
    );

    let mut lb = LightbarController::new(Arc::clone(&transport) as _);
    assert_eq!(lb.status_json()["available"], true);
    assert_eq!(lb.status_json()["zones"], 3);

    let base_rgb = RgbColor::new(0, 160, 240);
    for anim in LightbarAnimation::ALL {
        mock_hid.clear_reports();
        lb.configure(&json!({
            "managed": true,
            "silent_mode": false,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 200,
                    "mode": anim.as_str(),
                    "color_mode": [base_rgb.r, base_rgb.g, base_rgb.b]
                }
            }
        }))
        .expect("configure animation");

        if matches!(anim, LightbarAnimation::Flash | LightbarAnimation::PulseOff) {
            assert!(lb.is_flash_off());
        } else {
            assert!(!lb.is_flash_off());
        }

        mock_hid.clear_reports();
        assert!(lb.trigger(true), "animation {:?} must trigger", anim);
        assert!(lb.is_animating());

        // Step mid-animation and verify front-zone HID color reports are emitted
        lb.advance(anim.duration_ms() / 2);
        assert!(lb.is_animating());
        let mid_reports = mock_hid.recorded_reports();
        assert!(
            mid_reports.iter().any(|(_, r)| r.first() == Some(&0x14)),
            "animation {:?} must emit 0x14 zone reports",
            anim
        );

        // Complete animation
        mock_hid.clear_reports();
        lb.advance(anim.duration_ms());
        assert!(!lb.is_animating());

        let final_reports = mock_hid.recorded_reports();
        // 2 front color packets (hinge flag=1 + base flag=2) + 2 0x08 apply packets (0x21 + 0x22)
        assert_eq!(final_reports.len(), 4);
        let expected_lvl = UniwillHidTransport::scale_keyboard_brightness(200);
        if matches!(anim, LightbarAnimation::Flash | LightbarAnimation::PulseOff) {
            assert!(lb.is_flash_off());
            for (idx, (_, r)) in final_reports[..2].iter().enumerate() {
                assert_eq!(r, &vec![0x14, (idx + 1) as u8, 0x01, 0, 0, 0, 0, 0]);
            }
        } else {
            assert!(!lb.is_flash_off());
            for (idx, (_, r)) in final_reports[..2].iter().enumerate() {
                let expected = vec![
                    0x14,
                    (idx + 1) as u8,
                    0x01,
                    base_rgb.r,
                    base_rgb.g,
                    base_rgb.b,
                    0,
                    0,
                ];
                assert_eq!(r, &expected);
            }
        }
        assert_eq!(
            final_reports[2].1,
            vec![0x08, 0x21, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
        );
        assert_eq!(
            final_reports[3].1,
            vec![0x08, 0x22, 0x01, 0x01, expected_lvl, 0x01, 0, 0]
        );
    }

    assert!(
        ec_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&true),
        "EC power hook must be invoked when Lightbar is active"
    );
}

#[test]
fn select_best_lighting_transport_respects_prefer_hidraw() {
    let hidraw_mock = Arc::new(MockLightingTransport::new());
    hidraw_mock.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 126,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: (0..126).collect(),
    }));

    let sysfs_mock = Arc::new(MockLightingTransport::new());
    sysfs_mock.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));

    // When prefer_hidraw = true and both detect hardware, hidraw wins
    let chosen = select_best_lighting_transport(
        true,
        Arc::clone(&hidraw_mock) as _,
        Arc::clone(&sysfs_mock) as _,
    );
    assert!(chosen.detect_keyboard().expect("detect").is_some());
    assert!(chosen.detect_lightbar().expect("detect").is_none());

    // When prefer_hidraw = false and both detect hardware, sysfs wins
    let chosen_sysfs = select_best_lighting_transport(
        false,
        Arc::clone(&hidraw_mock) as _,
        Arc::clone(&sysfs_mock) as _,
    );
    assert!(chosen_sysfs.detect_lightbar().expect("detect").is_some());
    assert!(chosen_sysfs.detect_keyboard().expect("detect").is_none());

    // Fallback when preferred transport finds no hardware
    let empty_hidraw = Arc::new(MockLightingTransport::new());
    let fallback = select_best_lighting_transport(
        true,
        Arc::clone(&empty_hidraw) as _,
        Arc::clone(&sysfs_mock) as _,
    );
    assert!(fallback.detect_lightbar().expect("detect").is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn hidraw_open_rejects_non_char_traversal_and_invalid_lengths() {
    use ucc_lighting::HIDRAW_MAX_FEATURE_REPORT_LEN;

    let tmp = TempDir::new().expect("temp dir");
    let sysfs_root = tmp.path().join("sysfs");
    let dev_root = tmp.path().join("dev");
    fs::create_dir_all(&sysfs_root).expect("create sysfs root");
    fs::create_dir_all(&dev_root).expect("create dev root");

    let regular_hidraw = dev_root.join("hidraw0");
    fs::write(&regular_hidraw, b"regular file").expect("write regular file");
    let regular_path = regular_hidraw.to_string_lossy().into_owned();

    let hidraw = HidrawDeviceTransport::with_roots(sysfs_root.as_path(), dev_root.as_path());

    // Regular file (non-character device) must be rejected before ioctl.
    assert!(matches!(
        hidraw.send_feature_report(&regular_path, &[0x08, 0x01, 10, 0, 0, 0, 0, 0]),
        Err(LightingError::InvalidConfig(_))
    ));
    assert!(matches!(
        hidraw.get_feature_report(&regular_path, 8),
        Err(LightingError::InvalidConfig(_))
    ));

    // Path traversal attempts must be rejected.
    let nested_traversal = format!("{}/../hidraw0", dev_root.display());
    for bad_path in ["../hidraw0", nested_traversal.as_str()] {
        assert!(matches!(
            hidraw.send_feature_report(bad_path, &[0x08, 0x01]),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            hidraw.get_feature_report(bad_path, 8),
            Err(LightingError::InvalidConfig(_))
        ));
    }

    // Invalid feature report lengths: len == 0 and len > 0x3FFF (plus 0x3FFF + 1 Report ID).
    assert!(matches!(
        hidraw.send_feature_report(&regular_path, &[]),
        Err(LightingError::InvalidConfig(ref msg)) if msg.contains("Invalid HID feature report length")
    ));
    assert!(matches!(
        hidraw.get_feature_report(&regular_path, 0),
        Err(LightingError::InvalidConfig(ref msg)) if msg.contains("Invalid HID feature report length")
    ));
    let oversized = vec![0x01u8; HIDRAW_MAX_FEATURE_REPORT_LEN + 1];
    assert!(matches!(
        hidraw.send_feature_report(&regular_path, &oversized),
        Err(LightingError::InvalidConfig(ref msg)) if msg.contains("Invalid HID feature report length")
    ));
    assert!(matches!(
        hidraw.send_feature_report(&regular_path, &oversized[..HIDRAW_MAX_FEATURE_REPORT_LEN]),
        Err(LightingError::InvalidConfig(ref msg)) if msg.contains("Invalid HID feature report length")
    ));
    assert!(matches!(
        hidraw.get_feature_report(&regular_path, HIDRAW_MAX_FEATURE_REPORT_LEN + 1),
        Err(LightingError::InvalidConfig(ref msg)) if msg.contains("Invalid HID feature report length")
    ));
}

#[test]
fn uniwill_hid_empty_zones_and_partial_chunk_failure_preserves_cache() {
    struct PartialFailHidTransport {
        devices: Vec<HidDeviceInfo>,
        fail_on_call: Mutex<Option<usize>>,
        call_count: Mutex<usize>,
        sent: Mutex<Vec<Vec<u8>>>,
    }

    impl PartialFailHidTransport {
        fn new(devices: Vec<HidDeviceInfo>) -> Self {
            Self {
                devices,
                fail_on_call: Mutex::new(None),
                call_count: Mutex::new(0),
                sent: Mutex::new(Vec::new()),
            }
        }

        fn arm_fail_on_call(&self, call_idx: usize) {
            *self.call_count.lock().unwrap_or_else(|e| e.into_inner()) = 0;
            *self.fail_on_call.lock().unwrap_or_else(|e| e.into_inner()) = Some(call_idx);
        }

        fn clear_sent(&self) {
            self.sent.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }

        fn sent_count(&self) -> usize {
            self.sent.lock().unwrap_or_else(|e| e.into_inner()).len()
        }
    }

    impl HidDeviceTransport for PartialFailHidTransport {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(self.devices.clone())
        }

        fn send_feature_report(&self, _path: &str, report: &[u8]) -> Result<(), LightingError> {
            let mut count = self.call_count.lock().unwrap_or_else(|e| e.into_inner());
            let current = *count;
            *count += 1;
            drop(count);

            if self
                .fail_on_call
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|idx| current >= idx)
            {
                return Err(LightingError::WriteFailed(
                    "Simulated mid-chunk HID failure".into(),
                ));
            }
            self.sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(report.to_vec());
            Ok(())
        }

        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }
    }

    let hid = Arc::new(PartialFailHidTransport::new(vec![
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
            path: "/dev/hidraw2".to_string(),
        },
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw3".to_string(),
        },
    ]));
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _);

    // Empty keyboard zone slice succeeds with zero HID reports and empty cache.
    transport
        .write_keyboard_zones(&[])
        .expect("empty kbd zones");
    assert_eq!(hid.sent_count(), 0);
    assert!(transport.read_keyboard_colors().expect("read").is_empty());

    // Empty lightbar zone slice is rejected with InvalidConfig and zero HID reports.
    assert!(matches!(
        transport.write_lightbar_zones(&[]),
        Err(LightingError::InvalidConfig(_))
    ));
    assert_eq!(hid.sent_count(), 0);

    // Seed known keyboard colors in cache.
    let initial = vec![RgbColor::new(1, 2, 3), RgbColor::new(4, 5, 6)];
    transport
        .write_keyboard_zones(&initial)
        .expect("seed initial keyboard zones");
    assert_eq!(transport.read_keyboard_colors().expect("read"), initial);

    // 6-row ITE 8291r3 write fails on call index 1 (row 0 output report) and keeps cached colors.
    hid.clear_sent();
    hid.arm_fail_on_call(1);
    let twenty_zones = [RgbColor::new(200, 100, 50); 20];
    assert!(matches!(
        transport.write_keyboard_zones(&twenty_zones),
        Err(LightingError::WriteFailed(_))
    ));
    assert_eq!(hid.sent_count(), 1);
    assert_eq!(
        transport.read_keyboard_colors().expect("cached colors"),
        initial
    );
}

#[test]
fn hidraw_malformed_uevent_and_missing_sysfs_root() {
    let tmp = TempDir::new().expect("temp dir");

    // Non-existent sysfs root returns Ok(vec![]).
    let missing_root = tmp.path().join("nonexistent_sysfs");
    let missing_transport = HidrawDeviceTransport::with_sysfs_root(missing_root.as_path());
    assert_eq!(
        missing_transport
            .enumerate_devices()
            .expect("missing root must return empty vec"),
        Vec::new()
    );

    // Direct malformed HID_ID parser checks.
    assert_eq!(parse_hid_id_from_uevent("HID_ID=0003:0000048D\n"), None);
    assert_eq!(
        parse_hid_id_from_uevent("HID_ID=0003:0000048D:0000600B:0001\n"),
        None
    );
    assert_eq!(
        parse_hid_id_from_uevent("HID_ID=0003:00010000:0000600B\n"),
        None
    );
    assert_eq!(
        parse_hid_id_from_uevent("HID_ID=0003:0000048D:00010000\n"),
        None
    );

    // Sysfs root containing only malformed / missing uevents returns Ok(vec![]).
    let malformed_root = tmp.path().join("malformed_sysfs");
    let cases = [
        ("hidraw0", Some("HID_ID=0003:0000048D:0000600B:EXTRA\n")),
        ("hidraw1", Some("HID_ID=0003:GGGG:0000600B\n")),
        ("hidraw2", Some("HID_ID=0003:00010000:0000600B\n")),
        ("hidraw3", Some("HID_NAME=MissingHidId\n")),
        ("hidraw4", None),
        ("not_hidraw", Some("HID_ID=0003:0000048D:0000600B\n")),
    ];
    for (dir_name, uevent) in cases {
        let dev_dir = malformed_root.join(dir_name).join("device");
        fs::create_dir_all(&dev_dir).expect("create mock hidraw dir");
        if let Some(content) = uevent {
            fs::write(dev_dir.join("uevent"), content).expect("write uevent");
        }
    }

    let malformed_transport = HidrawDeviceTransport::with_sysfs_root(malformed_root.as_path());
    assert_eq!(
        malformed_transport
            .enumerate_devices()
            .expect("malformed uevents must be skipped"),
        Vec::new()
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn hidraw_non_linux_stubs_return_unavailable() {
    let hidraw = HidrawDeviceTransport::new();
    assert!(matches!(
        hidraw.send_feature_report("/dev/hidraw0", &[0x08, 0x01]),
        Err(LightingError::Unavailable)
    ));
    assert!(matches!(
        hidraw.get_feature_report("/dev/hidraw0", 8),
        Err(LightingError::Unavailable)
    ));
}

#[test]
fn ite8291_zero_and_dim_brightness_partial_zones_and_8233_16slot_lightbar() {
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(0), 0);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(1), 1);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(2), 1);
    assert_eq!(UniwillHidTransport::scale_keyboard_brightness(255), 50);

    let mock_hid = Arc::new(MockHidTransport::new(vec![
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_KEYBOARD_PRODUCT_ID,
            path: "/dev/hidraw1".to_string(),
        },
        HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw0".to_string(),
        },
    ]));
    let transport = UniwillHidTransport::new(Arc::clone(&mock_hid) as _);

    // Brightness 0 emits SetOffOp (0x08 0x01 ...).
    transport.write_keyboard_brightness(0).expect("kbd off");
    assert_eq!(
        mock_hid.recorded_reports()[0].1,
        vec![0x08, 0x01, 0, 0, 0, 0, 0, 0]
    );

    // Partial update preserves untouched cached keys.
    let initial = vec![
        RgbColor::new(10, 20, 30),
        RgbColor::new(40, 50, 60),
        RgbColor::new(70, 80, 90),
    ];
    transport.write_keyboard_zones(&initial).expect("initial");
    transport
        .write_keyboard_zones(&[RgbColor::new(1, 2, 3)])
        .expect("partial");
    assert_eq!(
        transport.read_keyboard_colors().expect("cached"),
        vec![
            RgbColor::new(1, 2, 3),
            RgbColor::new(40, 50, 60),
            RgbColor::new(70, 80, 90),
        ]
    );

    // ITE 8233 (048D:7001) Zone 2 color sends power_on + 0x14 0x02 0x01 R G B + 0x08 0x22.
    mock_hid.clear_reports();
    transport
        .write_lightbar_color(RgbColor::new(0, 128, 255))
        .expect("8233 color");
    let lb_reports = mock_hid.recorded_reports();
    assert_eq!(lb_reports.len(), 3);
    assert_eq!(lb_reports[0].0, "/dev/hidraw0");
    assert_eq!(lb_reports[0].1, vec![0x1A, 0x02, 0x01, 0x04, 0, 0, 0, 0x01]);
    assert_eq!(lb_reports[1].1, vec![0x14, 0x02, 0x01, 0, 128, 255, 0, 0]);
    // Default 048D:7001 power limit (39% -> budget 29_835) caps RGB(0,128,255) (sum=383) to lb_level 77.
    assert_eq!(
        lb_reports[2].1,
        vec![0x08, 0x22, 0x01, 0x01, 77, 0x01, 0, 0]
    );

    // ITE 8233 brightness sends 0x08 0x22 with power-limited lb_level (77 for RGB(0,128,255) at 39% limit).
    mock_hid.clear_reports();
    transport.write_lightbar_brightness(255).expect("8233 br");
    let br_reports = mock_hid.recorded_reports();
    assert_eq!(br_reports.len(), 1);
    assert_eq!(
        br_reports[0].1,
        vec![0x08, 0x22, 0x01, 0x01, 77, 0x01, 0, 0]
    );
}

#[test]
fn hidraw_send_output_report_validates_length_and_device_safety() {
    let tmp = TempDir::new().expect("temp dir");
    let dev_root = tmp.path().join("dev");
    fs::create_dir_all(&dev_root).expect("dev root");
    let regular_file = dev_root.join("hidraw0");
    fs::write(&regular_file, b"").expect("regular file");
    let regular_path = regular_file.to_string_lossy().into_owned();

    let hidraw = HidrawDeviceTransport::with_roots(tmp.path().join("sys"), &dev_root);

    #[cfg(target_os = "linux")]
    {
        assert!(matches!(
            hidraw.send_output_report(&regular_path, &[]),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            hidraw.send_output_report(&regular_path, &[0u8; 65]),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            hidraw.send_output_report("../etc/passwd", &[0u8; 64]),
            Err(LightingError::InvalidConfig(_))
        ));
        assert!(matches!(
            hidraw.send_output_report(&regular_path, &[0u8; 64]),
            Err(LightingError::InvalidConfig(_))
        ));
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert!(matches!(
            hidraw.send_output_report(&regular_path, &[0u8; 64]),
            Err(LightingError::Unavailable)
        ));
    }
}

#[test]
fn ite8291_cold_cache_zone_write_latches_user_mode_and_zero_brightness_skips_latch() {
    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_KEYBOARD_PRODUCT_ID,
        path: "/dev/hidraw1".to_string(),
    }]));
    let transport = UniwillHidTransport::new(Arc::clone(&mock_hid) as _);

    // Cold cache (no prior write_keyboard_brightness): 6*(0x16 + 64B row) + 1 UserEffect latch = 13.
    transport
        .write_keyboard_zones(&[RgbColor::new(10, 20, 30)])
        .expect("cold zone write");
    let cold_reports = mock_hid.recorded_reports();
    assert_eq!(cold_reports.len(), 13);
    assert_eq!(
        cold_reports[12].1,
        vec![0x08, 0x02, 0x33, 0x00, 50, 0, 0, 0]
    );

    // Brightness 0: write_keyboard_zones uploads 6 rows (12 reports) without re-enabling LEDs.
    transport.write_keyboard_brightness(0).expect("kbd off");
    mock_hid.clear_reports();
    transport
        .write_keyboard_zones(&[RgbColor::new(1, 2, 3)])
        .expect("dark zone write");
    assert_eq!(mock_hid.recorded_reports().len(), 12);
}

#[test]
fn ite8233_zone3_lid_logo_hid_and_ec_hook_roundtrip() {
    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        path: "/dev/hidraw0".to_string(),
    }]));
    let ec_calls: Arc<Mutex<Vec<(bool, RgbColor, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_calls_cb = Arc::clone(&ec_calls);
    let transport = Arc::new(
        UniwillHidTransport::new(Arc::clone(&mock_hid) as _).with_ec_lid_logo_hook(Arc::new(
            move |en, rgb, br| {
                ec_calls_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((en, rgb, br));
                Ok(())
            },
        )),
    );

    let mut lb = LightbarController::new(Arc::clone(&transport) as _);
    assert_eq!(lb.status_json()["hasLidLogo"], true);

    mock_hid.clear_reports();
    lb.configure(&json!({
        "managed": true,
        "silent_mode": false,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 255,
                "mode": "Pulse (stays off)",
                "color_mode": [0, 128, 255]
            }
        },
        "lid_logo": {
            "enabled": true,
            "brightness": 255,
            "color": [0, 255, 255]
        }
    }))
    .expect("configure lid logo on");

    let reports = mock_hid.recorded_reports();
    assert!(reports
        .iter()
        .any(|(_, p)| p == &vec![0x1A, 0x03, 0x01, 0x04, 0, 0, 0, 0x01]));
    assert!(reports
        .iter()
        .any(|(_, p)| p == &vec![0x14, 0x03, 0x01, 0, 255, 255, 0, 0]));
    assert!(reports
        .iter()
        .any(|(_, p)| p == &vec![0x08, 0x23, 0x01, 0x01, 100, 0x01, 0, 0]));
    assert_eq!(
        *ec_calls.lock().unwrap_or_else(|e| e.into_inner()),
        vec![(true, RgbColor::new(0, 255, 255), 255)]
    );

    mock_hid.clear_reports();
    lb.configure(&json!({
        "managed": true,
        "silent_mode": false,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 255,
                "mode": "Pulse (stays off)",
                "color_mode": [0, 128, 255]
            }
        },
        "lid_logo": {
            "enabled": false,
            "brightness": 0,
            "color": [0, 0, 0]
        }
    }))
    .expect("configure lid logo off");

    let off_reports = mock_hid.recorded_reports();
    assert!(off_reports
        .iter()
        .any(|(_, p)| p == &vec![0x12, 0x00, 0x03, 0, 0, 0, 0, 0]));
    assert!(off_reports
        .iter()
        .any(|(_, p)| p == &vec![0x1A, 0x03, 0x00, 0, 0, 0, 0, 0x01]));
    assert_eq!(
        ec_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied(),
        Some((false, RgbColor::BLACK, 0))
    );
}

#[test]
fn ite8233_zero_brightness_and_managed_false_teardown() {
    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
        path: "/dev/hidraw0".to_string(),
    }]));
    let ec_power: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_power_cb = Arc::clone(&ec_power);
    let ec_logo: Arc<Mutex<Vec<(bool, RgbColor, u8)>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_logo_cb = Arc::clone(&ec_logo);

    let transport = Arc::new(
        UniwillHidTransport::new(Arc::clone(&mock_hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |en| {
                ec_power_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(en);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(move |en, rgb, br| {
                ec_logo_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((en, rgb, br));
                Ok(())
            })),
    );

    // 1. write_lightbar_brightness(0) on 048D:7001 sends full 4-packet power-off sequence + EC power off.
    transport.write_lightbar_brightness(0).expect("8233 off");
    let off_br = mock_hid.recorded_reports();
    assert_eq!(off_br.len(), 4);
    assert_eq!(off_br[0].1, vec![0x12, 0x00, 0x03, 0, 0, 0, 0, 0]);
    assert_eq!(off_br[1].1, vec![0x08, 0x05, 0, 0, 0, 0, 0, 0]);
    assert_eq!(off_br[2].1, vec![0x08, 0x01, 0x02, 0, 0, 0, 0, 0]);
    assert_eq!(off_br[3].1, vec![0x1A, 0x02, 0x00, 0, 0, 0, 0, 0x01]);
    assert_eq!(
        *ec_power.lock().unwrap_or_else(|e| e.into_inner()),
        vec![false]
    );

    // 2. managed: true -> false tears down both lid logo and front lightbar.
    let mut lb = LightbarController::new(Arc::clone(&transport) as _);
    lb.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "lid_logo": {
            "enabled": true,
            "brightness": 255,
            "color": [0, 200, 255]
        }
    }))
    .expect("enable managed with lid logo");

    mock_hid.clear_reports();
    lb.configure(&json!({ "managed": false }))
        .expect("disable managed");
    let teardown = mock_hid.recorded_reports();
    assert!(teardown
        .iter()
        .any(|(_, p)| p == &vec![0x12, 0x00, 0x03, 0, 0, 0, 0, 0]));
    assert!(teardown
        .iter()
        .any(|(_, p)| p == &vec![0x1A, 0x03, 0x00, 0, 0, 0, 0, 0x01]));
    assert!(teardown
        .iter()
        .any(|(_, p)| p == &vec![0x14, 0x02, 0x01, 0, 0, 0, 0, 0]));
    assert_eq!(
        ec_logo
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied(),
        Some((false, RgbColor::BLACK, 0))
    );
}

#[test]
fn ite7000_five_zone_disabled_lid_logo_stays_off_after_configure_and_animation() {
    let mock_hid = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw0".to_string(),
    }]));
    let transport = Arc::new(UniwillHidTransport::new(Arc::clone(&mock_hid) as _));
    let mut lb = LightbarController::new(Arc::clone(&transport) as _);

    mock_hid.clear_reports();
    lb.configure(&json!({
        "managed": true,
        "silent_mode": false,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 255,
                "mode": "Pulse (stays on)",
                "color_mode": [10, 20, 30]
            }
        },
        "lid_logo": {
            "enabled": false,
            "brightness": 0,
            "color": [0, 0, 0]
        }
    }))
    .expect("configure 5-zone with disabled lid logo");

    // On 048D:7000, front lightbar writes only target hinge (flag=1) and base (flag=2), never logo (flag=3),
    // and lid_logo disabled while front lightbar is active emits 0x08 0x01 0x03 (0x08 0x05 only when front is off).
    let cfg_reports = mock_hid.recorded_reports();
    assert!(
        cfg_reports
            .iter()
            .any(|(_, p)| p == &vec![0x08, 0x01, 0x03, 0, 0, 0, 0, 0]),
        "disabled lid_logo must turn off logo zone 3"
    );
    assert!(
        !cfg_reports
            .iter()
            .any(|(_, p)| p.len() >= 2 && p[0] == 0x14 && p[1] == 0x03),
        "front lightbar color must not write logo zone 3"
    );

    mock_hid.clear_reports();
    assert!(lb.trigger(true));
    lb.advance(LightbarAnimation::Pulse.duration_ms());
    let anim_reports = mock_hid.recorded_reports();
    assert!(
        !anim_reports
            .iter()
            .any(|(_, p)| p.len() >= 2 && p[0] == 0x14 && p[1] == 0x03),
        "front lightbar animation must never touch logo zone 3"
    );
}

#[test]
fn lightbar_and_keyboard_cache_and_retry_once_after_usb_reenumeration() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use ucc_lighting::hid_transport::{
        EcLidLogoHook, HidDeviceInfo, HidDeviceTransport, UniwillHidTransport,
        ITE_KEYBOARD_PRODUCT_ID, ITE_LIGHTBAR_PRODUCT_ID_4ZONE, ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        ITE_VENDOR_ID,
    };
    use ucc_lighting::{LightingError, LightingTransport, RgbColor};

    struct ReenumHidTransport {
        reenumerated: AtomicBool,
        enum_calls: AtomicUsize,
        lightbar_pid: u16,
    }

    impl ReenumHidTransport {
        fn new(lightbar_pid: u16) -> Self {
            Self {
                reenumerated: AtomicBool::new(false),
                enum_calls: AtomicUsize::new(0),
                lightbar_pid,
            }
        }
        fn active_kbd_path(&self) -> &'static str {
            if self.reenumerated.load(Ordering::SeqCst) {
                "/dev/hidraw12"
            } else {
                "/dev/hidraw2"
            }
        }
        fn active_lb_path(&self) -> &'static str {
            if self.reenumerated.load(Ordering::SeqCst) {
                "/dev/hidraw13"
            } else {
                "/dev/hidraw3"
            }
        }
    }

    impl HidDeviceTransport for ReenumHidTransport {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            self.enum_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: ITE_KEYBOARD_PRODUCT_ID,
                    path: self.active_kbd_path().to_string(),
                },
                HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: self.lightbar_pid,
                    path: self.active_lb_path().to_string(),
                },
            ])
        }

        fn send_feature_report(&self, path: &str, _report: &[u8]) -> Result<(), LightingError> {
            if path == self.active_kbd_path() || path == self.active_lb_path() {
                Ok(())
            } else {
                Err(LightingError::WriteFailed(format!("stale path {path}")))
            }
        }

        fn send_output_report(&self, path: &str, _report: &[u8]) -> Result<(), LightingError> {
            if path == self.active_kbd_path() {
                Ok(())
            } else {
                Err(LightingError::WriteFailed(format!("stale path {path}")))
            }
        }

        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }

        fn sleep_protocol_delay(&self, _duration: std::time::Duration) {}
    }

    // 5-zone lightbar + keyboard
    let hid = Arc::new(ReenumHidTransport::new(ITE_LIGHTBAR_PRODUCT_ID_5ZONE));
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _);
    transport.detect_keyboard().expect("detect kbd");
    transport.detect_lightbar().expect("detect lb");
    let after_detect = hid.enum_calls.load(Ordering::SeqCst);

    // Steady-state calls must hit caches with zero extra enumerations.
    assert!(transport.has_lid_logo().expect("has_lid_logo"));
    transport
        .write_lightbar_brightness(128)
        .expect("lb brightness");
    transport
        .write_lightbar_zones(&[RgbColor::new(1, 2, 3); 3])
        .expect("lb zones");
    transport
        .write_lid_logo_color(RgbColor::new(10, 20, 30))
        .expect("lid logo color");
    transport
        .write_lid_logo(true, RgbColor::new(10, 20, 30), 200)
        .expect("lid logo");
    assert_eq!(hid.enum_calls.load(Ordering::SeqCst), after_detect);

    // Simulate post-resume USB re-enumeration: cached paths go stale, retry-once must succeed!
    hid.reenumerated.store(true, Ordering::SeqCst);
    transport
        .write_keyboard_brightness(200)
        .expect("kbd brightness retry-once");
    transport
        .write_keyboard_zones(&[RgbColor::new(10, 20, 30); 4])
        .expect("kbd zones after re-cache");
    transport
        .write_lightbar_brightness(180)
        .expect("lb brightness retry-once");

    // 4-zone + EC lid logo hook also retries once after re-enumeration
    let hid4 = Arc::new(ReenumHidTransport::new(ITE_LIGHTBAR_PRODUCT_ID_4ZONE));
    let ec_logo: EcLidLogoHook = Arc::new(|_, _, _| Ok(()));
    let transport4 =
        UniwillHidTransport::new(Arc::clone(&hid4) as _).with_ec_lid_logo_hook(ec_logo);
    transport4.detect_lightbar().expect("detect lb4");
    hid4.reenumerated.store(true, Ordering::SeqCst);
    transport4
        .write_lid_logo(true, RgbColor::new(50, 60, 70), 255)
        .expect("4-zone lid logo retry-once");
}

#[test]
fn lightbar_glint_prevention_and_animation_error_resilience() {
    use serde_json::json;
    use ucc_lighting::{
        LightbarCapabilities, LightbarController, LightingOp, MockLightingTransport,
    };

    let mock = Arc::new(MockLightingTransport::new());
    mock.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));
    let mut lb = LightbarController::new(Arc::clone(&mock) as _);
    lb.configure(&json!({
        "managed": true,
        "welcome_anim": false,
        "power_settings": {
            "ac": {
                "enabled": true,
                "brightness_val": 160,
                "mode": "Pulse (stays on)",
                "color_mode": [100, 150, 200]
            }
        }
    }))
    .expect("configure");

    // Triggering Pulse with unchanged brightness must NOT rewrite brightness (glint fix).
    mock.clear_ops();
    assert!(lb.trigger(true));
    assert!(
        !mock
            .ops()
            .iter()
            .any(|op| matches!(op, LightingOp::WriteLightbarBrightness(_))),
        "trigger must skip redundant brightness write"
    );

    // 4 transient HID errors during animation must NOT kill Pulse.
    mock.set_fail_on_lightbar_write(true);
    for step in 1..=4 {
        lb.advance(step * 150);
        assert!(
            lb.is_animating(),
            "animation should survive transient error #{step}"
        );
    }

    // A successful frame resets the consecutive error counter.
    mock.set_fail_on_lightbar_write(false);
    lb.advance(750);
    assert!(lb.is_animating());

    // 5 consecutive errors must cleanly stop the animation.
    mock.set_fail_on_lightbar_write(true);
    for step in 1..=5 {
        lb.advance(750 + step * 120);
    }
    assert!(
        !lb.is_animating(),
        "animation should stop after 5 consecutive write failures"
    );

    // on_resume resets brightness cache so brightness IS written again on resume.
    mock.set_fail_on_lightbar_write(false);
    mock.clear_ops();
    lb.on_resume().expect("on_resume");
    assert!(
        mock.ops()
            .iter()
            .any(|op| matches!(op, LightingOp::WriteLightbarBrightness(160))),
        "on_resume must re-apply brightness"
    );
}

#[test]
fn w16_05_cross_subsystem_reenum_invalidates_peer_without_ping_pong() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use ucc_lighting::HidDeviceTransport;

    struct DualReenumHid {
        reenumerated: AtomicBool,
        enum_calls: AtomicUsize,
        written_paths: Mutex<Vec<String>>,
    }

    impl DualReenumHid {
        fn kbd_path(&self) -> &'static str {
            if self.reenumerated.load(Ordering::SeqCst) {
                "/dev/hidraw10"
            } else {
                "/dev/hidraw1"
            }
        }
        fn lb_path(&self) -> &'static str {
            if self.reenumerated.load(Ordering::SeqCst) {
                "/dev/hidraw11"
            } else {
                "/dev/hidraw2"
            }
        }
    }

    impl HidDeviceTransport for DualReenumHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            self.enum_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: ITE_KEYBOARD_PRODUCT_ID,
                    path: self.kbd_path().to_string(),
                },
                HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
                    path: self.lb_path().to_string(),
                },
            ])
        }
        fn send_feature_report(&self, path: &str, _report: &[u8]) -> Result<(), LightingError> {
            self.written_paths.lock().unwrap().push(path.to_string());
            if path == self.kbd_path() || path == self.lb_path() {
                Ok(())
            } else {
                Err(LightingError::WriteFailed(format!("stale path {path}")))
            }
        }
        fn send_output_report(&self, path: &str, _report: &[u8]) -> Result<(), LightingError> {
            self.written_paths.lock().unwrap().push(path.to_string());
            if path == self.kbd_path() {
                Ok(())
            } else {
                Err(LightingError::WriteFailed(format!("stale path {path}")))
            }
        }
        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }
    }

    let hid = Arc::new(DualReenumHid {
        reenumerated: AtomicBool::new(false),
        enum_calls: AtomicUsize::new(0),
        written_paths: Mutex::new(Vec::new()),
    });
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _);
    transport.detect_keyboard().expect("detect kbd");
    transport.detect_lightbar().expect("detect lb");
    let after_detect = hid.enum_calls.load(Ordering::SeqCst);

    // Alternating keyboard and lightbar writes in steady state must NOT ping-pong re-enumerations.
    transport.write_keyboard_brightness(128).expect("kbd 1");
    transport.write_lightbar_brightness(128).expect("lb 1");
    transport.write_keyboard_brightness(200).expect("kbd 2");
    transport.write_lightbar_brightness(200).expect("lb 2");
    assert_eq!(
        hid.enum_calls.load(Ordering::SeqCst),
        after_detect,
        "alternating kbd/lb writes must not ping-pong enumerate_devices()"
    );

    // Simulate replug: lightbar write triggers retry re-enumeration, updating snapshot to hidraw10/11.
    hid.reenumerated.store(true, Ordering::SeqCst);
    hid.written_paths.lock().unwrap().clear();
    transport
        .write_lightbar_brightness(150)
        .expect("lb replug retry");
    let after_lb_retry = hid.enum_calls.load(Ordering::SeqCst);
    assert_eq!(after_lb_retry, after_detect + 1);

    // Next keyboard write must adopt /dev/hidraw10 directly from the latest snapshot
    // WITHOUT writing to stale /dev/hidraw1 and WITHOUT calling enumerate_devices() again!
    hid.written_paths.lock().unwrap().clear();
    transport
        .write_keyboard_brightness(180)
        .expect("kbd adopts new path");
    assert_eq!(hid.enum_calls.load(Ordering::SeqCst), after_lb_retry);
    let paths = hid.written_paths.lock().unwrap().clone();
    assert!(
        paths.iter().all(|p| p == "/dev/hidraw10"),
        "keyboard must write directly to new /dev/hidraw10, got {paths:?}"
    );
}

#[test]
fn w16_06_ite7001_lid_logo_off_zone2_restore_error_rolls_back_ec_power() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_lighting::HidDeviceTransport;

    struct FailZone2RestoreHid {
        fail_zone2_on: AtomicBool,
    }
    impl HidDeviceTransport for FailZone2RestoreHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            Ok(vec![HidDeviceInfo {
                vendor_id: ITE_VENDOR_ID,
                product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
                path: "/dev/hidraw0".to_string(),
            }])
        }
        fn send_feature_report(&self, _path: &str, report: &[u8]) -> Result<(), LightingError> {
            // 0x1A 0x02 ... is Zone 2 power-on during restore after Zone 3 off
            if self.fail_zone2_on.load(Ordering::SeqCst)
                && report.len() >= 2
                && report[0] == 0x1A
                && report[1] == 0x02
            {
                return Err(LightingError::WriteFailed("zone2 restore failed".into()));
            }
            Ok(())
        }
        fn get_feature_report(&self, _path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            Ok(vec![0u8; len])
        }
    }

    let hid = Arc::new(FailZone2RestoreHid {
        fail_zone2_on: AtomicBool::new(false),
    });
    let ec_power_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_cb = Arc::clone(&ec_power_events);
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
        .with_ec_lightbar_power_hook(Arc::new(move |enabled| {
            ec_cb.lock().unwrap().push(enabled);
            Ok(())
        }))
        .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

    // Turn on front lightbar (Zone 2) so cached_7001_zone2_colors + brightness are active.
    transport
        .write_lightbar_color(RgbColor::new(10, 20, 30))
        .expect("zone2 on");
    transport.write_lightbar_brightness(200).expect("zone2 br");

    // Now fail Zone 2 power-on during lid-logo OFF restore; EC power rail must roll back to false.
    ec_power_events.lock().unwrap().clear();
    hid.fail_zone2_on.store(true, Ordering::SeqCst);
    let err = transport.write_lid_logo(false, RgbColor::new(0, 0, 0), 0);
    assert!(err.is_err());
    let events = ec_power_events.lock().unwrap().clone();
    assert_eq!(
        events,
        vec![false, true, false],
        "EC power rail must roll back to false when Zone 2 restore fails after lid-logo off"
    );
}

#[test]
fn rc008_048d_7000_zones_and_color_at_zero_brightness_do_not_block_subsequent_ec_power_off() {
    let mock_7000 = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw-rc008".into(),
    }]));
    let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_events_hook = Arc::clone(&ec_events);
    let hook: EcLightbarPowerHook = Arc::new(move |on| {
        ec_events_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(on);
        Ok(())
    });
    let transport_7000 =
        UniwillHidTransport::new(Arc::clone(&mock_7000) as _).with_ec_lightbar_power_hook(hook);

    // Establish brightness == 0 (EC rail off).
    transport_7000
        .write_lightbar_brightness(0)
        .expect("bright 0");
    // Stage 3 non-black zones while brightness == 0 (no 0x08 apply is sent).
    transport_7000
        .write_lightbar_zones(&[
            RgbColor::new(255, 0, 0),
            RgbColor::new(0, 255, 0),
            RgbColor::WHITE,
        ])
        .expect("stage 3 zones at brightness 0");
    // Subsequent brightness(0) must still emit stop_fx (0x08 0x05) and power EC rail OFF.
    mock_7000.clear_reports();
    ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    transport_7000
        .write_lightbar_brightness(0)
        .expect("brightness 0 after staged zones");
    let reports = mock_7000.recorded_reports();
    assert!(
        reports
            .iter()
            .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
        "brightness(0) after staging zones at level 0 must emit stop_fx"
    );
    assert_eq!(
        *ec_events.lock().unwrap_or_else(|e| e.into_inner()),
        vec![false],
        "EC rail must power off after brightness(0) when zones were only staged at level 0"
    );

    // Equivalently, staging write_lightbar_color at brightness 0 must not block write_lid_logo(off).
    transport_7000
        .write_lightbar_color(RgbColor::new(255, 0, 0))
        .expect("stage color at brightness 0");
    mock_7000.clear_reports();
    ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    transport_7000
        .write_lid_logo(false, RgbColor::BLACK, 0)
        .expect("lid logo off after staged color");
    let reports2 = mock_7000.recorded_reports();
    assert!(
        reports2
            .iter()
            .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
        "write_lid_logo(off) after staging color at level 0 must emit stop_fx"
    );
    assert_eq!(
        *ec_events.lock().unwrap_or_else(|e| e.into_inner()),
        vec![false],
        "EC rail must power off after write_lid_logo(off)"
    );
}

#[test]
fn rc012_048d_7000_zones_at_zero_brightness_preserves_independent_lid_logo_active() {
    let mock_7000 = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw-rc012".into(),
    }]));
    let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_events_hook = Arc::clone(&ec_events);
    let hook: EcLightbarPowerHook = Arc::new(move |on| {
        ec_events_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(on);
        Ok(())
    });
    let transport_7000 =
        UniwillHidTransport::new(Arc::clone(&mock_7000) as _).with_ec_lightbar_power_hook(hook);

    // Light up the lid logo independently, then set front brightness to 0.
    transport_7000
        .write_lid_logo_color(RgbColor::WHITE)
        .expect("lid logo on");
    transport_7000
        .write_lightbar_brightness(0)
        .expect("front brightness 0 while logo active");

    // Stage 3 zones with Logo = BLACK while front brightness == 0 (no 0x08 sent).
    // Must NOT clear lid_logo_active.
    transport_7000
        .write_lightbar_zones(&[
            RgbColor::new(255, 0, 0),
            RgbColor::new(0, 255, 0),
            RgbColor::BLACK,
        ])
        .expect("stage zones with black logo at level 0");

    // A subsequent brightness(0) must NOT emit stop_fx (0x08 0x05) or cut EC rail
    // because the lid logo is still physically lit.
    mock_7000.clear_reports();
    ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    transport_7000
        .write_lightbar_brightness(0)
        .expect("brightness 0 must preserve lit lid logo");
    let reports = mock_7000.recorded_reports();
    assert!(
        !reports
            .iter()
            .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
        "brightness(0) must not emit stop_fx while lid logo remains active"
    );
    assert!(
        ec_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "EC rail must stay powered while lid logo remains active"
    );
}

#[test]
fn rc018_transient_retry_preserves_active_state_for_black_writes_and_lid_logo_off() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailOnceHid {
        inner: Arc<MockHidTransport>,
        fail_next_send: AtomicBool,
    }
    impl HidDeviceTransport for FailOnceHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            self.inner.enumerate_devices()
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            if self.fail_next_send.swap(false, Ordering::AcqRel) {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "transient EAGAIN",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
        vendor_id: ITE_VENDOR_ID,
        product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
        path: "/dev/hidraw7000_rc019".to_string(),
    }]));
    inner.set_feature_response(
        "/dev/hidraw7000_rc019",
        0xA2,
        vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0],
    );
    let hid = Arc::new(FailOnceHid {
        inner: Arc::clone(&inner),
        fail_next_send: AtomicBool::new(false),
    });
    let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ec_events_hook = Arc::clone(&ec_events);
    let transport = UniwillHidTransport::new(Arc::clone(&hid) as _).with_ec_lightbar_power_hook(
        Arc::new(move |on| {
            ec_events_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(on);
            Ok(())
        }),
    );

    // 1. Light up front lightbar via write_lightbar_color (cached_brightness stays None)
    //    and lid logo via write_lid_logo(true, ...).
    transport
        .write_lightbar_color(RgbColor::new(0, 128, 255))
        .expect("front lightbar on");
    transport
        .write_lid_logo(true, RgbColor::WHITE, 200)
        .expect("lid logo on");

    // 2. Inject a transient failure on attempt 1 of write_lid_logo(false, ...).
    //    Retry must still see front lightbar as active -> no stop_fx (0x08 0x05), no EC rail cut.
    inner.clear_reports();
    ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    hid.fail_next_send.store(true, Ordering::Release);
    transport
        .write_lid_logo(false, RgbColor::BLACK, 0)
        .expect("lid logo off succeeds on retry");
    let reports = inner.recorded_reports();
    assert!(
        !reports
            .iter()
            .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
        "lid logo off retry must not emit global stop_fx while front lightbar is active"
    );
    assert!(
        !ec_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&false),
        "lid logo off retry must not cut EC rail while front lightbar is active"
    );

    // 3. WITHOUT re-lighting the front lightbar, inject a transient failure on attempt 1 of
    //    write_lightbar_color(RgbColor::BLACK). Because step 2 preserved lightbar_7000_active_zones
    //    across its same-device transient retry, step 3 must still emit 0x08 apply packets.
    inner.clear_reports();
    hid.fail_next_send.store(true, Ordering::Release);
    transport
        .write_lightbar_color(RgbColor::BLACK)
        .expect("black write succeeds on retry");
    let black_reports = inner.recorded_reports();
    assert!(
        black_reports.iter().any(|(_, r)| r.first() == Some(&0x08)),
        "write_lightbar_color(BLACK) retry must still emit 0x08 apply to turn off active zones"
    );
}

/// RC-022 regression: when the front lightbar is active without an explicit
/// `write_lightbar_brightness` call (`cached_brightness == None`), a non-same-device
/// retry (USB path change causing `state.invalidate()`) followed by attempt-2 failure
/// must not cut the shared `0x0748` EC power rail in `write_lid_logo_color` (`048D:7000`)
/// or `write_lid_logo(true, ...)` (`048D:7001`).
#[test]
fn rc022_failed_retry_after_path_change_preserves_ec_rail_while_front_active() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct PathSwitchFailHid {
        inner: Arc<MockHidTransport>,
        switched_path: String,
        product_id: u16,
        fail_remaining: AtomicUsize,
        switched: AtomicBool,
    }
    impl HidDeviceTransport for PathSwitchFailHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            if self.switched.load(Ordering::Acquire) {
                Ok(vec![HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: self.product_id,
                    path: self.switched_path.clone(),
                }])
            } else {
                self.inner.enumerate_devices()
            }
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            let rem = self.fail_remaining.load(Ordering::Acquire);
            if rem > 0 && data.first() != Some(&0xA2) {
                self.fail_remaining.fetch_sub(1, Ordering::AcqRel);
                self.switched.store(true, Ordering::Release);
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "USB re-enumeration failure",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    // 1. 048D:7000: write_lid_logo_color rollback after path-change invalidation
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: "/dev/hidraw7000_rc022_a".to_string(),
        }]));
        for p in ["/dev/hidraw7000_rc022_a", "/dev/hidraw7000_rc022_b"] {
            inner.set_feature_response(p, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
        }
        let hid = Arc::new(PathSwitchFailHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7000_rc022_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }));

        transport
            .write_lightbar_color(RgbColor::new(0, 200, 255))
            .expect("front lightbar on");
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();

        // Fail both attempt 1 (triggering path switch + state.invalidate()) and attempt 2.
        hid.fail_remaining.store(2, Ordering::Release);
        let err = transport.write_lid_logo_color(RgbColor::WHITE);
        assert!(
            err.is_err(),
            "write_lid_logo_color must fail when both attempts error"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7000 rollback after path-change invalidation must not cut EC rail while front lightbar is active"
        );
    }

    // 2. 048D:7001: write_lid_logo(true, ...) rollback after path-change invalidation
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc022_a".to_string(),
        }]));
        let hid = Arc::new(PathSwitchFailHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7001_rc022_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        transport
            .write_lightbar_color(RgbColor::new(255, 64, 0))
            .expect("front lightbar on");
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();

        // Fail both attempt 1 (triggering path switch + state.invalidate()) and attempt 2.
        hid.fail_remaining.store(2, Ordering::Release);
        let err = transport.write_lid_logo(true, RgbColor::WHITE, 200);
        assert!(
            err.is_err(),
            "write_lid_logo must fail when both attempts error"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7001 rollback after path-change invalidation must not cut EC rail while front lightbar is active"
        );
    }
}

/// RC-024 regression: a partial `write_lightbar_zones` update that retries across
/// `state.invalidate()` (USB path change) must preserve untouched active front zones
/// on `048D:7000` (never cutting the EC rail while `Base` remains lit) and untouched
/// trailing Zone 2 colors on `048D:7001`.
#[test]
fn rc024_partial_zone_write_after_invalidation_preserves_untouched_zones() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct PathSwitchOnceHid {
        inner: Arc<MockHidTransport>,
        switched_path: String,
        product_id: u16,
        fail_remaining: AtomicUsize,
        switched: AtomicBool,
    }
    impl HidDeviceTransport for PathSwitchOnceHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            if self.switched.load(Ordering::Acquire) {
                Ok(vec![HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: self.product_id,
                    path: self.switched_path.clone(),
                }])
            } else {
                self.inner.enumerate_devices()
            }
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            let rem = self.fail_remaining.load(Ordering::Acquire);
            if rem > 0 && data.first() != Some(&0xA2) {
                self.fail_remaining.fetch_sub(1, Ordering::AcqRel);
                self.switched.store(true, Ordering::Release);
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "USB re-enumeration",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    // 1. 048D:7000 (Hinge + Base): turn both on, then turn only Hinge BLACK with retry invalidation.
    //    Base remains lit -> EC power rail MUST NOT be cut.
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: "/dev/hidraw7000_rc024_a".to_string(),
        }]));
        for p in ["/dev/hidraw7000_rc024_a", "/dev/hidraw7000_rc024_b"] {
            // Topology 0x06 => Hinge + Base (2 front zones)
            inner.set_feature_response(p, 0xA2, vec![0xA2, 0x06, 0, 0, 0, 0, 0, 0]);
        }
        let hid = Arc::new(PathSwitchOnceHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7000_rc024_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }));

        transport
            .write_lightbar_zones(&[RgbColor::new(255, 0, 0), RgbColor::new(0, 0, 255)])
            .expect("both Hinge and Base lit");
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();

        // Fail attempt 1 -> path switches + state.invalidate() -> attempt 2 succeeds.
        hid.fail_remaining.store(1, Ordering::Release);
        transport
            .write_lightbar_zones(&[RgbColor::BLACK])
            .expect("partial Hinge off succeeds on retry");
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7000 partial zone BLACK write after invalidation must not cut EC rail while Base is still lit"
        );
    }

    // 2. 048D:7001: set all 4 front zones, update only slot 0 with retry invalidation, then
    //    turn lid logo off -> Zone 2 restore must still emit the untouched non-black slot 3 color.
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc024_a".to_string(),
        }]));
        let hid = Arc::new(PathSwitchOnceHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7001_rc024_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        let blue = RgbColor::new(0, 0, 255);
        transport
            .write_lightbar_zones(&[blue, blue, blue, blue])
            .expect("all 4 zones blue");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("lid logo on");

        hid.fail_remaining.store(1, Ordering::Release);
        transport
            .write_lightbar_zones(&[RgbColor::BLACK])
            .expect("partial slot 0 BLACK succeeds on retry");

        inner.clear_reports();
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("lid logo off restores Zone 2");
        let reports = inner.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, r)| r == &vec![0x14, 0x02, 0x04, 0, 0, 255, 0, 0]),
            "048D:7001 Zone 2 restore must preserve untouched slot 4 color across retry invalidation"
        );
    }
}

/// RC-025 regression: after `with_cached_device_retry` invalidates lightbar state on attempt 1
/// (USB path change) and attempt 2 succeeds, untouched sibling zone state must be restored:
/// - `048D:7001` `write_lightbar_brightness(>0)` and `write_lid_logo(true, ...)` preserve Zone 2
///   power and cached colors so a subsequent `write_lid_logo(false, ...)` restores Zone 2 instead
///   of cutting the EC rail.
/// - `048D:7000` `write_lid_logo(true/false, ...)` and `write_lid_logo_color(...)` preserve active
///   front zones so a subsequent logo-off call never emits `stop_fx` or cuts the EC rail.
#[test]
fn rc025_retry_invalidation_preserves_untouched_sibling_state() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct PathSwitchOnceHid {
        inner: Arc<MockHidTransport>,
        switched_path: String,
        product_id: u16,
        fail_remaining: AtomicUsize,
        switched: AtomicBool,
    }
    impl HidDeviceTransport for PathSwitchOnceHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            if self.switched.load(Ordering::Acquire) {
                Ok(vec![HidDeviceInfo {
                    vendor_id: ITE_VENDOR_ID,
                    product_id: self.product_id,
                    path: self.switched_path.clone(),
                }])
            } else {
                self.inner.enumerate_devices()
            }
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            let rem = self.fail_remaining.load(Ordering::Acquire);
            if rem > 0 && data.first() != Some(&0xA2) {
                self.fail_remaining.fetch_sub(1, Ordering::AcqRel);
                self.switched.store(true, Ordering::Release);
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "USB re-enumeration",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    // 1. 048D:7001 write_lightbar_brightness(>0) across retry invalidation preserves Zone 2 colors.
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc025_br_a".to_string(),
        }]));
        let hid = Arc::new(PathSwitchOnceHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7001_rc025_br_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        let cyan = RgbColor::new(0, 200, 255);
        transport.write_lightbar_color(cyan).expect("zone2 cyan on");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("lid logo on");

        hid.fail_remaining.store(1, Ordering::Release);
        transport
            .write_lightbar_brightness(180)
            .expect("brightness succeeds on retry");

        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("lid logo off restores Zone 2");
        let reports = inner.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, r)| r == &vec![0x14, 0x02, 0x01, 0, 200, 255, 0, 0]),
            "048D:7001 write_lightbar_brightness retry must preserve cached Zone 2 colors"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7001 lid logo off must not cut EC rail after write_lightbar_brightness retry"
        );
    }

    // 2. 048D:7001 write_lid_logo(true, ...) across retry invalidation preserves Zone 2 power & colors.
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc025_logo_a".to_string(),
        }]));
        let hid = Arc::new(PathSwitchOnceHid {
            inner: Arc::clone(&inner),
            switched_path: "/dev/hidraw7001_rc025_logo_b".to_string(),
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        let green = RgbColor::new(0, 255, 64);
        transport
            .write_lightbar_color(green)
            .expect("zone2 green on");

        hid.fail_remaining.store(1, Ordering::Release);
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("lid logo on succeeds on retry");

        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("lid logo off restores Zone 2");
        let reports = inner.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, r)| r == &vec![0x14, 0x02, 0x01, 0, 255, 64, 0, 0]),
            "048D:7001 write_lid_logo(true) retry must preserve Zone 2 power and colors"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7001 lid logo off must not cut EC rail after write_lid_logo(true) retry"
        );
    }

    // 3. 048D:7000 write_lid_logo & write_lid_logo_color across retry invalidation preserve active front zones.
    for use_logo_color_api in [false, true] {
        let suffix = if use_logo_color_api { "color" } else { "logo" };
        let path_a = format!("/dev/hidraw7000_rc025_{suffix}_a");
        let path_b = format!("/dev/hidraw7000_rc025_{suffix}_b");
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path_a.clone(),
        }]));
        for p in [&path_a, &path_b] {
            // Topology 0x04 => Hinge + Base + Logo (Ite7000ZoneMask::ALL)
            inner.set_feature_response(p, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
        }
        let hid = Arc::new(PathSwitchOnceHid {
            inner: Arc::clone(&inner),
            switched_path: path_b,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            fail_remaining: AtomicUsize::new(0),
            switched: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }));

        // Light front zones (cached_brightness stays None).
        transport
            .write_lightbar_zones(&[RgbColor::new(255, 0, 0), RgbColor::new(0, 0, 255)])
            .expect("front zones lit");

        // Turn lid logo ON with retry invalidation.
        hid.fail_remaining.store(1, Ordering::Release);
        if use_logo_color_api {
            transport
                .write_lid_logo_color(RgbColor::WHITE)
                .expect("write_lid_logo_color(WHITE) succeeds on retry");
        } else {
            transport
                .write_lid_logo(true, RgbColor::WHITE, 200)
                .expect("write_lid_logo(true) succeeds on retry");
        }

        // Subsequent logo OFF must NOT emit stop_fx or cut EC rail while front zones remain lit.
        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if use_logo_color_api {
            transport
                .write_lid_logo_color(RgbColor::BLACK)
                .expect("write_lid_logo_color(BLACK) succeeds");
        } else {
            transport
                .write_lid_logo(false, RgbColor::BLACK, 0)
                .expect("write_lid_logo(false) succeeds");
        }
        let reports = inner.recorded_reports();
        assert!(
            !reports
                .iter()
                .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
            "048D:7000 logo off ({suffix}) must not emit stop_fx while front zones are lit"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7000 logo off ({suffix}) must not cut EC rail while front zones are lit"
        );
    }
}

/// RC-026 regression:
/// 1. When both attempts of `with_cached_device_retry` fail and trigger `state.invalidate()`,
///    logical sibling lightbar state (`lightbar_7000_active_zones`, `lightbar_7001_zone2_active`,
///    `cached_7001_zone2_colors`) must NOT be wiped.
/// 2. Re-calling `detect_lightbar()` when the exact same `(path, product_id)` device is still
///    attached must NOT wipe logical sibling lightbar state.
#[test]
fn rc026_failed_retry_and_same_device_detect_preserve_sibling_state() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailNHid {
        inner: Arc<MockHidTransport>,
        fail_remaining: AtomicUsize,
    }
    impl HidDeviceTransport for FailNHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            self.inner.enumerate_devices()
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            let rem = self.fail_remaining.load(Ordering::Acquire);
            if rem > 0 && data.first() != Some(&0xA2) {
                self.fail_remaining.fetch_sub(1, Ordering::AcqRel);
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "transient HID failure",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    // 1. 048D:7000: failed double-attempt lid-logo write + same-device detect_lightbar()
    {
        let path = "/dev/hidraw7000_rc026".to_string();
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_5ZONE,
            path: path.clone(),
        }]));
        inner.set_feature_response(&path, 0xA2, vec![0xA2, 0x04, 0, 0, 0, 0, 0, 0]);
        let hid = Arc::new(FailNHid {
            inner: Arc::clone(&inner),
            fail_remaining: AtomicUsize::new(0),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }));

        transport
            .write_lightbar_color(RgbColor::new(255, 0, 0))
            .expect("front lit");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("logo on");

        // Fail BOTH retry attempts of write_lid_logo(true, ...) -> with_cached_device_retry calls invalidate()
        hid.fail_remaining.store(2, Ordering::Release);
        assert!(transport
            .write_lid_logo(true, RgbColor::new(0, 0, 255), 255)
            .is_err());

        // Also re-run detect_lightbar() on the exact same device.
        assert!(transport.detect_lightbar().expect("detect").is_some());

        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("logo off succeeds");
        let reports = inner.recorded_reports();
        assert!(
            !reports
                .iter()
                .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
            "048D:7000 logo off must not emit stop_fx after failed retry or same-device detect_lightbar"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7000 logo off must not cut EC rail while front lightbar remains lit"
        );
    }

    // 2. 048D:7001: failed double-attempt lid-logo write + same-device detect_lightbar()
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc026".to_string(),
        }]));
        let hid = Arc::new(FailNHid {
            inner: Arc::clone(&inner),
            fail_remaining: AtomicUsize::new(0),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        let amber = RgbColor::new(255, 160, 0);
        transport
            .write_lightbar_zones(&[amber, amber, amber, amber])
            .expect("zone2 lit");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("logo on");

        // Fail BOTH retry attempts -> with_cached_device_retry calls invalidate()
        hid.fail_remaining.store(2, Ordering::Release);
        assert!(transport
            .write_lid_logo(true, RgbColor::new(0, 0, 255), 255)
            .is_err());

        // Re-run detect_lightbar() on the exact same device.
        assert!(transport.detect_lightbar().expect("detect").is_some());

        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("logo off restores Zone 2");
        let reports = inner.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, r)| r == &vec![0x14, 0x02, 0x01, 255, 160, 0, 0, 0]),
            "048D:7001 logo off must restore Zone 2 after failed retry and same-device detect_lightbar"
        );
        assert!(
            !ec_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&false),
            "048D:7001 logo off must not cut EC rail while Zone 2 is restored"
        );
    }
}

/// RC-028 regression:
/// 1. On `048D:7001`, staging non-black color at brightness 0 (`lb_level == 0`) must NOT set
///    `lightbar_7001_zone2_active = true`, so a subsequent failing write after same-device
///    `detect_lightbar()` rolls back the EC `0x0748` power rail cleanly instead of leaking it ON.
/// 2. External `set_lightbar_ec_power(false)` must clear `lid_logo_active` so subsequent
///    `write_lightbar_brightness(0)` still emits `stop_fx` and powers off `0x0748`.
#[test]
fn rc028_048d_7001_zero_brightness_staging_and_external_ec_off() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ToggleFailHid {
        inner: Arc<MockHidTransport>,
        fail_writes: AtomicBool,
    }
    impl HidDeviceTransport for ToggleFailHid {
        fn enumerate_devices(&self) -> Result<Vec<HidDeviceInfo>, LightingError> {
            self.inner.enumerate_devices()
        }
        fn send_feature_report(&self, path: &str, data: &[u8]) -> Result<(), LightingError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(LightingError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "injected write error",
                )));
            }
            self.inner.send_feature_report(path, data)
        }
        fn get_feature_report(&self, path: &str, len: usize) -> Result<Vec<u8>, LightingError> {
            self.inner.get_feature_report(path, len)
        }
    }

    // 1. 048D:7001 color staging at brightness 0 does not block EC rollback after detect_lightbar().
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc028".to_string(),
        }]));
        let hid = Arc::new(ToggleFailHid {
            inner: Arc::clone(&inner),
            fail_writes: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        transport.write_lightbar_brightness(0).expect("br 0");
        transport
            .write_lightbar_color(RgbColor::new(255, 0, 0))
            .expect("stage color at br 0");
        assert!(transport.detect_lightbar().expect("detect").is_some());

        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        hid.fail_writes.store(true, Ordering::Release);
        assert!(transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .is_err());
        let events = ec_events.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            events.last().copied(),
            Some(false),
            "failing write_lid_logo(true) after br=0 color staging must roll back EC rail to false; got {events:?}"
        );

        // Same check for write_lightbar_zones at brightness 0.
        hid.fail_writes.store(false, Ordering::Release);
        transport.write_lightbar_brightness(0).expect("br 0 zones");
        transport
            .write_lightbar_zones(&[
                RgbColor::new(255, 0, 0),
                RgbColor::new(0, 255, 0),
                RgbColor::new(0, 0, 255),
                RgbColor::new(255, 255, 0),
            ])
            .expect("stage zones at br 0");
        assert!(transport.detect_lightbar().expect("detect zones").is_some());

        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        hid.fail_writes.store(true, Ordering::Release);
        assert!(transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .is_err());
        let events = ec_events.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            events.last().copied(),
            Some(false),
            "failing write_lid_logo(true) after br=0 zones staging must roll back EC rail to false; got {events:?}"
        );
    }

    // 2. External set_lightbar_ec_power(false) clears lid_logo_active.
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc028_ec".to_string(),
        }]));
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&inner) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("logo on");
        transport
            .set_lightbar_ec_power(false)
            .expect("external EC rail off");

        inner.clear_reports();
        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        transport.write_lightbar_brightness(0).expect("br 0");
        let reports = inner.recorded_reports();
        assert!(
            reports
                .iter()
                .any(|(_, r)| r == &vec![0x08, 0x05, 0x00, 0, 0, 0, 0, 0]),
            "write_lightbar_brightness(0) after external set_lightbar_ec_power(false) must emit stop_fx"
        );
        let ec_after = ec_events.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            ec_after.iter().all(|&on| !on),
            "write_lightbar_brightness(0) after external EC rail off must never re-enable 0x0748; got {ec_after:?}"
        );
    }

    // 3. 048D:7001 dark-Zone-2 lid-logo on/off cycle + failing write_lid_logo(true) must roll back
    //    the EC rail to false (direct RC-030 lightbar_7001_zone2_active invariant is verified in
    //    hid_transport::tests::rc030_048d_7001_lid_logo_on_does_not_promote_dark_zone2_active).
    {
        let inner = Arc::new(MockHidTransport::new(vec![HidDeviceInfo {
            vendor_id: ITE_VENDOR_ID,
            product_id: ITE_LIGHTBAR_PRODUCT_ID_4ZONE,
            path: "/dev/hidraw7001_rc030".to_string(),
        }]));
        let hid = Arc::new(ToggleFailHid {
            inner: Arc::clone(&inner),
            fail_writes: AtomicBool::new(false),
        });
        let ec_events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let ec_hook = Arc::clone(&ec_events);
        let transport = UniwillHidTransport::new(Arc::clone(&hid) as _)
            .with_ec_lightbar_power_hook(Arc::new(move |on| {
                ec_hook.lock().unwrap_or_else(|e| e.into_inner()).push(on);
                Ok(())
            }))
            .with_ec_lid_logo_hook(Arc::new(|_, _, _| Ok(())));

        transport.write_lightbar_brightness(0).expect("br 0");
        transport
            .write_lightbar_color(RgbColor::new(255, 0, 0))
            .expect("stage color at br 0");
        transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .expect("logo on");
        assert!(transport.detect_lightbar().expect("detect").is_some());
        transport
            .write_lid_logo(false, RgbColor::BLACK, 0)
            .expect("logo off");

        ec_events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        hid.fail_writes.store(true, Ordering::Release);
        assert!(transport
            .write_lid_logo(true, RgbColor::WHITE, 200)
            .is_err());
        let events = ec_events.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            events.last().copied(),
            Some(false),
            "failing write_lid_logo(true) after dark-Zone-2 logo cycle must roll back EC rail to false; got {events:?}"
        );
    }
}
