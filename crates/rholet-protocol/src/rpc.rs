use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
    Null,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} ({code})")]
pub struct ErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

pub type RpcResult<T = Value> = Result<T, ErrorObject>;

impl ErrorObject {
    pub const PARSE: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
    pub const NOT_FOUND: i64 = -32001;
    pub const CONFLICT: i64 = -32002;
    pub const DISCONNECTED: i64 = -32003;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn internal(message: impl ToString) -> Self {
        Self::new(Self::INTERNAL, message.to_string())
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(Self::NOT_FOUND, message)
    }
    pub fn invalid_params(message: impl ToString) -> Self {
        Self::new(Self::INVALID_PARAMS, message.to_string())
    }
    pub fn method_not_found(method: &str) -> Self {
        Self::new(Self::METHOD_NOT_FOUND, format!("unknown method: {method}"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request {
        id: RpcId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: RpcId,
        result: RpcResult,
    },
}

#[derive(Deserialize)]
struct Raw {
    jsonrpc: String,
    #[serde(default, deserialize_with = "present")]
    id: Option<RpcId>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    error: Option<ErrorObject>,
}

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl Message {
    pub fn from_value(value: Value) -> Result<Self, ErrorObject> {
        let invalid = |m: &str| ErrorObject::new(ErrorObject::INVALID_REQUEST, m);
        let raw: Raw = serde_json::from_value(value).map_err(|e| invalid(&e.to_string()))?;
        if raw.jsonrpc != "2.0" {
            return Err(invalid("jsonrpc must be \"2.0\""));
        }
        match (raw.method, raw.id, raw.result, raw.error) {
            (Some(_), _, _, _)
                if !(raw.params.is_null() || raw.params.is_object() || raw.params.is_array()) =>
            {
                Err(invalid("params must be an object or an array"))
            }
            (Some(method), Some(id), None, None) => Ok(Self::Request {
                id,
                method,
                params: raw.params,
            }),
            (Some(method), None, None, None) => Ok(Self::Notification {
                method,
                params: raw.params,
            }),
            (None, Some(id), Some(result), None) => Ok(Self::Response {
                id,
                result: Ok(result),
            }),
            (None, Some(id), None, Some(error)) => Ok(Self::Response {
                id,
                result: Err(error),
            }),
            _ => Err(invalid("neither a request, a notification, nor a response")),
        }
    }

    pub fn parse(line: &str) -> Result<Self, ErrorObject> {
        let value =
            serde_json::from_str(line).map_err(|e| ErrorObject::new(ErrorObject::PARSE, e.to_string()))?;
        Self::from_value(value)
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Request { id, method, params } => {
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            }
            Self::Notification { method, params } => {
                json!({"jsonrpc": "2.0", "method": method, "params": params})
            }
            Self::Response {
                id,
                result: Ok(result),
            } => {
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            }
            Self::Response {
                id,
                result: Err(error),
            } => {
                json!({"jsonrpc": "2.0", "id": id, "error": error})
            }
        }
    }

    pub fn to_line(&self) -> String {
        self.to_value().to_string()
    }
}

pub fn parse_params<T: DeserializeOwned>(params: Value) -> RpcResult<T> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(ErrorObject::invalid_params)
}

#[cfg(test)]
mod tests {
    use super::{ErrorObject, Message, RpcId};
    use serde_json::{Value, json};

    #[test]
    fn distinguishes_requests_notifications_and_responses() {
        assert_eq!(
            Message::parse(r#"{"jsonrpc":"2.0","id":1,"method":"a"}"#),
            Ok(Message::Request {
                id: RpcId::Number(1),
                method: "a".into(),
                params: Value::Null
            })
        );
        assert_eq!(
            Message::parse(r#"{"jsonrpc":"2.0","method":"a","params":[1]}"#),
            Ok(Message::Notification {
                method: "a".into(),
                params: json!([1])
            })
        );
        assert_eq!(
            Message::parse(r#"{"jsonrpc":"2.0","id":"x","result":null}"#),
            Ok(Message::Response {
                id: RpcId::String("x".into()),
                result: Ok(Value::Null)
            })
        );
    }

    #[test]
    fn rejects_malformed_messages_with_the_specified_codes() {
        let code = |line| Message::parse(line).unwrap_err().code;
        assert_eq!(code("{"), -32700);
        assert_eq!(code(r#"{"id":1,"method":"a"}"#), -32600);
        assert_eq!(code(r#"{"jsonrpc":"1.0","id":1,"method":"a"}"#), -32600);
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1,"method":"a","params":3}"#),
            -32600
        );
        assert_eq!(code(r#"{"jsonrpc":"2.0","id":1}"#), -32600);
        assert_eq!(ErrorObject::internal("x").code, -32603);
        assert_eq!(ErrorObject::DISCONNECTED, -32003);
    }
}
