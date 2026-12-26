use librewave_core::{
    Command, DeviceId, DeviceSnapshot, MixerGeneration, MixerSnapshot, Snapshot, SourceId,
};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const PROTOCOL_VERSION: u16 = 14;
pub const MAX_FRAME_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestEnvelope {
    pub version: u16,
    pub request_id: u64,
    pub command: Command,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum Response {
    Applications { applications: librewave_core::ApplicationSnapshot },
    Status { snapshot: Snapshot },
    Devices { devices: Vec<DeviceSnapshot> },
    Refreshed { snapshot: Snapshot },
    DeviceInspection { device: DeviceSnapshot },
    ControlChanged { device: DeviceSnapshot },
    Mixer { mixer: MixerSnapshot },
    Meters { meters: librewave_core::MeterSnapshot },
    MixerChanged { mixer: MixerSnapshot },
    AudioStarting { mixer: MixerSnapshot },
    AudioStopped { mixer: MixerSnapshot },
    AudioAccessChecked,
    AudioEndpoints { names: Vec<String> },
    DesktopDefaults { defaults: librewave_core::DesktopDefaults },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseEnvelope {
    pub version: u16,
    pub request_id: u64,
    pub result: Result<Response, IpcError>,
}

impl ResponseEnvelope {
    #[must_use]
    pub fn success(request_id: u64, response: Response) -> Self {
        Self { version: PROTOCOL_VERSION, request_id, result: Ok(response) }
    }

    #[must_use]
    pub fn failure(request_id: u64, error: IpcError) -> Self {
        Self { version: PROTOCOL_VERSION, request_id, result: Err(error) }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum IpcErrorKind {
    VersionMismatch {
        expected: u16,
        actual: u16,
    },
    PermissionDenied,
    InvalidRequest,
    Internal,
    DeviceNotFound {
        id: DeviceId,
    },
    StaleDeviceGeneration {
        expected: librewave_core::DeviceGeneration,
        actual: librewave_core::DeviceGeneration,
    },
    DeviceGenerationExhausted,
    StaleDeviceBaseline,
    InvalidControl,
    DeviceWriteLocked {
        reason: librewave_core::DeviceWriteLockReason,
    },
    DeviceDisconnected {
        id: DeviceId,
    },
    Persistence,
    PersistenceAmbiguous,
    TransactionFailed,
    MixerSourceNotFound {
        id: SourceId,
    },
    StaleMixerGeneration {
        expected: MixerGeneration,
        actual: MixerGeneration,
    },
    MixerGenerationExhausted,
    MixerPersistence,
    MixerPersistenceAmbiguous,
    AudioCleanupPending,
    AudioNotReady,
    AudioAccess {
        error: librewave_core::AdmissionError,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IpcError {
    pub kind: IpcErrorKind,
    pub message: String,
}

impl IpcError {
    #[must_use]
    pub fn version_mismatch(actual: u16) -> Self {
        Self {
            kind: IpcErrorKind::VersionMismatch { expected: PROTOCOL_VERSION, actual },
            message: format!(
                "protocol version {actual} is not supported; expected {PROTOCOL_VERSION}",
            ),
        }
    }

    #[must_use]
    pub fn permission_denied() -> Self {
        Self {
            kind: IpcErrorKind::PermissionDenied,
            message: "the connecting user is not permitted to use this daemon".to_owned(),
        }
    }

    #[must_use]
    pub fn device_not_found(id: DeviceId) -> Self {
        Self {
            kind: IpcErrorKind::DeviceNotFound { id },
            message: format!("device {id} is not in the current inventory"),
        }
    }
}

impl fmt::Display for IpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for IpcError {}

#[derive(Debug)]
pub enum CodecError {
    Json(serde_json::Error),
    FrameTooLarge(usize),
    Truncated,
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => write!(formatter, "invalid JSON envelope: {error}"),
            Self::FrameTooLarge(size) => write!(formatter, "IPC frame is too large ({size} bytes)"),
            Self::Truncated => formatter.write_str("IPC frame ended before its payload completed"),
        }
    }
}

impl std::error::Error for CodecError {}

/// # Errors
/// Returns an error when JSON serialization fails or the encoded frame exceeds the size limit.
pub fn encode_request(request: &RequestEnvelope) -> Result<Vec<u8>, CodecError> {
    encode_json(request)
}

/// # Errors
/// Returns an error unless the payload is a request object or a three-element
/// array containing the version, request ID and command in that order.
pub fn decode_request(payload: &[u8]) -> Result<RequestEnvelope, CodecError> {
    serde_json::from_slice(payload).map_err(CodecError::Json)
}

/// # Errors
/// Returns an error when JSON serialization fails or the encoded frame exceeds the size limit.
pub fn encode_response(response: &ResponseEnvelope) -> Result<Vec<u8>, CodecError> {
    encode_json(response)
}

/// # Errors
/// Returns an error unless the payload is a response object or a three-element
/// array containing the version, request ID and result in that order.
pub fn decode_response(payload: &[u8]) -> Result<ResponseEnvelope, CodecError> {
    serde_json::from_slice(payload).map_err(CodecError::Json)
}

fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, CodecError> {
    let payload = serde_json::to_vec(value).map_err(CodecError::Json)?;
    if payload.len() > MAX_FRAME_SIZE {
        return Err(CodecError::FrameTooLarge(payload.len()));
    }
    let length =
        u32::try_from(payload.len()).map_err(|_| CodecError::FrameTooLarge(payload.len()))?;
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

#[must_use]
pub fn process_request<F>(request: RequestEnvelope, handler: F) -> ResponseEnvelope
where
    F: FnOnce(Command) -> Result<Response, IpcError>,
{
    if request.version != PROTOCOL_VERSION {
        return ResponseEnvelope::failure(
            request.request_id,
            IpcError::version_mismatch(request.version),
        );
    }
    match handler(request.command) {
        Ok(response) => ResponseEnvelope::success(request.request_id, response),
        Err(error) => ResponseEnvelope::failure(request.request_id, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librewave_core::{
        DeviceAdmissionSnapshot, DeviceConnection, DeviceGeneration, DeviceId, DeviceModel,
        FaderGain, FixedPointValue, MixRoute, MixTarget, MixerGeneration, MixerSnapshot, SourceId,
        Wave3Control,
    };
    use serde_json::json;

    fn device() -> DeviceSnapshot {
        DeviceSnapshot {
            id: DeviceId(1),
            model: DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::not_inspected(),
        }
    }

    #[test]
    fn lifecycle_metadata_commands_round_trip_without_arbitrary_write_values() {
        for command in [
            Command::GetAudioEndpoints,
            Command::CheckAudioAccess,
            Command::GetDesktopDefaults,
            Command::CaptureDesktopDefaults,
            Command::SelectDesktopDefaults,
            Command::RestoreDesktopDefaults,
            Command::CompleteDesktopRestore,
        ] {
            let envelope = RequestEnvelope { version: PROTOCOL_VERSION, request_id: 31, command };
            let frame = encode_request(&envelope).expect("encode lifecycle command");
            assert_eq!(decode_request(&frame[4..]).expect("decode lifecycle command"), envelope);
        }
        assert!(
            serde_json::from_value::<Command>(
                json!({"RestoreDesktopDefaults": {"defaults": {"configured_sink": "arbitrary"}}})
            )
            .is_err()
        );
    }
    #[test]
    fn round_trip_preserves_versioned_envelope_without_origin_on_command() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 9,
            command: Command::GetStatus,
        };
        let frame = encode_request(&request).expect("encode request");
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().expect("length")) as usize,
            frame.len() - 4
        );
        assert_eq!(decode_request(&frame[4..]).expect("decode request"), request);
    }

    #[test]
    fn codecs_write_objects_and_read_exact_positional_envelopes() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 42,
            command: Command::GetStatus,
        };
        let response = ResponseEnvelope::success(42, Response::AudioAccessChecked);
        let command = json!("GetStatus");
        let result = json!({"Ok": "AudioAccessChecked"});
        let request_frame = encode_request(&request).expect("request");
        let response_frame = encode_response(&response).expect("response");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&request_frame[4..]).expect("request JSON"),
            json!({"version": PROTOCOL_VERSION, "request_id": 42, "command": command})
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response_frame[4..])
                .expect("response JSON"),
            json!({"version": PROTOCOL_VERSION, "request_id": 42, "result": result})
        );
        let positional =
            |value| serde_json::to_vec(&json!([PROTOCOL_VERSION, 42, value])).expect("array");
        assert_eq!(decode_request(&positional(command)).expect("positional request"), request);
        assert_eq!(decode_response(&positional(result)).expect("positional response"), response);
        assert!(decode_request(br#"[1,42,"GetStatus",null]"#).is_err());
        assert!(decode_response(br#"[1,42,{"Ok":"AudioAccessChecked"},null]"#).is_err());
        assert!(decode_request(b"[1,42]").is_err());
        assert!(decode_response(b"[1,42]").is_err());
    }

    #[test]
    fn strict_request_envelope_rejects_unknown_fields() {
        let payload = br#"{"version":1,"request_id":1,"command":"GetStatus","unexpected":true}"#;
        assert!(matches!(decode_request(payload), Err(CodecError::Json(_))));
    }

    fn check_version_mismatch(response: ResponseEnvelope, request_id: u64, actual: u16) {
        assert_eq!(response.version, PROTOCOL_VERSION);
        assert_eq!(response.request_id, request_id);
        let error = response.result.expect_err("version mismatch");
        assert_eq!(
            error.kind,
            IpcErrorKind::VersionMismatch { expected: PROTOCOL_VERSION, actual }
        );
        assert_eq!(
            error.message,
            format!("protocol version {actual} is not supported; expected {PROTOCOL_VERSION}")
        );
    }

    #[test]
    fn protocol_version_failure_is_explicit_and_does_not_call_handler() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION + 1,
            request_id: 12,
            command: Command::GetStatus,
        };
        let response = process_request(request, |_| {
            panic!("version-invalid request reached the command handler")
        });
        check_version_mismatch(response, 12, PROTOCOL_VERSION + 1);
    }

    #[test]
    fn semantic_control_command_and_stale_error_round_trip() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 4,
            command: Command::SetWave3Control {
                id: DeviceId(2),
                expected_generation: DeviceGeneration::new([0; 16], 7),
                control: Wave3Control::InputGain(FixedPointValue { raw: 512, fractional_bits: 8 }),
            },
        };
        assert_eq!(
            serde_json::to_value(request).expect("serialize semantic request"),
            json!({
                "version": 14,
                "request_id": 4,
                "command": {
                    "SetWave3Control": {
                        "id": 2,
                        "expected_generation": "00000000000000000000000000000000:7",
                        "control": {"InputGain": {"raw": 512, "fractional_bits": 8}}
                    }
                }
            })
        );
        let frame = encode_request(&request).expect("encode semantic request");
        assert_eq!(decode_request(&frame[4..]).expect("decode semantic request"), request);

        let error = IpcError {
            kind: IpcErrorKind::StaleDeviceGeneration {
                expected: DeviceGeneration::new([0; 16], 7),
                actual: DeviceGeneration::new([0; 16], 8),
            },
            message: "stale device generation".to_owned(),
        };
        let response = ResponseEnvelope::failure(4, error.clone());
        assert_eq!(
            serde_json::to_value(response.clone()).expect("serialize stale response"),
            json!({
                "version": 14,
                "request_id": 4,
                "result": {
                    "Err": {
                        "kind": {"StaleDeviceGeneration": {"expected": "00000000000000000000000000000000:7", "actual": "00000000000000000000000000000000:8"}},
                        "message": "stale device generation"
                    }
                }
            })
        );
        let frame = encode_response(&response).expect("encode stale response");
        assert_eq!(decode_response(&frame[4..]).expect("decode stale response").result, Err(error));

        let response = ResponseEnvelope::success(4, Response::ControlChanged { device: device() });
        assert_eq!(
            serde_json::to_value(response).expect("serialize control response"),
            json!({
                "version": 14,
                "request_id": 4,
                "result": {
                    "Ok": {
                        "ControlChanged": {
                            "device": {
                                "id": 1,
                                "model": "Wave3",
                                "connection": "Connected",
                                "audio_cards": [],
                                "admission": "NotInspected"
                            }
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn nested_command_response_and_error_shapes_reject_unknown_fields() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            command: Command::InspectDevice { id: DeviceId(1) },
        };
        let mut request_json = serde_json::to_value(request).expect("serialize request");
        request_json["command"]["InspectDevice"]["unexpected"] = json!(true);
        assert!(
            decode_request(&serde_json::to_vec(&request_json).expect("encode request")).is_err()
        );

        let response =
            ResponseEnvelope::success(1, Response::DeviceInspection { device: device() });
        let mut response_json = serde_json::to_value(response).expect("serialize response");
        response_json["result"]["Ok"]["DeviceInspection"]["unexpected"] = json!(true);
        assert!(
            decode_response(&serde_json::to_vec(&response_json).expect("encode response")).is_err()
        );

        let error = ResponseEnvelope::failure(1, IpcError::device_not_found(DeviceId(1)));
        let mut error_json = serde_json::to_value(error).expect("serialize error");
        error_json["result"]["Err"]["kind"]["DeviceNotFound"]["unexpected"] = json!(true);
        assert!(decode_response(&serde_json::to_vec(&error_json).expect("encode error")).is_err());
    }

    #[test]
    fn mixer_route_round_trip_uses_named_exact_fader_steps() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 18,
            command: Command::SetMixerRoute {
                expected_generation: MixerGeneration(7),
                source: SourceId::new(2),
                target: MixTarget::Stream,
                route: MixRoute::new(
                    false,
                    FaderGain::from_half_decibel_steps(-1).expect("valid fader"),
                ),
            },
        };
        let value = serde_json::to_value(request).expect("serialize mixer request");
        assert_eq!(
            value,
            json!({
                "version": 14,
                "request_id": 18,
                "command": {
                    "SetMixerRoute": {
                        "expected_generation": 7,
                        "source": 2,
                        "target": "Stream",
                        "route": {
                            "enabled": false,
                            "fader": {"half_decibel_steps": -1}
                        }
                    }
                }
            })
        );
        let bytes = serde_json::to_vec(&value).expect("encode mixer request");
        assert_eq!(decode_request(&bytes).expect("decode mixer request"), request);

        for old_fader in [json!(-1), json!(-0.5)] {
            let mut old = value.clone();
            old["command"]["SetMixerRoute"]["route"]["fader"] = old_fader;
            assert!(
                decode_request(&serde_json::to_vec(&old).expect("encode old request")).is_err()
            );
        }

        let response = ResponseEnvelope::success(
            18,
            Response::MixerChanged { mixer: MixerSnapshot::default() },
        );
        let frame = encode_response(&response).expect("encode mixer response");
        assert_eq!(decode_response(&frame[4..]).expect("decode mixer response"), response);

        let mut wrong_identity = serde_json::to_value(response).expect("serialize mixer response");
        wrong_identity["result"]["Ok"]["MixerChanged"]["mixer"]["profile"]["sources"][0]["name"] =
            json!("Wrong microphone");
        assert!(
            decode_response(
                &serde_json::to_vec(&wrong_identity).expect("encode invalid mixer response")
            )
            .is_err()
        );
    }

    #[test]
    fn device_refresh_contract_exposes_only_the_daemon_logical_id() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 11,
            command: Command::InspectDevice { id: DeviceId(7) },
        };
        assert_eq!(
            serde_json::to_value(request).expect("serialize inspection"),
            json!({
                "version": PROTOCOL_VERSION,
                "request_id": 11,
                "command": {"InspectDevice": {"id": 7}}
            })
        );
        for forbidden in ["setup", "payload", "message", "field", "offset"] {
            let mut payload = serde_json::to_value(request).expect("serialize inspection");
            payload["command"]["InspectDevice"][forbidden] = json!(1);
            assert!(
                decode_request(&serde_json::to_vec(&payload).expect("encode invalid request"))
                    .is_err()
            );
        }
    }

    #[test]
    fn audio_lifecycle_rejects_previous_versions() {
        for command in [Command::StartAudio, Command::StopAudio] {
            let envelope = RequestEnvelope { version: PROTOCOL_VERSION, request_id: 10, command };
            let frame = encode_request(&envelope).expect("valid lifecycle message");
            assert_eq!(decode_request(&frame[4..]).expect("valid lifecycle message"), envelope);
            let old = RequestEnvelope { version: 6, ..envelope };
            let rejected = process_request(old, |_| panic!("old version cannot reach the owner"));
            check_version_mismatch(rejected, 10, 6);
        }
        let mixer = MixerSnapshot::default();
        for response in
            [Response::AudioStarting { mixer: mixer.clone() }, Response::AudioStopped { mixer }]
        {
            let envelope = ResponseEnvelope::success(10, response);
            let frame = encode_response(&envelope).expect("valid lifecycle message");
            assert_eq!(decode_response(&frame[4..]).expect("valid lifecycle message"), envelope);
        }
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;
    use librewave_core::{MeterFrame, MeterSnapshot, SourceLevels, StereoLevels};

    #[test]
    fn meter_requests_and_actual_frames_round_trip_without_profile_state() {
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            command: Command::GetMeters,
        };
        let wire = encode_request(&request).expect("meter request");
        assert_eq!(decode_request(&wire[4..]).expect("decode meter request"), request);
        let level = StereoLevels {
            peak_left: 500_000,
            peak_right: 250_000,
            rms_left: 500_000,
            rms_right: 250_000,
        };
        for meters in [
            MeterSnapshot::Waiting,
            MeterSnapshot::Live {
                frame: MeterFrame {
                    sequence: 2,
                    sources: vec![SourceLevels { source: SourceId::new(1), levels: level }],
                    outputs: [level; 3],
                },
            },
        ] {
            let response = ResponseEnvelope::success(1, Response::Meters { meters });
            let wire = encode_response(&response).expect("meter response");
            assert_eq!(decode_response(&wire[4..]).expect("decode meter response"), response);
        }
    }
}

