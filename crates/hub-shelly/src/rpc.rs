//! JSON-RPC frames as spoken on a Shelly's `/rpc` WebSocket.

use hub_core::command::{Action, WriteToken};
use serde_json::{Value, json};

/// The RPC methods that only read. Anyone may send them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    GetDeviceInfo,
    GetConfig,
    GetStatus,
}

impl Method {
    pub const ALL: [Method; 3] = [Self::GetDeviceInfo, Self::GetConfig, Self::GetStatus];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GetDeviceInfo => "Shelly.GetDeviceInfo",
            Self::GetConfig => "Shelly.GetConfig",
            Self::GetStatus => "Shelly.GetStatus",
        }
    }
}

/// The component a command acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Switch { id: u64 },
    Light { id: u64 },
    Cover { id: u64 },
}

/// One RPC call, ready to send. A call that reads is made from a
/// [`Method`]; a call that changes the device can only be made with
/// [`Call::write`], which demands a [`WriteToken`]. The fields are private
/// so there is no third way.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    method: &'static str,
    params: Option<Value>,
}

impl From<Method> for Call {
    fn from(method: Method) -> Self {
        Self {
            method: method.as_str(),
            params: None,
        }
    }
}

impl Call {
    /// The call that performs `action` on `target`, or `None` if the
    /// component has no such action.
    pub fn write(_proof: &WriteToken, target: Target, action: Action) -> Option<Self> {
        let (method, params) = match (target, action) {
            (Target::Switch { id }, Action::TurnOn) => {
                ("Switch.Set", json!({"id": id, "on": true}))
            }
            (Target::Switch { id }, Action::TurnOff) => {
                ("Switch.Set", json!({"id": id, "on": false}))
            }
            (Target::Switch { id }, Action::Toggle) => ("Switch.Toggle", json!({"id": id})),
            (Target::Light { id }, Action::TurnOn) => ("Light.Set", json!({"id": id, "on": true})),
            (Target::Light { id }, Action::TurnOff) => {
                ("Light.Set", json!({"id": id, "on": false}))
            }
            (Target::Light { id }, Action::Toggle) => ("Light.Toggle", json!({"id": id})),
            (Target::Light { id }, Action::SetBrightness { brightness }) => (
                "Light.Set",
                json!({"id": id, "on": true, "brightness": brightness}),
            ),
            (Target::Cover { id }, Action::Open) => ("Cover.Open", json!({"id": id})),
            (Target::Cover { id }, Action::Close) => ("Cover.Close", json!({"id": id})),
            (Target::Cover { id }, Action::Stop) => ("Cover.Stop", json!({"id": id})),
            (Target::Cover { id }, Action::SetPosition { position }) => {
                ("Cover.GoToPosition", json!({"id": id, "pos": position}))
            }
            _ => return None,
        };
        Some(Self {
            method,
            params: Some(params),
        })
    }

    pub fn method(&self) -> &'static str {
        self.method
    }
}

/// Builds a request frame. The `src` is what the device addresses its
/// notifications to, so it must be present on the first request.
pub fn request(id: u64, src: &str, call: &Call, auth: Option<Value>) -> String {
    let mut frame = json!({ "id": id, "src": src, "method": call.method });
    if let Some(params) = &call.params {
        frame["params"] = params.clone();
    }
    if let Some(auth) = auth {
        frame["auth"] = auth;
    }
    frame.to_string()
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("rpc error {code}: {message}")]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn is_unauthorized(&self) -> bool {
        self.code == 401
    }
}

/// A frame received from a device.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    /// `NotifyStatus`, `NotifyFullStatus`, `NotifyEvent`, ...
    Notification { method: String, params: Value },
    /// Valid JSON that is neither, e.g. a request from the device.
    Other,
}

