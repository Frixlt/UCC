// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn validate_tx_packet_enforces_v12_ban_and_voltage_code_on_byte_4() {
    let v12_pkt = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        60,
        PumpVoltage::V12 as u8,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&v12_pkt),
        Err(CoolerError::V12Forbidden)
    );
    let transport = MockBleTransport::new(true);
    assert_eq!(
        transport.write_packet(v12_pkt),
        Err(CoolerError::V12Forbidden)
    );

    let low_duty_v7_pkt = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        0x01,
        PumpVoltage::V7 as u8,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&low_duty_v7_pkt),
        Ok(())
    );

    let bad_voltage_pkt = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        60,
        0x09,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&bad_voltage_pkt),
        Err(CoolerError::InvalidVoltageCode(0x09))
    );

    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&CoolerPacketEncoder::turn_off(CMD_PUMP)),
        Ok(())
    );
}

#[test]
fn validate_tx_packet_rejects_malformed_cmd_enable_duty_and_enabled_off() {
    // Unknown command byte
    let unknown_cmd = [
        PACKET_HEADER,
        0x1a,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&unknown_cmd),
        Err(CoolerError::InvalidCommand(0x1a))
    );
    // Invalid enable flag (> 0x01)
    for cmd in [CMD_RESET, CMD_FAN, CMD_PUMP, CMD_RGB] {
        let bad_en = [
            PACKET_HEADER,
            cmd,
            0x02,
            0x00,
            0x00,
            0x00,
            0x00,
            PACKET_FOOTER,
        ];
        assert_eq!(
            CoolerPacketEncoder::validate_tx_packet(&bad_en),
            Err(CoolerError::InvalidEnableFlag(0x02))
        );
    }
    // Pump duty > 100 when enabled
    let bad_pump_duty = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        101,
        PumpVoltage::V7 as u8,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&bad_pump_duty),
        Err(CoolerError::InvalidPumpDuty(101))
    );
    // Pump voltage Off (0x04) when enabled (raw[2] == 0x01)
    let enabled_off = [
        PACKET_HEADER,
        CMD_PUMP,
        0x01,
        60,
        PumpVoltage::Off as u8,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&enabled_off),
        Err(CoolerError::InvalidVoltageCode(PumpVoltage::Off as u8))
    );
    // V12 remains banned even when disabled (raw[2] == 0x00)
    let disabled_v12 = [
        PACKET_HEADER,
        CMD_PUMP,
        0x00,
        0x00,
        PumpVoltage::V12 as u8,
        0x00,
        0x00,
        PACKET_FOOTER,
    ];
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&disabled_v12),
        Err(CoolerError::V12Forbidden)
    );
    // Valid standard packets still accepted
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&CoolerPacketEncoder::reset()),
        Ok(())
    );
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&CoolerPacketEncoder::fan_speed(100).unwrap()),
        Ok(())
    );
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(
            &CoolerPacketEncoder::pump_voltage(PumpVoltage::V11).unwrap()
        ),
        Ok(())
    );
    assert_eq!(
        CoolerPacketEncoder::validate_tx_packet(&CoolerPacketEncoder::rgb(
            1,
            2,
            3,
            RgbState::Static
        )),
        Ok(())
    );
}
