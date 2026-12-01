//! Request record decoding without serde's flatten/internally-tagged buffering,
//! which built a value tree of every record (up to 128 MiB) before `params`
//! became yet another tree. Fields are kept as JSON text until the `op` is
//! known; `params` is never parsed here.
//!
//! The phases and messages deliberately match the derived decoder this
//! replaces: `route` decodes as it is read, then `op` is resolved, then the
//! operation's own fields decode in record order, then missing fields are
//! reported in declaration order. Errors raised after the record was read
//! carry the position of its closing brace, as before.
use super::{ClientMessage, ClientRequest, ClientRoute};
use serde::de::{self, DeserializeOwned, IgnoredAny, MapAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, value::RawValue};
use std::fmt;

const OPS: &[&str] = &["call", "subscribe", "cancel", "release", "shutdown"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Op,
    Id,
    Method,
    Params,
    Streams,
    RequestId,
    Route,
    Other,
}

impl Field {
    const fn name(self) -> &'static str {
        match self {
            Self::Op => "op",
            Self::Id => "id",
            Self::Method => "method",
            Self::Params => "params",
            Self::Streams => "streams",
            Self::RequestId => "request_id",
            Self::Route => "route",
            Self::Other => "",
        }
    }
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;
        impl Visitor<'_> for FieldVisitor {
            type Value = Field;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("field identifier")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Field, E> {
                Ok(match value {
                    "op" => Field::Op,
                    "id" => Field::Id,
                    "method" => Field::Method,
                    "params" => Field::Params,
                    "streams" => Field::Streams,
                    "request_id" => Field::RequestId,
                    "route" => Field::Route,
                    _ => Field::Other,
                })
            }
        }
        deserializer.deserialize_identifier(FieldVisitor)
    }
}

impl<'de> Deserialize<'de> for ClientMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(MessageVisitor)
    }
}

struct MessageVisitor;

impl<'de> Visitor<'de> for MessageVisitor {
    type Value = ClientMessage;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("struct ClientMessage")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ClientMessage, A::Error> {
        let mut route: Option<Option<ClientRoute>> = None;
        let mut fields: Vec<(Field, Box<RawValue>)> = Vec::new();
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Route => {
                    if route.is_some() {
                        return Err(de::Error::duplicate_field("route"));
                    }
                    route = Some(map.next_value()?);
                }
                // Validated as JSON, otherwise ignored, as before.
                Field::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
                field => fields.push((field, map.next_value()?)),
            }
        }
        Ok(ClientMessage {
            request: request(fields)?,
            route: route.flatten(),
        })
    }
}

#[derive(Clone, Copy)]
enum Op {
    Call,
    Subscribe,
    Cancel,
    Release,
    Shutdown,
}

impl Op {
    const ALL: [Self; 5] = [
        Self::Call,
        Self::Subscribe,
        Self::Cancel,
        Self::Release,
        Self::Shutdown,
    ];

    /// Declaration order of each operation's fields.
    const fn fields(self) -> &'static [Field] {
        match self {
            Self::Call => &[Field::Id, Field::Method, Field::Params],
            Self::Subscribe => &[Field::Id, Field::Streams],
            Self::Cancel => &[Field::Id, Field::RequestId],
            Self::Release | Self::Shutdown => &[Field::Id],
        }
    }
}

#[derive(Default)]
struct Fields {
    id: Option<String>,
    method: Option<String>,
    params: Option<Box<RawValue>>,
    streams: Option<Vec<String>>,
    request_id: Option<String>,
}

impl Fields {
    fn is_set(&self, field: Field) -> bool {
        match field {
            Field::Id => self.id.is_some(),
            Field::Method => self.method.is_some(),
            Field::Params => self.params.is_some(),
            Field::Streams => self.streams.is_some(),
            Field::RequestId => self.request_id.is_some(),
            Field::Op | Field::Route | Field::Other => false,
        }
    }