#[cfg(test)]
mod application_tests {
    use super::*;
    use librewave_core::{
        ApplicationGeneration, ApplicationId, ApplicationMovement, ApplicationRoute,
        ApplicationSnapshot, InputName,
    };
    #[test]
    fn grouped_application_commands_and_pending_results_round_trip() {
        let application =
            ApplicationId::Desktop(InputName::try_new("org.test.Player").expect("valid identity"));
        let generation = ApplicationGeneration { daemon: [0; 16], epoch: 2, revision: 3 };
        let request = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            command: Command::RouteApplication {
                expected_generation: generation,
                application,
                source: SourceId::new(3),
            },
        };
        let wire = encode_request(&request).expect("encode application command");
        assert_eq!(decode_request(&wire[4..]).expect("decode application command"), request);
        let response = ResponseEnvelope::success(
            1,
            Response::Applications {
                applications: ApplicationSnapshot::Ready {
                    generation,
                    applications: Vec::new(),
                    unidentified_streams: 0,
                    movement: ApplicationMovement::Allowed,
                    route: Some(ApplicationRoute::Pending {
                        application,
                        source: SourceId::new(3),
                    }),
                },
            },
        );
        let wire = encode_response(&response).expect("encode application response");
        assert_eq!(decode_response(&wire[4..]).expect("decode application response"), response);
    }
}

