#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![doc = "Portable Wave protocol identities, schemas, codecs, and safe payload mutation."]

mod codec;
mod identity;
mod schema;
mod setup;
mod wave3;

pub use codec::{CodecError, PatchResult, SemanticValue, ValueError};
pub use identity::{
    ApiVersion, DeviceModel, Direction, MessageIdentity, MessageKind, SchemaIdentity,
};
pub use schema::{Access, FieldSpec, MessageSchema, SchemaError, admit, config_schema};
pub use setup::{
    SetupError, SetupPacket, decode_version_response, message_transfer, version_probe,
};
pub use wave3::{
    VolumeSelect, Wave3Config, Wave3ConfigField, Wave3ControlChange, Wave3ControlState,
    Wave3GainDb, Wave3HeadphoneDb, Wave3MonitorPercent, config_fields,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn config_field(field: Wave3ConfigField) -> FieldSpec {
        match config_fields().iter().find(|spec| spec.field() == field) {
            Some(spec) => *spec,
            None => panic!("missing configuration field"),
        }
    }

    fn config() -> Wave3Config {
        let schema = admitted_config(ApiVersion::new(5, 4));
        match Wave3Config::from_schema(schema, &[0; 16]) {
            Ok(config) => config,
            Err(error) => panic!("valid configuration rejected: {error}"),
        }
    }

    fn admitted_config(api: ApiVersion) -> &'static MessageSchema {
        match config_schema(api) {
            Ok(schema) => schema,
            Err(error) => panic!("config schema rejected: {error}"),
        }
    }

    #[test]
    fn admits_only_exact_wave3_api5_message_shapes() {
        let identity = SchemaIdentity::new(
            DeviceModel::Wave3,
            ApiVersion::new(5, 4),
            MessageIdentity::new(MessageKind::Config, 0),
            16,
        );
        assert_eq!(admit(identity).map(|schema| schema.identity()), Ok(identity));
        assert!(matches!(
            config_schema(ApiVersion::new(5, 2)),
            Err(SchemaError::UnsupportedApi { .. })
        ));
        assert!(matches!(
            admit(SchemaIdentity::new(
                DeviceModel::Wave3,
                ApiVersion::new(5, 4),
                MessageIdentity::new(MessageKind::Config, 0),
                14,
            )),
            Err(SchemaError::PayloadSizeMismatch { expected: 16, actual: 14 })
        ));
        assert!(matches!(
            admit(SchemaIdentity::new(
                DeviceModel::Wave3,
                ApiVersion::new(5, 4),
                MessageIdentity::new(MessageKind::Config, 1),
                16,
            )),
            Err(SchemaError::MessageIdMismatch { expected: 0, actual: 1 })
        ));
        assert!(matches!(
            admit(SchemaIdentity::new(
                DeviceModel::Wave3,
                ApiVersion::new(5, 4),
                MessageIdentity::new(MessageKind::Unknown, 99),
                16,
            )),
            Err(SchemaError::UnsupportedMessage { .. })
        ));
        assert!(matches!(
            admit(SchemaIdentity::new(
                DeviceModel::Unknown,
                ApiVersion::new(5, 4),
                MessageIdentity::new(MessageKind::Config, 0),
                16,
            )),
            Err(SchemaError::UnsupportedModel { .. })
        ));
    }

    #[test]
    fn only_admitted_api5_config_schemas_can_construct_mutable_configs() {
        assert!(matches!(
            config_schema(ApiVersion::new(5, 2)),
            Err(SchemaError::UnsupportedApi { .. })
        ));
        assert_eq!(
            Wave3Config::from_schema(admitted_config(ApiVersion::new(5, 4)), &[0; 16])
                .map(|config| config.get(Wave3ConfigField::GainLock)),
            Ok(Ok(SemanticValue::Boolean(false)))
        );
        let mut api_5_3 =
            match Wave3Config::from_schema(admitted_config(ApiVersion::new(5, 3)), &[0; 16]) {
                Ok(config) => config,
                Err(error) => panic!("API 5.3 config rejected: {error}"),
            };
        assert_eq!(
            api_5_3.set(Wave3ConfigField::GainLock, SemanticValue::Boolean(true)),
            Ok(PatchResult::Changed)
        );
        assert!(matches!(
            Wave3Config::from_schema(
                match admit(SchemaIdentity::new(
                    DeviceModel::Wave3,
                    ApiVersion::new(5, 4),
                    MessageIdentity::new(MessageKind::Status, 1),
                    8,
                )) {
                    Ok(schema) => schema,
                    Err(error) => panic!("status schema rejected: {error}"),
                },
                &[0; 16],
            ),
            Err(CodecError::SchemaMismatch)
        ));
    }

    #[test]
    fn config_layout_contains_all_eleven_fields_and_reserved_gap() {
        assert_eq!(config_fields().len(), 11);
        let offsets: Vec<_> = config_fields().iter().map(|field| field.offset()).collect();
        assert_eq!(offsets, [0, 4, 5, 6, 7, 9, 10, 12, 13, 14, 15]);
        assert_eq!(config_field(Wave3ConfigField::AllLedsOff).offset(), 13);
        assert_eq!(config_field(Wave3ConfigField::LedsFlip).offset(), 14);
        assert_eq!(config_field(Wave3ConfigField::GainLock).offset(), 15);
    }

    #[test]
    fn fixed_point_boundaries_and_steps_are_checked() {
        let mut config = config();
        assert_eq!(
            config.set(
                Wave3ConfigField::InputGain,
                SemanticValue::FixedPoint { raw: 0, fractional_bits: 8 }
            ),
            Ok(PatchResult::Unchanged)
        );
        assert_eq!(
            config.set(
                Wave3ConfigField::InputGain,
                SemanticValue::FixedPoint { raw: 10_240, fractional_bits: 8 }
            ),
            Ok(PatchResult::Changed)
        );
        assert!(matches!(
            config.set(
                Wave3ConfigField::InputGain,
                SemanticValue::FixedPoint { raw: 10_241, fractional_bits: 8 }
            ),
            Err(CodecError::Value { reason: ValueError::OutsideRange { .. }, .. })
        ));
        assert!(matches!(
            config.set(
                Wave3ConfigField::InputGain,
                SemanticValue::FixedPoint { raw: 1, fractional_bits: 8 }
            ),
            Err(CodecError::Value { reason: ValueError::WrongStep { .. }, .. })
        ));
        assert!(matches!(
            config.set(
                Wave3ConfigField::InputGain,
                SemanticValue::FixedPoint { raw: 0, fractional_bits: 7 }
            ),
            Err(CodecError::Value { reason: ValueError::FractionalBits { .. }, .. })
        ));
    }

    #[test]
    fn typed_controls_decode_units_and_capability_boundaries() {
        let schema = admitted_config(ApiVersion::new(5, 4));
        let mut payload = [0; 16];
        payload[0..2].copy_from_slice(&5_120i16.to_le_bytes());
        payload[7..9].copy_from_slice(&(-7_680i16).to_le_bytes());
        payload[10..12].copy_from_slice(&12_800i16.to_le_bytes());
        payload[12] = VolumeSelect::Mix as u8;
        payload[4] = 1;
        payload[9] = 1;
        payload[15] = 1;
        let config = Wave3Config::from_schema(schema, &payload).expect("valid controls");
        let controls = config.controls().expect("typed controls");

        assert_eq!(controls.microphone_gain.raw_q8_8(), 5_120);
        assert_eq!(controls.microphone_gain.fractional_bits(), 8);
        assert_eq!(controls.headphone_volume.raw_q8_8(), -7_680);
        assert_eq!(controls.headphone_volume.fractional_bits(), 8);
        assert_eq!(controls.direct_monitor.raw_q8_8(), 12_800);
        assert_eq!(controls.direct_monitor.fractional_bits(), 8);
        assert!(controls.microphone_mute);
        assert!(controls.headphone_mute);
        assert!(controls.gain_lock);
        assert_eq!(controls.volume_select, VolumeSelect::Mix);
    }

    #[test]
    fn observations_validate_every_flag_and_selector_in_wire_order() {
        use Wave3ConfigField as Field;
        for minor in [3, 4] {
            let schema = admitted_config(ApiVersion::new(5, minor));
            let mut payload = [0; 16];
            payload[12] = VolumeSelect::Mic as u8;
            for (offset, field) in [
                (4, Field::InputMute),
                (5, Field::ClipguardEnable),
                (6, Field::LowcutEnable),
                (9, Field::HeadphoneMute),
                (12, Field::VolumeSelect),
                (13, Field::AllLedsOff),
                (14, Field::LedsFlip),
                (15, Field::GainLock),
            ] {
                let valid = if offset == 12 { 1..=3 } else { 0..=1 };
                let original = payload[offset];
                for byte in 0..=255 {
                    payload[offset] = byte;
                    let result = Wave3Config::from_observation(schema, &payload);
                    if valid.contains(&byte) {
                        let config = result.expect("valid flag or selector");
                        assert_eq!(config.as_bytes(), &payload);
                        if offset == 12 {
                            let targets =
                                [VolumeSelect::Mic, VolumeSelect::Headphone, VolumeSelect::Mix];
                            assert_eq!(
                                config.controls().expect("controls").volume_select,
                                targets[usize::from(byte - 1)]
                            );
                        }
                    } else {
                        let reason = if field == Wave3ConfigField::VolumeSelect {
                            ValueError::UnknownEnum(byte)
                        } else {
                            ValueError::InvalidBoolean(byte)
                        };
                        assert_eq!(result, Err(CodecError::Value { field, reason }));
                    }
                }
                payload[offset] = original;
            }
            payload[13..].fill(2);
            assert_eq!(
                Wave3Config::from_observation(schema, &payload),
                Err(CodecError::Value {
                    field: Wave3ConfigField::AllLedsOff,
                    reason: ValueError::InvalidBoolean(2),
                })
            );
        }
    }

    #[test]
    fn patching_a_flag_preserves_every_dial_position_and_reserved_byte() {
        for minor in [3, 4] {
            let schema = admitted_config(ApiVersion::new(5, minor));
            for gain in 0_i16..=10_240 {
                let mut payload = [0; 16];
                payload[..2].copy_from_slice(&gain.to_le_bytes());
                payload[2..4].copy_from_slice(&[0xbd, 0xd9]);
                payload[12] = VolumeSelect::Mic as u8;
                let mut config = Wave3Config::from_observation(schema, &payload).expect("dial");
                assert_eq!(config.as_bytes(), &payload);
                let change = Wave3ControlChange::GainLock(true);
                assert_eq!(config.apply_control(change), Ok(PatchResult::Changed));
                assert_eq!(config.apply_control(change), Ok(PatchResult::Unchanged));
                payload[15] = 1;
                assert_eq!(config.as_bytes(), &payload);
            }
        }
    }

    #[test]
    fn physical_gain_between_write_steps_is_read_and_preserved() {
        let schema = admitted_config(ApiVersion::new(5, 4));
        let mut payload = [0; 16];
        payload[0..2].copy_from_slice(&4_726i16.to_le_bytes());
        payload[6] = 1;
        payload[12] = VolumeSelect::Mic as u8;
        let mut config = Wave3Config::from_schema(schema, &payload).expect("payload shape");
        assert_eq!(config.controls().expect("physical gain").microphone_gain.raw_q8_8(), 4_726);
        assert_eq!(
            config.apply_control(Wave3ControlChange::Lowcut(false)),
            Ok(PatchResult::Changed)
        );
        payload[6] = 0;
        assert_eq!(config.as_bytes(), &payload);
        assert!(matches!(Wave3GainDb::from_raw_q8_8(4_726), Err(ValueError::WrongStep { .. })));
    }

    #[test]
    fn typed_controls_reject_out_of_range_wire_values_through_the_schema() {
        let schema = admitted_config(ApiVersion::new(5, 4));
        let mut payload = [0; 16];
        payload[0..2].copy_from_slice(&10_241i16.to_le_bytes());
        payload[12] = VolumeSelect::Mic as u8;
        let config = Wave3Config::from_schema(schema, &payload).expect("payload shape");

        assert!(matches!(
            config.controls(),
            Err(CodecError::Value {
                field: Wave3ConfigField::InputGain,
                reason: ValueError::OutsideRange { .. }
            })
        ));
    }

    #[test]
    fn typed_control_changes_use_the_schema_ranges_and_steps() {
        assert_eq!(Wave3GainDb::from_raw_q8_8(10_240).map(Wave3GainDb::raw_q8_8), Ok(10_240));
        assert!(matches!(Wave3GainDb::from_raw_q8_8(10_241), Err(ValueError::OutsideRange { .. })));
        assert!(matches!(Wave3GainDb::from_raw_q8_8(1), Err(ValueError::WrongStep { .. })));
        assert_eq!(
            Wave3HeadphoneDb::from_raw_q8_8(-15_360).map(Wave3HeadphoneDb::raw_q8_8),
            Ok(-15_360)
        );
        assert!(matches!(
            Wave3HeadphoneDb::from_raw_q8_8(128),
            Err(ValueError::OutsideRange { .. })
        ));
        assert_eq!(
            Wave3MonitorPercent::from_raw_q8_8(25_600).map(Wave3MonitorPercent::raw_q8_8),
            Ok(25_600)
        );
        assert!(matches!(Wave3MonitorPercent::from_raw_q8_8(1), Err(ValueError::WrongStep { .. })));
    }

    #[test]
    fn short_and_long_payloads_are_rejected() {
        assert!(matches!(
            Wave3Config::from_schema(admitted_config(ApiVersion::new(5, 4)), &[0; 15],),
            Err(CodecError::PayloadLength { expected: 16, actual: 15 })
        ));
        assert!(matches!(
            Wave3Config::from_schema(admitted_config(ApiVersion::new(5, 4)), &[0; 17],),
            Err(CodecError::PayloadLength { expected: 16, actual: 17 })
        ));
    }

    #[test]
    fn read_only_messages_cannot_be_written() {
        let status = match admit(SchemaIdentity::new(
            DeviceModel::Wave3,
            ApiVersion::new(5, 4),
            MessageIdentity::new(MessageKind::Status, 1),
            8,
        )) {
            Ok(schema) => schema,
            Err(error) => panic!("status schema rejected: {error}"),
        };
        assert_eq!(status.access(), Access::READ_ONLY);
        assert_eq!(
            message_transfer(3, Direction::Out, status),
            Err(SetupError::MessageNotWritable)
        );
        let mut payload = [0; 8];
        assert_eq!(
            crate::codec::patch_field(
                status,
                config_field(Wave3ConfigField::GainLock),
                &mut payload,
                SemanticValue::Boolean(true)
            ),
            Err(CodecError::FieldNotWritable { field: Wave3ConfigField::GainLock })
        );
    }

    #[test]
    fn setup_packets_match_wave3_legacy_uac1_identity() {
        assert_eq!(version_probe(3).to_bytes(), [0xa1, 0x85, 0x0a, 0x00, 0x03, 0x33, 0x02, 0x00]);
        let schema = match config_schema(ApiVersion::new(5, 4)) {
            Ok(schema) => schema,
            Err(error) => panic!("config schema rejected: {error}"),
        };
        assert_eq!(
            message_transfer(3, Direction::In, schema).map(SetupPacket::to_bytes),
            Ok([0xa1, 0x85, 0x00, 0x00, 0x03, 0x33, 0x10, 0x00])
        );
        assert_eq!(
            message_transfer(3, Direction::Out, schema).map(SetupPacket::to_bytes),
            Ok([0x21, 0x05, 0x00, 0x00, 0x03, 0x33, 0x10, 0x00])
        );
        assert_eq!(decode_version_response([5, 4]), ApiVersion::new(5, 4));
    }
}