    fn take<E: de::Error>(&mut self, field: Field, raw: Box<RawValue>) -> Result<(), E> {
        match field {
            Field::Id => self.id = Some(decode(&raw)?),
            Field::Method => self.method = Some(decode(&raw)?),
            Field::Params => self.params = Some(raw),
            Field::Streams => self.streams = Some(decode(&raw)?),
            Field::RequestId => self.request_id = Some(decode(&raw)?),
            Field::Op | Field::Route | Field::Other => {}
        }
        Ok(())
    }

    fn into_request<E: de::Error>(self, op: Op) -> Result<ClientRequest, E> {
        let required = |value: Option<String>, field: Field| {
            value.ok_or_else(|| E::missing_field(field.name()))
        };
        let id = required(self.id, Field::Id)?;
        Ok(match op {
            Op::Call => ClientRequest::Call {
                id,
                method: required(self.method, Field::Method)?,
                params: self.params.unwrap_or_else(|| RawValue::NULL.to_owned()),
            },
            Op::Subscribe => ClientRequest::Subscribe {
                id,
                streams: self.streams.unwrap_or_default(),
            },
            Op::Cancel => ClientRequest::Cancel {
                id,
                request_id: required(self.request_id, Field::RequestId)?,
            },
            Op::Release => ClientRequest::Release { id },
            Op::Shutdown => ClientRequest::Shutdown { id },
        })
    }
}

fn request<E: de::Error>(fields: Vec<(Field, Box<RawValue>)>) -> Result<ClientRequest, E> {
    let op = find_op(&fields)?;
    let mut values = Fields::default();
    for (field, raw) in fields {
        if !op.fields().contains(&field) {
            continue;
        }
        if values.is_set(field) {
            return Err(E::duplicate_field(field.name()));
        }
        values.take(field, raw)?;
    }
    values.into_request(op)
}

/// The operation tag, which decides the fields that the rest may contain.
fn find_op<E: de::Error>(fields: &[(Field, Box<RawValue>)]) -> Result<Op, E> {
    let mut tags = fields.iter().filter(|(field, _)| *field == Field::Op);
    let (_, raw) = tags.next().ok_or_else(|| E::missing_field("op"))?;
    let op = decode_op(raw)?;
    match tags.next() {
        Some(_) => Err(E::duplicate_field("op")),
        None => Ok(op),
    }
}

/// A tag accepts a variant name or index, like a derived variant identifier.
fn decode_op<E: de::Error>(raw: &RawValue) -> Result<Op, E> {
    let expected = "variant identifier";
    match decode::<Value, E>(raw)? {
        Value::String(name) => OPS
            .iter()
            .position(|op| *op == name)
            .map(|index| Op::ALL[index])
            .ok_or_else(|| E::unknown_variant(&name, OPS)),
        Value::Number(number) => match (number.as_u64(), number.as_i64()) {
            (Some(index), _) => usize::try_from(index)
                .ok()
                .and_then(|index| Op::ALL.get(index).copied())
                .ok_or_else(|| {
                    E::invalid_value(Unexpected::Unsigned(index), &"variant index 0 <= i < 5")
                }),
            (None, Some(signed)) => Err(E::invalid_type(Unexpected::Signed(signed), &expected)),
            (None, None) => Err(E::invalid_type(
                Unexpected::Float(number.as_f64().unwrap_or(f64::NAN)),
                &expected,
            )),
        },
        Value::Null => Err(E::invalid_type(Unexpected::Unit, &expected)),
        Value::Bool(flag) => Err(E::invalid_type(Unexpected::Bool(flag), &expected)),
        Value::Array(_) => Err(E::invalid_type(Unexpected::Seq, &expected)),
        Value::Object(_) => Err(E::invalid_type(Unexpected::Map, &expected)),
    }
}

/// Decode one already-read field. Its error is re-raised without the field's
/// own position, so the record reader reports it where the record ends.
fn decode<T: DeserializeOwned, E: de::Error>(raw: &RawValue) -> Result<T, E> {
    serde_json::from_str(raw.get()).map_err(|error| {
        let message = error.to_string();
        let position = format!(" at line {} column {}", error.line(), error.column());
        E::custom(match message.strip_suffix(&position) {
            Some(message) if error.line() != 0 => message.to_owned(),
            _ => message,
        })
    })
}