#[cfg(test)]
mod software_control_tests {
    use super::*;
    use librewave_core::{FaderGain, MixRoute, MixTarget};
    #[test]
    fn atomic_fader_and_output_commands_round_trip_with_complete_output_state() {
        for command in [
            Command::SetMixerLowLatency {
                expected_generation: MixerGeneration(4),
                source: SourceId::new(3),
                enabled: true,
            },
            Command::SetMixerFaders {
                expected_generation: MixerGeneration(4),
                source: SourceId::new(2),
                monitor: FaderGain::MIN,
                stream: FaderGain::MAX,
            },
            Command::SetMixerOutput {
                expected_generation: MixerGeneration(4),
                target: MixTarget::Monitor,
                route: MixRoute::new(false, FaderGain::MAX),
            },
            Command::PreviewMixer {
                expected_generation: MixerGeneration(4),
                level: librewave_core::MixerLevel::Route {
                    source: SourceId::new(3),
                    target: MixTarget::Stream,
                    fader: FaderGain::MIN,
                },
            },
        ] {
            let request = RequestEnvelope { version: PROTOCOL_VERSION, request_id: 1, command };
            let wire = encode_request(&request).expect("encode");
            assert_eq!(decode_request(&wire[4..]).expect("decode"), request);
        }
        let mut mixer = MixerSnapshot::default();
        mixer.profile = mixer
            .profile
            .with_output(MixTarget::Stream, MixRoute::new(false, FaderGain::MIN))
            .expect("output profile");
        let response = ResponseEnvelope::success(1, Response::MixerChanged { mixer });
        let wire = encode_response(&response).expect("encode");
        assert_eq!(decode_response(&wire[4..]).expect("decode"), response);
    }
}
