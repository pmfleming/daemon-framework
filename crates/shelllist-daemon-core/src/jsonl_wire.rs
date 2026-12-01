use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

#[path = "jsonl_request.rs"]
mod request;

/// Default UTF-8 bytes in one bridge input record, excluding LF or CRLF.
/// Enforced before JSON parsing; this does not bound direct D-Bus calls/results.
pub const DEFAULT_JSONL_REQUEST_BYTES: usize = 1024 * 1024;
/// Hard ceiling for explicitly configured bulk clients (notably clipboard text).
/// Matches the D-Bus message ceiling; actual D-Bus payloads must also fit headers.
pub const MAX_JSONL_REQUEST_BYTES: usize = 128 * 1024 * 1024;

/// One client record. `Call` keeps its parameters as the JSON text the client
/// sent: the socket hands them to the daemon without building a value tree.
#[derive(Debug)]
pub enum ClientRequest {
    Call {
        id: String,
        method: String,
        /// `null` when the record has no `params`.
        params: Box<RawValue>,
    },
    Subscribe {
        id: String,
        streams: Vec<String>,
    },
    Cancel {
        id: String,
        request_id: String,
    },
    /// Release subscriptions belonging to the routed consumer. In-flight
    /// replies retain their route so a detached frontend can cancel late IDs.
    Release {
        id: String,
    },
    Shutdown {
        id: String,
    },
}

impl PartialEq for ClientRequest {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Call { id, method, params },
                Self::Call {
                    id: other_id,
                    method: other_method,
                    params: other_params,
                },
            ) => id == other_id && method == other_method && params.get() == other_params.get(),
            (
                Self::Subscribe { id, streams },
                Self::Subscribe {
                    id: other_id,
                    streams: other_streams,
                },
            ) => id == other_id && streams == other_streams,
            (
                Self::Cancel { id, request_id },
                Self::Cancel {
                    id: other_id,
                    request_id: other_request,
                },
            ) => id == other_id && request_id == other_request,
            (Self::Release { id }, Self::Release { id: other })
            | (Self::Shutdown { id }, Self::Shutdown { id: other }) => id == other,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RouteKind {
    Call,
    Subscription,
    BaseSubscription,
    Control,
}

/// Bridge-local addressing, never forwarded into the domain D-Bus API.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientRoute {
    pub consumer_id: String,
    pub local_id: String,
    pub generation: u64,
    pub kind: RouteKind,
}

/// Unrouted legacy clients keep their existing wire format. Deserialization
/// is implemented in `jsonl_request`: `params` stays JSON text.
#[derive(Debug, PartialEq)]
pub struct ClientMessage {
    pub request: ClientRequest,
    pub route: Option<ClientRoute>,
}

impl ClientMessage {
    pub fn validate(&self) -> Result<(), &'static str> {
        let Some(route) = &self.route else {
            return if matches!(self.request, ClientRequest::Release { .. }) {
                Err("release requires a consumer route")
            } else {
                Ok(())
            };
        };
        if !(1..=256).contains(&route.consumer_id.len())
            || !(1..=1024).contains(&route.local_id.len())
        {
            return Err("invalid bridge route identifier length");
        }
        let valid = matches!(
            (&self.request, route.kind),
            (ClientRequest::Call { .. }, RouteKind::Call)
                | (
                    ClientRequest::Subscribe { .. },
                    RouteKind::Subscription | RouteKind::BaseSubscription
                )
                | (
                    ClientRequest::Cancel { .. } | ClientRequest::Release { .. },
                    RouteKind::Control
                )
        );
        if valid {
            Ok(())
        } else {
            Err("bridge route kind does not match request")
        }
    }
}

#[must_use]
pub fn addressed_message(mut message: Value, route: Option<&ClientRoute>) -> Value {
    if let Some(route) = route {
        message["route"] = json!(route);
    }
    message
}

#[must_use]
pub fn response_message(id: &str, response: Value) -> Value {
    let mut message = json!({ "kind": "response", "id": id, "ok": true });
    message["response"] = response;
    message
}

#[must_use]
pub fn response_error_message(id: &str, error: impl Into<String>) -> Value {
    json!({ "kind": "response", "id": id, "ok": false, "error": error.into() })
}

#[must_use]
pub fn event_message(stream: &str, event: Value) -> Value {
    let mut message = json!({ "kind": "event", "stream": stream });
    message["event"] = event;
    message
}

#[must_use]
pub fn protocol_error_message(error: impl Into<String>) -> Value {
    json!({ "kind": "protocol-error", "error": error.into() })
}

#[must_use]
pub fn transport_error_message(error: impl Into<String>) -> Value {
    json!({ "kind": "transport-error", "outcome": "transport-generation-failure", "error": error.into() })
}

#[must_use]
pub fn shutdown_message(id: &str) -> Value {
    response_message(id, json!({ "shutdown": true }))
}

#[cfg(test)]
mod tests {
    use super::{ClientMessage, ClientRequest};
    use serde_json::{Value, json};

