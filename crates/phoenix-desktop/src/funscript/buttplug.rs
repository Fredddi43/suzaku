//! Intiface / Buttplug protocol (message spec v3, JSON over WebSocket): building the few
//! messages Suzaku sends and parsing what the server sends back.
//!
//! Sources: <https://buttplug.io/docs/spec/>. Every frame is a JSON array of single-key objects
//! (`[{"LinearCmd":{"Id":3,...}}]`); `Id` 0 is for server-initiated events.

use serde_json::{Value, json};

pub const CLIENT_NAME: &str = "Suzaku";
/// The message spec version spoken (v3 has `ScalarCmd` and `LinearCmd`).
pub const MESSAGE_VERSION: u32 = 3;
pub const DEFAULT_URL: &str = "ws://127.0.0.1:12345";

/// Frame text for one message.
fn frame(name: &str, body: Value) -> String {
    json!([{ name: body }]).to_string()
}

pub fn request_server_info(id: u32) -> String {
    frame(
        "RequestServerInfo",
        json!({ "Id": id, "ClientName": CLIENT_NAME, "MessageVersion": MESSAGE_VERSION }),
    )
}

pub fn request_device_list(id: u32) -> String {
    frame("RequestDeviceList", json!({ "Id": id }))
}

pub fn start_scanning(id: u32) -> String {
    frame("StartScanning", json!({ "Id": id }))
}

pub fn stop_scanning(id: u32) -> String {
    frame("StopScanning", json!({ "Id": id }))
}

pub fn ping(id: u32) -> String {
    frame("Ping", json!({ "Id": id }))
}

pub fn stop_all(id: u32) -> String {
    frame("StopAllDevices", json!({ "Id": id }))
}

pub fn stop_device(id: u32, device: u32) -> String {
    frame("StopDeviceCmd", json!({ "Id": id, "DeviceIndex": device }))
}

/// Move linear actuator `index` of `device` to `position` (0–1) over `duration_ms`.
pub fn linear_cmd(id: u32, device: u32, index: u32, duration_ms: u32, position: f32) -> String {
    frame(
        "LinearCmd",
        json!({
            "Id": id,
            "DeviceIndex": device,
            "Vectors": [{ "Index": index, "Duration": duration_ms, "Position": round3(position) }],
        }),
    )
}

/// Set scalar actuator `index` of `device` to `level` (0–1).
pub fn scalar_cmd(id: u32, device: u32, index: u32, level: f32, actuator_type: &str) -> String {
    frame(
        "ScalarCmd",
        json!({
            "Id": id,
            "DeviceIndex": device,
            "Scalars": [{ "Index": index, "Scalar": round3(level), "ActuatorType": actuator_type }],
        }),
    )
}

fn round3(v: f32) -> f64 {
    (f64::from(v.clamp(0.0, 1.0)) * 1000.0).round() / 1000.0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    pub index: u32,
    pub steps: u32,
    pub actuator_type: String,
}

/// A device the server reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub index: u32,
    pub name: String,
    pub linear: Vec<Feature>,
    pub scalar: Vec<Feature>,
}

impl Device {
    pub fn is_linear(&self) -> bool {
        !self.linear.is_empty()
    }

