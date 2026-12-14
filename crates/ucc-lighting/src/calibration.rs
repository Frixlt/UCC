// SPDX-License-Identifier: GPL-3.0-or-later

//! ITE RGB keyboard LED vendor detection and `WKDColor` color calibration formulas.

use crate::transport::RgbColor;

/// ITE keyboard LED diode vendor identifier derived from EC RAM (`0x0742` / `0x073D`) or
/// HID firmware feature report `0xA2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IteLedVendor {
    LiteonGlossy = 0,
    Evergreen = 1,
    LiteonCieJp = 2,
    LiteonCieUsUk = 3,
    LiteonCloudy = 4,
    EvergreenCie = 5,
}

/// Hardware generation profile governing `WKDColor` calibration curves and preset overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IteKeyboardGeneration {
    Gen2ndMe,
    Gen2p1ndMe,
    Gen2p2ndMe,
    HidKeyboard3,
    FourZone { project_id: u8 },
}

/// Detects the LED vendor index from HID `0xA2` (`SetLEDVenorFromFirmware`) or EC `0x0742` / `0x073D`.
///
/// Mirrors the clean-room `WKDColor` priority: firmware `0xA2` overrides EC bitmasks when supplied
/// (`0x08` -> `EvergreenCie`, any other value -> `LiteonCieUsUk`).
pub fn detect_led_vendor(
    ec_0742: Option<u8>,
    ec_073d: Option<u8>,
    hid_a2: Option<u8>,
) -> IteLedVendor {
    if let Some(fw_vendor) = hid_a2 {
        return if fw_vendor == 0x08 {
            IteLedVendor::EvergreenCie
        } else {
            IteLedVendor::LiteonCieUsUk
        };
    }

    if let Some(flags) = ec_0742 {
        if (flags & 0x04) != 0 {
            return IteLedVendor::LiteonGlossy;
        }
        if (flags & 0x08) != 0 {
            return IteLedVendor::Evergreen;
        }
        if (flags & 0x40) != 0 {
            return IteLedVendor::LiteonCieJp;
        }
        if (flags & 0x80) != 0 {
            return IteLedVendor::LiteonCieUsUk;
        }
    }

    if ec_073d.is_some_and(|v| (v & 0x80) != 0) {
        return IteLedVendor::LiteonCloudy;
    }

    IteLedVendor::LiteonCloudy
}

#[inline]
const fn scale_channel(val: u8, num: u16) -> u8 {
    ((val as u16 * num) / 255) as u8
}