    #[test]
    fn validates_route_kinds_and_identifier_bounds() -> serde_json::Result<()> {
        for (op, kind, consumer, valid) in [
            ("call", "call", "view".into(), true),
            ("subscribe", "subscription", "view".into(), true),
            ("release", "control", "view".into(), true),
            ("call", "control", "view".into(), false),
            ("subscribe", "call", "view".into(), false),
            ("release", "call", "view".into(), false),
            ("call", "call", "".into(), false),
            ("call", "call", "v".repeat(257), false),
        ] {
            let message: ClientMessage = serde_json::from_value(json!({
                "op": op, "id": "1", "method": "things.get",
                "route": { "consumerId": consumer, "localId": "1", "generation": 0, "kind": kind }
            }))?;
            assert_eq!(message.validate().is_ok(), valid, "{op}/{kind}");
        }
        let release: ClientMessage = serde_json::from_value(json!({ "op": "release", "id": "1" }))?;
        assert!(release.validate().is_err());
        Ok(())
    }

    /// Outcome of decoding one record: the request with its params as a
    /// normalized value, or the exact error the socket reports.
    fn outcome(input: &str) -> String {
        match serde_json::from_str::<ClientMessage>(input) {
            Err(error) => format!("Err({error})"),
            Ok(message) => {
                let request = match &message.request {
                    ClientRequest::Call { id, method, params } => {
                        format!(
                            "call id={id} method={method} params={}",
                            serde_json::from_str::<Value>(&params.to_string())
                                .map_or_else(|_| format!("raw:{params}"), |v| v.to_string())
                        )
                    }
                    ClientRequest::Subscribe { id, streams } => {
                        format!("subscribe id={id} streams={streams:?}")
                    }
                    ClientRequest::Cancel { id, request_id } => {
                        format!("cancel id={id} request_id={request_id}")
                    }
                    ClientRequest::Release { id } => format!("release id={id}"),
                    ClientRequest::Shutdown { id } => format!("shutdown id={id}"),
                };
                format!(
                    "Ok({request} route={:?} validate={:?})",
                    message.route,
                    message.validate()
                )
            }
        }
    }

