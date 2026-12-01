//! Canonical payload-oriented envelopes. Domain fields can never overwrite identity.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ApiError, ApiIdentity, Correlation};

#[derive(Debug, Serialize, JsonSchema)]
pub struct Event<T> {
    protocol: &'static str,
    version: u32,
    stream: String,
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    subscription_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    data: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ApiError>,
}

impl<T> Event<T> {
    #[must_use]
    pub fn new(
        api: ApiIdentity,
        stream: &str,
        event: &str,
        correlation: Correlation<'_>,
        data: T,
    ) -> Self {
        let (subscription_id, request_id) = match correlation {
            Correlation::None => (None, None),
            Correlation::Subscription(id) => (Some(id.into()), None),
            Correlation::Request(id) => (None, Some(id.into())),
            Correlation::Both {
                subscription_id,
                request_id,
            } => (Some(subscription_id.into()), Some(request_id.into())),
        };
        Self {
            protocol: api.protocol,
            version: api.version,
            stream: stream.into(),
            event: event.into(),
            subscription_id,
            request_id,
            data,
            error: None,
        }
    }
    #[must_use]
    pub fn with_error(mut self, error: ApiError) -> Self {
        self.error = Some(error);
        self
    }
}

impl<T: Serialize> Event<T> {
    pub fn into_value(self) -> serde_json::Result<Value> {
        serde_json::to_value(self)
    }
}

/// Explicit event body for sources which can publish either state or an error.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EventBody {
    pub data: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}
impl EventBody {
    #[must_use]
    pub fn data(data: Value) -> Self {
        Self { data, error: None }
    }
    #[must_use]
    pub fn error(error: ApiError) -> Self {
        Self {
            data: serde_json::json!({}),
            error: Some(error),
        }
    }
    #[must_use]
    pub fn envelope(
        self,
        api: ApiIdentity,
        stream: &str,
        event: &str,
        correlation: Correlation<'_>,
    ) -> Event<Value> {
        let mut envelope = Event::new(api, stream, event, correlation, self.data);
        envelope.error = self.error;
        envelope
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Gap {
    pub reason: GapReason,
    /// Decimal string: loss counters must survive JavaScript without rounding.
    pub dropped_events: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum GapReason {
    SubscriberLag,
    SourceReset,
}

impl Gap {
    #[must_use]
    pub fn lagged(dropped_events: u64) -> Self {
        Self {
            reason: GapReason::SubscriberLag,
            dropped_events: dropped_events.to_string(),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Success<T> {
    protocol: &'static str,
    version: u32,
    ok: bool,
    data: T,
}
impl<T> Success<T> {
    #[must_use]
    pub const fn new(api: ApiIdentity, data: T) -> Self {
        Self {
            protocol: api.protocol,
            version: api.version,
            ok: true,
            data,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Failure {
    protocol: &'static str,
    version: u32,
    ok: bool,
    error: ApiError,
}
impl Failure {
    #[must_use]
    pub const fn new(api: ApiIdentity, error: ApiError) -> Self {
        Self {
            protocol: api.protocol,
            version: api.version,
            ok: false,
            error,
        }
    }
}

/// An event envelope whose `data` was encoded once, so every subscriber of
/// one publication shares that text instead of encoding its own copy.
///
/// It serializes exactly as `Event::<T>::into_value` would after the value
/// tree is written out: keys in sorted order, absent correlations omitted.
#[derive(Debug, Clone)]
pub struct SharedEvent {
    api: ApiIdentity,
    stream: String,
    event: String,
    subscription_id: Option<String>,
    request_id: Option<String>,
    data: std::sync::Arc<serde_json::value::RawValue>,
    error: Option<Value>,
}

impl SharedEvent {
    #[must_use]
    pub fn new(
        api: ApiIdentity,
        stream: &str,
        event: &str,
        correlation: Correlation<'_>,
        data: std::sync::Arc<serde_json::value::RawValue>,
    ) -> Self {
        let (subscription_id, request_id) = match correlation {
            Correlation::None => (None, None),
            Correlation::Subscription(id) => (Some(id.into()), None),
            Correlation::Request(id) => (None, Some(id.into())),
            Correlation::Both {
                subscription_id,
                request_id,
            } => (Some(subscription_id.into()), Some(request_id.into())),
        };
        Self {
            api,
            stream: stream.into(),
            event: event.into(),
            subscription_id,
            request_id,
            data,
            error: None,
        }
    }
    #[must_use]
    pub fn with_error(mut self, error: ApiError) -> Self {
        self.error = Some(error.into_value());
        self
    }
    #[must_use]
    pub fn stream(&self) -> &str {
        &self.stream
    }
    #[must_use]
    pub fn subscription_id(&self) -> Option<&str> {
        self.subscription_id.as_deref()
    }
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }
    #[must_use]
    pub fn data(&self) -> &serde_json::value::RawValue {
        &self.data
    }
}

impl Serialize for SharedEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // Sorted, as a serde_json value tree writes its keys.
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("data", &*self.data)?;
        if let Some(error) = &self.error {
            map.serialize_entry("error", error)?;
        }
        map.serialize_entry("event", &self.event)?;
        map.serialize_entry("protocol", self.api.protocol)?;
        if let Some(id) = &self.request_id {
            map.serialize_entry("request_id", id)?;
        }
        map.serialize_entry("stream", &self.stream)?;
        if let Some(id) = &self.subscription_id {
            map.serialize_entry("subscription_id", id)?;
        }
        map.serialize_entry("version", &self.api.version)?;
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Gap, SharedEvent};
    use crate::{ApiError, ApiIdentity, Correlation};
    use serde_json::{json, value::RawValue};
    use std::sync::Arc;

    // A shared envelope is the same text a value-tree envelope produced.
    #[test]
    fn shared_event_text_matches_the_value_envelope() -> serde_json::Result<()> {
        let api = ApiIdentity::new("bar-api", 1);
        let data = json!({"z": [1.5, null], "a": "é \"q\"\n", "m": {"y": true, "b": 2}});
        for correlation in [
            Correlation::None,
            Correlation::Subscription("s-1"),
            Correlation::Request("r-1"),
            Correlation::Both {
                subscription_id: "s-1",
                request_id: "r-1",
            },
        ] {
            let encoded: Arc<RawValue> = RawValue::from_string(data.to_string())?.into();
            let value =
                Event::new(api, "x.changed", "changed", correlation, data.clone()).into_value()?;
            let shared = SharedEvent::new(api, "x.changed", "changed", correlation, encoded);
            assert_eq!(serde_json::to_string(&shared)?, value.to_string());
            let error = ApiError::new("busy", "later").with_retryable(true);
            let mut value =
                Event::new(api, "x.changed", "gap", correlation, Gap::lagged(3)).into_value()?;
            value["error"] = serde_json::to_value(&error)?;
            let gap: Arc<RawValue> =
                RawValue::from_string(serde_json::to_value(Gap::lagged(3))?.to_string())?.into();
            let shared =
                SharedEvent::new(api, "x.changed", "gap", correlation, gap).with_error(error);
            assert_eq!(serde_json::to_string(&shared)?, value.to_string());
        }
        Ok(())
    }
}