pub fn parse_frame(text: &str) -> Result<Frame, serde_json::Error> {
    let mut value: Value = serde_json::from_str(text)?;
    let id = value.get("id").and_then(Value::as_u64);
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(match (id, method) {
        (None, Some(method)) => Frame::Notification {
            method,
            params: value
                .get_mut("params")
                .map(Value::take)
                .unwrap_or(Value::Null),
        },
        (Some(id), None) => {
            let result = match value.get("error") {
                Some(error) => Err(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }),
                None => Ok(value
                    .get_mut("result")
                    .map(Value::take)
                    .unwrap_or(Value::Null)),
            };
            Frame::Response { id, result }
        }
        _ => Frame::Other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_read_methods_exist() {
        for method in Method::ALL {
            let name = method.as_str();
            assert!(
                name.starts_with("Shelly.Get"),
                "{name} is not a read method"
            );
        }
    }

    #[test]
    fn request_shape() {
        let plain: Value =
            serde_json::from_str(&request(7, "casita-1", &Method::GetStatus.into(), None)).unwrap();
        assert_eq!(
            plain,
            json!({"id": 7, "src": "casita-1", "method": "Shelly.GetStatus"})
        );
        let with_auth: Value = serde_json::from_str(&request(
            8,
            "casita-1",
            &Method::GetConfig.into(),
            Some(json!({"nc": "00000001"})),
        ))
        .unwrap();
        assert_eq!(with_auth["auth"]["nc"], "00000001");
    }

    #[test]
    fn parses_responses() {
        let ok = r#"{"id":3,"src":"shelly1minig4-aabbccddeeff","dst":"casita","result":{"a":1}}"#;
        assert_eq!(
            parse_frame(ok).unwrap(),
            Frame::Response {
                id: 3,
                result: Ok(json!({"a": 1}))
            }
        );
        let real_401 = include_str!("../tests/fixtures/auth_challenge.json");
        match parse_frame(real_401).unwrap() {
            Frame::Response {
                id: 18,
                result: Err(error),
            } => {
                assert!(error.is_unauthorized());
                assert!(error.message.contains("\"auth_type\": \"digest\""));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_notifications() {
        let text = r#"{"src":"shellyplus1pm-aabbccddeeff","dst":"casita","method":"NotifyStatus",
            "params":{"ts":1707326940.5,"switch:0":{"id":0,"output":true,"source":"button"}}}"#;
        match parse_frame(text).unwrap() {
            Frame::Notification { method, params } => {
                assert_eq!(method, "NotifyStatus");
                assert_eq!(params["switch:0"]["output"], true);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn other_and_invalid_frames() {
        assert_eq!(
            parse_frame(r#"{"id":1,"method":"Ping"}"#).unwrap(),
            Frame::Other
        );
        assert_eq!(parse_frame("{}").unwrap(), Frame::Other);
        assert!(parse_frame("garbage").is_err());
    }

    #[test]
    fn write_calls_need_a_token_and_fit_their_component() {
        use hub_core::command::CommandGate;
        let token = CommandGate::new(false).authorize().unwrap();
        let frame = |target, action| -> Value {
            let call = Call::write(&token, target, action).unwrap();
            serde_json::from_str(&request(1, "c", &call, None)).unwrap()
        };
        assert_eq!(
            frame(Target::Switch { id: 0 }, Action::TurnOn),
            json!({"id": 1, "src": "c", "method": "Switch.Set", "params": {"id": 0, "on": true}})
        );
        assert_eq!(
            frame(Target::Switch { id: 1 }, Action::Toggle)["method"],
            "Switch.Toggle"
        );
        assert_eq!(
            frame(
                Target::Cover { id: 0 },
                Action::SetPosition { position: 40 }
            ),
            json!({"id": 1, "src": "c", "method": "Cover.GoToPosition",
                   "params": {"id": 0, "pos": 40}})
        );
        for (action, method) in [
            (Action::Open, "Cover.Open"),
            (Action::Close, "Cover.Close"),
            (Action::Stop, "Cover.Stop"),
        ] {
            assert_eq!(frame(Target::Cover { id: 2 }, action)["method"], method);
        }
        assert_eq!(
            Call::write(&token, Target::Switch { id: 0 }, Action::Open),
            None
        );
        assert_eq!(
            Call::write(&token, Target::Cover { id: 0 }, Action::TurnOn),
            None
        );
    }
}