    // Captured from the derived (flatten + internally tagged) decoder this
    // replaced; messages and positions are part of protocol-error output.
    #[test]
    fn record_decoding_matches_the_previous_decoder() {
        for (input, expected) in [
            (
                r#"{"op":"call","id":"1","method":"m","params":{"b":1,"a":[1,2]}}"#,
                r#"Ok(call id=1 method=m params={"a":[1,2],"b":1} route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m"}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","params":null}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"id":"1","method":"m"}"#,
                r#"Err(missing field `op` at line 1 column 23)"#,
            ),
            (
                r#"{"op":"bogus","id":"1"}"#,
                r#"Err(unknown variant `bogus`, expected one of `call`, `subscribe`, `cancel`, `release`, `shutdown` at line 1 column 23)"#,
            ),
            (
                r#"{"op":"call","method":"m"}"#,
                r#"Err(missing field `id` at line 1 column 26)"#,
            ),
            (
                r#"{"op":"call","id":"1"}"#,
                r#"Err(missing field `method` at line 1 column 22)"#,
            ),
            (
                r#"{"op":"call","id":5,"method":"m"}"#,
                r#"Err(invalid type: integer `5`, expected a string at line 1 column 33)"#,
            ),
            (
                r#"{"op":"subscribe","id":"1","streams":"x"}"#,
                r#"Err(invalid type: string "x", expected a sequence at line 1 column 41)"#,
            ),
            (
                r#"{"op":"subscribe","id":"1","streams":null}"#,
                r#"Err(invalid type: null, expected a sequence at line 1 column 42)"#,
            ),
            (
                r#"{"op":"subscribe","id":"1"}"#,
                r#"Ok(subscribe id=1 streams=[] route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"cancel","id":"1"}"#,
                r#"Err(missing field `request_id` at line 1 column 24)"#,
            ),
            (
                r#"{"op":"cancel","id":"1","request_id":"r"}"#,
                r#"Ok(cancel id=1 request_id=r route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"release","id":"1"}"#,
                r#"Ok(release id=1 route=None validate=Err("release requires a consumer route"))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":{"consumerId":"c","localId":"l","generation":1,"kind":"call"}}"#,
                r#"Ok(call id=1 method=m params=null route=Some(ClientRoute { consumer_id: "c", local_id: "l", generation: 1, kind: Call }) validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":{"consumerId":"c","localId":"l","generation":1,"kind":"call","x":1}}"#,
                r#"Err(unknown field `x`, expected one of `consumerId`, `localId`, `generation`, `kind` at line 1 column 107)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":{"consumerId":"c","localId":"l","generation":1,"kind":"bogus"}}"#,
                r#"Err(unknown variant `bogus`, expected one of `call`, `subscription`, `base-subscription`, `control` at line 1 column 104)"#,
            ),
            (
                r#"{"op":"call","id":"1","id":"2","method":"m"}"#,
                r#"Err(duplicate field `id` at line 1 column 44)"#,
            ),
            (
                r#"{"op":"call","op":"call","id":"1","method":"m"}"#,
                r#"Err(duplicate field `op` at line 1 column 47)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":null,"route":null}"#,
                r#"Err(duplicate field `route` at line 1 column 55)"#,
            ),
            (
                r#"[]"#,
                r#"Err(invalid type: sequence, expected struct ClientMessage at line 1 column 0)"#,
            ),
            (
                r#""x""#,
                r#"Err(invalid type: string "x", expected struct ClientMessage at line 1 column 3)"#,
            ),
            (
                r#"5"#,
                r#"Err(invalid type: integer `5`, expected struct ClientMessage at line 1 column 1)"#,
            ),
            (
                r#"null"#,
                r#"Err(invalid type: null, expected struct ClientMessage at line 1 column 4)"#,
            ),
            (r#"{}"#, r#"Err(missing field `op` at line 1 column 2)"#),
            (
                r#"{"op":"call","id":"1","method":"m","params":{}"#,
                r#"Err(EOF while parsing an object at line 1 column 46)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","extra":{"deep":[1,2,{"x":null}]}}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":0,"id":"1","method":"m"}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":7,"id":"1"}"#,
                r#"Err(invalid value: integer `7`, expected variant index 0 <= i < 5 at line 1 column 17)"#,
            ),
            (
                r#"{"op":null,"id":"1"}"#,
                r#"Err(invalid type: null, expected variant identifier at line 1 column 20)"#,
            ),
            (
                r#"{"op":"shutdown","id":"1","streams":5}"#,
                r#"Ok(shutdown id=1 route=None validate=Ok(()))"#,
            ),
            // Changed: params stay text, so an out-of-range number is the daemon's
            // validation error now, not a protocol error.
            (
                r#"{"op":"call","id":"1","method":"m","params":1e400}"#,
                r#"Ok(call id=1 method=m params=raw:1e400 route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"subscribe","id":"1","streams":["a",1]}"#,
                r#"Err(invalid type: integer `1`, expected a string at line 1 column 45)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","params":[1,2],"params":3}"#,
                r#"Err(duplicate field `params` at line 1 column 61)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":{"consumerId":"c"}}"#,
                r#"Err(missing field `localId` at line 1 column 61)"#,
            ),
            (
                r#"{"op":"subscribe","id":"1","streams":["a"],"route":{"consumerId":"c","localId":"l","generation":1,"kind":"subscription"}}"#,
                r#"Ok(subscribe id=1 streams=["a"] route=Some(ClientRoute { consumer_id: "c", local_id: "l", generation: 1, kind: Subscription }) validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m"}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m", "params" : { "x" : 1 } }"#,
                r#"Ok(call id=1 method=m params={"x":1} route=None validate=Ok(()))"#,
            ),
            (
                r#"{"method":"m","id":"1","op":"call","params":"late"}"#,
                r#"Ok(call id=1 method=m params="late" route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"subscribe","id":"1","streams":["a"],"streams":["b"]}"#,
                r#"Err(duplicate field `streams` at line 1 column 59)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","streams":["a"],"streams":["b"]}"#,
                r#"Ok(call id=1 method=m params=null route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"bogus","id":5}"#,
                r#"Err(unknown variant `bogus`, expected one of `call`, `subscribe`, `cancel`, `release`, `shutdown` at line 1 column 21)"#,
            ),
            (
                r#"{"id":5,"op":"bogus"}"#,
                r#"Err(unknown variant `bogus`, expected one of `call`, `subscribe`, `cancel`, `release`, `shutdown` at line 1 column 21)"#,
            ),
            (
                r#"{"op":"cancel","id":"1","request_id":7}"#,
                r#"Err(invalid type: integer `7`, expected a string at line 1 column 39)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","route":5}"#,
                r#"Err(invalid type: integer `5`, expected struct ClientRoute at line 1 column 44)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":null}"#,
                r#"Err(invalid type: null, expected a string at line 1 column 36)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","params":{"a":1}} "#,
                r#"Ok(call id=1 method=m params={"a":1} route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m"} x"#,
                r#"Err(trailing characters at line 1 column 37)"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","params":"🦀"}"#,
                r#"Ok(call id=1 method=m params="🦀" route=None validate=Ok(()))"#,
            ),
            (
                r#"{"op":"call","id":"1","method":"m","params":12345678901234567890123}"#,
                r#"Ok(call id=1 method=m params=1.2345678901234568e+22 route=None validate=Ok(()))"#,
            ),
        ] {
            assert_eq!(outcome(input), expected, "{input}");
        }
    }

    #[test]
    fn call_params_keep_the_client_text() -> serde_json::Result<()> {
        let message: ClientMessage = serde_json::from_str(
            r#"{"op":"call","id":"1","method":"m","params":{"b":1, "a":"\u00e9"}}"#,
        )?;
        let ClientRequest::Call { params, .. } = message.request else {
            panic!("call expected");
        };
        assert_eq!(params.get(), r#"{"b":1, "a":"\u00e9"}"#);
        // Value-built records (tests, fixtures) still decode.
        let message: ClientMessage =
            serde_json::from_value(json!({"op":"call","id":"1","method":"m"}))?;
        let ClientRequest::Call { params, .. } = message.request else {
            panic!("call expected");
        };
        assert_eq!(params.get(), "null");
        Ok(())
    }
}