    pub fn is_drivable(&self) -> bool {
        self.is_linear() || !self.scalar.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Ok {
        id: u32,
    },
    Error {
        id: u32,
        message: String,
    },
    ServerInfo {
        server_name: String,
        max_ping_ms: u64,
    },
    DeviceList(Vec<Device>),
    DeviceAdded(Device),
    DeviceRemoved {
        index: u32,
    },
    ScanningFinished,
    Other,
}

fn features(device: &Value, key: &str) -> Vec<Feature> {
    device
        .get("DeviceMessages")
        .and_then(|m| m.get(key))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .enumerate()
                .map(|(i, f)| Feature {
                    index: i as u32,
                    steps: f.get("StepCount").and_then(Value::as_u64).unwrap_or(0) as u32,
                    actuator_type: f
                        .get("ActuatorType")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn device(body: &Value) -> Option<Device> {
    Some(Device {
        index: body.get("DeviceIndex")?.as_u64()? as u32,
        name: body
            .get("DeviceDisplayName")
            .or_else(|| body.get("DeviceName"))
            .and_then(Value::as_str)
            .unwrap_or("Device")
            .to_string(),
        linear: features(body, "LinearCmd"),
        // Only the actuators a scalar command can drive; the type is echoed back in `ScalarCmd`.
        scalar: features(body, "ScalarCmd"),
    })
}

/// Parses one websocket text frame into its messages. Unknown messages are [`Incoming::Other`].
pub fn parse(text: &str) -> Vec<Incoming> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some((name, body)) = item.as_object().and_then(|o| o.iter().next()) else {
            continue;
        };
        let id = body.get("Id").and_then(Value::as_u64).unwrap_or(0) as u32;
        out.push(match name.as_str() {
            "Ok" => Incoming::Ok { id },
            "Error" => Incoming::Error {
                id,
                message: body
                    .get("ErrorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("The server reported an error.")
                    .to_string(),
            },
            "ServerInfo" => Incoming::ServerInfo {
                server_name: body
                    .get("ServerName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                max_ping_ms: body.get("MaxPingTime").and_then(Value::as_u64).unwrap_or(0),
            },
            "DeviceList" => Incoming::DeviceList(
                body.get("Devices")
                    .and_then(Value::as_array)
                    .map(|d| d.iter().filter_map(device).collect())
                    .unwrap_or_default(),
            ),
            "DeviceAdded" => device(body).map_or(Incoming::Other, Incoming::DeviceAdded),
            "DeviceRemoved" => body
                .get("DeviceIndex")
                .and_then(Value::as_u64)
                .map_or(Incoming::Other, |i| Incoming::DeviceRemoved {
                    index: i as u32,
                }),
            "ScanningFinished" => Incoming::ScanningFinished,
            _ => Incoming::Other,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn outgoing_messages_match_the_spec_examples() {
        assert_eq!(
            v(&request_server_info(1)),
            v(r#"[{"RequestServerInfo":{"Id":1,"ClientName":"Suzaku","MessageVersion":3}}]"#)
        );
        assert_eq!(v(&start_scanning(2)), v(r#"[{"StartScanning":{"Id":2}}]"#));
        assert_eq!(v(&stop_all(3)), v(r#"[{"StopAllDevices":{"Id":3}}]"#));
        assert_eq!(
            v(&stop_device(4, 0)),
            v(r#"[{"StopDeviceCmd":{"Id":4,"DeviceIndex":0}}]"#)
        );
        assert_eq!(v(&ping(5)), v(r#"[{"Ping":{"Id":5}}]"#));
        assert_eq!(
            v(&linear_cmd(6, 0, 0, 500, 0.3)),
            v(
                r#"[{"LinearCmd":{"Id":6,"DeviceIndex":0,"Vectors":[{"Index":0,"Duration":500,"Position":0.3}]}}]"#
            )
        );
        assert_eq!(
            v(&scalar_cmd(7, 1, 0, 0.5, "Vibrate")),
            v(
                r#"[{"ScalarCmd":{"Id":7,"DeviceIndex":1,"Scalars":[{"Index":0,"Scalar":0.5,"ActuatorType":"Vibrate"}]}}]"#
            )
        );
    }

    #[test]
    fn positions_and_levels_are_clamped_to_the_unit_range() {
        let m = v(&linear_cmd(1, 0, 0, 100, 1.7));
        assert_eq!(m[0]["LinearCmd"]["Vectors"][0]["Position"], 1.0);
        let m = v(&scalar_cmd(1, 0, 0, -3.0, "Vibrate"));
        assert_eq!(m[0]["ScalarCmd"]["Scalars"][0]["Scalar"], 0.0);
    }

    #[test]
    fn server_replies_and_device_events_parse() {
        let info = parse(
            r#"[{"ServerInfo":{"Id":1,"ServerName":"Intiface","MessageVersion":3,"MaxPingTime":3000}}]"#,
        );
        assert_eq!(
            info,
            vec![Incoming::ServerInfo {
                server_name: "Intiface".into(),
                max_ping_ms: 3000
            }]
        );
        assert_eq!(parse(r#"[{"Ok":{"Id":7}}]"#), vec![Incoming::Ok { id: 7 }]);
        assert_eq!(
            parse(r#"[{"Error":{"Id":2,"ErrorMessage":"nope","ErrorCode":3}}]"#),
            vec![Incoming::Error {
                id: 2,
                message: "nope".into()
            }]
        );
        let added = parse(
            r#"[{"DeviceAdded":{"Id":0,"DeviceName":"Stroker","DeviceIndex":0,"DeviceMessageTimingGap":100,
                "DeviceMessages":{"LinearCmd":[{"StepCount":100,"FeatureDescriptor":"Stroker","ActuatorType":"Linear"}],"StopDeviceCmd":{}}}}]"#,
        );
        let Incoming::DeviceAdded(d) = &added[0] else {
            panic!("{added:?}")
        };
        assert_eq!((d.index, d.name.as_str()), (0, "Stroker"));
        assert_eq!(
            d.linear,
            vec![Feature {
                index: 0,
                steps: 100,
                actuator_type: "Linear".into()
            }]
        );
        assert!(d.is_linear() && d.is_drivable());
        let list = parse(
            r#"[{"DeviceList":{"Id":1,"Devices":[
                {"DeviceName":"Vibe","DeviceDisplayName":"My Vibe","DeviceIndex":3,
                 "DeviceMessages":{"ScalarCmd":[{"StepCount":20,"ActuatorType":"Vibrate"},{"StepCount":20,"ActuatorType":"Vibrate"}]}},
                {"DeviceName":"Sensor only","DeviceIndex":4,"DeviceMessages":{"SensorReadCmd":[{}]}}]}}]"#,
        );
        let Incoming::DeviceList(devices) = &list[0] else {
            panic!()
        };
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "My Vibe", "the user's display name wins");
        assert_eq!(devices[0].scalar.len(), 2);
        assert!(!devices[0].is_linear() && devices[0].is_drivable());
        assert!(!devices[1].is_drivable());
        assert_eq!(
            parse(r#"[{"DeviceRemoved":{"Id":0,"DeviceIndex":3}}]"#),
            vec![Incoming::DeviceRemoved { index: 3 }]
        );
        assert_eq!(
            parse(r#"[{"ScanningFinished":{"Id":0}}]"#),
            vec![Incoming::ScanningFinished]
        );
    }

    #[test]
    fn junk_is_ignored() {
        assert!(parse("not json").is_empty());
        assert!(parse(r#"{"Ok":{"Id":1}}"#).is_empty());
        assert_eq!(
            parse(r#"[{"SomethingNew":{"Id":1}}, 5, {}]"#),
            vec![Incoming::Other]
        );
    }
}