/// Applies OEM `WKDColor` channel scaling and preset color overrides for a target keyboard family.
pub fn calibrate_rgb_wkd(
    rgb: RgbColor,
    vendor: IteLedVendor,
    gen: IteKeyboardGeneration,
) -> RgbColor {
    let tuple = (rgb.r, rgb.g, rgb.b);
    let (r, g, b) = match gen {
        IteKeyboardGeneration::Gen2p1ndMe => match tuple {
            (255, 255, 255) => (255, 100, 80),
            (255, 165, 0) => (255, 30, 0),
            (255, 255, 0) => (255, 100, 0),
            (0, 255, 255) => (0, 100, 80),
            (139, 0, 255) => (255, 0, 80),
            (r, g, b) => (r, scale_channel(g, 100), scale_channel(b, 80)),
        },
        IteKeyboardGeneration::Gen2p2ndMe => {
            if vendor == IteLedVendor::EvergreenCie {
                match tuple {
                    (255, 165, 0) => (255, 25, 0),
                    (r, g, b) => (r, scale_channel(g, 70), scale_channel(b, 80)),
                }
            } else {
                match tuple {
                    (255, 165, 0) => (220, 30, 0),
                    (r, g, b) => (
                        scale_channel(r, 220),
                        scale_channel(g, 120),
                        scale_channel(b, 110),
                    ),
                }
            }
        }
        IteKeyboardGeneration::HidKeyboard3 => match tuple {
            (255, 255, 255) => (125, 255, 185),
            (255, 165, 0) => (255, 125, 0),
            (255, 255, 0) => (210, 255, 0),
            (0, 0, 255) => (0, 20, 255),
            (139, 0, 255) => (110, 0, 255),
            other => other,
        },
        IteKeyboardGeneration::Gen2ndMe => {
            let (r, g, b) = tuple;
            if g < 20 && r < b {
                (r, g, b)
            } else if r < 20 && b < g {
                (r, g, scale_channel(b, 200))
            } else {
                (r, scale_channel(g, 180), scale_channel(b, 200))
            }
        }
        IteKeyboardGeneration::FourZone { project_id } => {
            if project_id == 6 || project_id == 7 {
                match tuple {
                    (255, 165, 0) => (255, 60, 0),
                    (255, 255, 0) => (255, 120, 0),
                    (r, g, b) => (r, scale_channel(g, 120), scale_channel(b, 220)),
                }
            } else {
                match tuple {
                    (255, 100, 0) => (255, 40, 0),
                    (255, 165, 0) => (255, 70, 0),
                    (r, g, b) => (r, scale_channel(g, 100), scale_channel(b, 200)),
                }
            }
        }
    };
    RgbColor::new(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_led_vendor_from_firmware_and_ec() {
        assert_eq!(
            detect_led_vendor(Some(0x04), Some(0x80), Some(0x08)),
            IteLedVendor::EvergreenCie
        );
        assert_eq!(
            detect_led_vendor(Some(0x04), Some(0x80), Some(0x04)),
            IteLedVendor::LiteonCieUsUk
        );
        assert_eq!(
            detect_led_vendor(Some(0x04), None, None),
            IteLedVendor::LiteonGlossy
        );
        assert_eq!(
            detect_led_vendor(Some(0x08), None, None),
            IteLedVendor::Evergreen
        );
        assert_eq!(
            detect_led_vendor(Some(0x40), None, None),
            IteLedVendor::LiteonCieJp
        );
        assert_eq!(
            detect_led_vendor(Some(0x80), None, None),
            IteLedVendor::LiteonCieUsUk
        );
        assert_eq!(
            detect_led_vendor(Some(0x00), Some(0x80), None),
            IteLedVendor::LiteonCloudy
        );
        assert_eq!(
            detect_led_vendor(None, None, None),
            IteLedVendor::LiteonCloudy
        );
    }

    #[test]
    fn calibrates_presets_and_linear_channels_accurately() {
        let white = RgbColor::new(255, 255, 255);
        let orange = RgbColor::new(255, 165, 0);
        let custom = RgbColor::new(255, 255, 255);

        assert_eq!(
            calibrate_rgb_wkd(
                white,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2p1ndMe
            ),
            RgbColor::new(255, 100, 80)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                orange,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2p1ndMe
            ),
            RgbColor::new(255, 30, 0)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(255, 128, 128),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2p1ndMe
            ),
            RgbColor::new(255, 50, 40)
        );

        assert_eq!(
            calibrate_rgb_wkd(
                orange,
                IteLedVendor::EvergreenCie,
                IteKeyboardGeneration::Gen2p2ndMe
            ),
            RgbColor::new(255, 25, 0)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                custom,
                IteLedVendor::EvergreenCie,
                IteKeyboardGeneration::Gen2p2ndMe
            ),
            RgbColor::new(255, 70, 80)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                orange,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2p2ndMe
            ),
            RgbColor::new(220, 30, 0)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                custom,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2p2ndMe
            ),
            RgbColor::new(220, 120, 110)
        );

        assert_eq!(
            calibrate_rgb_wkd(
                white,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::HidKeyboard3
            ),
            RgbColor::new(125, 255, 185)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(10, 20, 30),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::HidKeyboard3
            ),
            RgbColor::new(10, 20, 30)
        );

        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(10, 10, 255),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2ndMe
            ),
            RgbColor::new(10, 10, 255)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(10, 255, 100),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2ndMe
            ),
            RgbColor::new(10, 255, 78)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(255, 255, 255),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::Gen2ndMe
            ),
            RgbColor::new(255, 180, 200)
        );

        assert_eq!(
            calibrate_rgb_wkd(
                orange,
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::FourZone { project_id: 7 }
            ),
            RgbColor::new(255, 60, 0)
        );
        assert_eq!(
            calibrate_rgb_wkd(
                RgbColor::new(255, 100, 0),
                IteLedVendor::LiteonCloudy,
                IteKeyboardGeneration::FourZone { project_id: 2 }
            ),
            RgbColor::new(255, 40, 0)
        );
    }
}
