use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use reqwest::redirect;
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest},
    transport::streamable_http_client::{
        StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
    },
};
use sse_stream::{Error as SseError, Sse};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

type Headers = HashMap<HeaderName, HeaderValue>;

/// Request headers that the caller derived from the parameters of an extension method.
#[derive(Clone, Debug, Default)]
pub struct RoutingHeaders(pub BTreeMap<String, String>);

/// A value as the specification writes it into a header: plain when it survives the trip,
/// Base64 otherwise.
fn encode(value: &str) -> String {
    let survives = value.bytes().all(|b| (b' '..=b'~').contains(&b))
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if survives {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", BASE64_STANDARD.encode(value))
    }
}

/// Whether a configured header repeats what the transport sends. It cannot send anything else in
/// these headers, so other values are an error.
pub fn is_sent_anyway(name: &str, value: &str) -> Result<bool, String> {
    let has = |wanted| {
        value
            .split(',')
            .any(|part| part.split(';').next().unwrap().trim() == wanted)
    };
    let repeats = match &*name.to_ascii_lowercase() {
        "accept" => has("*/*") || (has("application/json") && has("text/event-stream")),
        "content-type" => has("application/json"),
        "mcp-session-id" | "last-event-id" => false,
        _ => return Ok(false),
    };
    if repeats {
        return Ok(true);
    }
    Err(format!(
        "MCP decides the header {name}; remove it from the configuration"
    ))
}

/// Redirects stay on the configured origin, because the configured headers often carry a key.
pub fn client() -> reqwest::Result<reqwest::Client> {
    let same_origin = redirect::Policy::custom(|attempt| {
        let first = attempt.previous().first().map(|url| url.origin());
        if attempt.previous().len() > 5 {
            attempt.error("too many redirects")
        } else if first.is_some_and(|origin| origin != attempt.url().origin()) {
            attempt.error("the server redirects to another origin")
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .user_agent(concat!("rholet/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .redirect(same_origin)
        .build()
}

/// Adds [`RoutingHeaders`], which the SDK knows only for the methods of the core protocol.
#[derive(Clone)]
pub struct RoutedClient(pub reqwest::Client);

fn routed(message: &ClientJsonRpcMessage, mut headers: Headers) -> Headers {
    if let ClientJsonRpcMessage::Request(request) = message
        && let ClientRequest::CustomRequest(request) = &request.request
        && let Some(RoutingHeaders(extra)) = request.extensions.get()
    {
        for (name, value) in extra {
            if let (Ok(name), Ok(value)) = (name.parse(), HeaderValue::from_str(&encode(value))) {
                headers.insert(name, value);
            }
        }
    }
    headers
}

type Failure = StreamableHttpError<reqwest::Error>;

impl StreamableHttpClient for RoutedClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        let limits = StreamableHttpResponseLimits::default();
        self.post_message_with_response_limits(uri, message, session_id, auth_header, custom_headers, limits)
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: Headers,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        let headers = routed(&message, custom_headers);
        self.0
            .post_message_with_response_limits(uri, message, session_id, auth_header, headers, limits)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<(), Failure> {
        self.0
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Failure> {
        self.0
            .get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: Headers,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Failure> {
        self.0
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::{encode, is_sent_anyway};

    #[test]
    fn headers_of_the_transport_may_only_be_repeated() {
        assert_eq!(is_sent_anyway("X-Key", "a"), Ok(false));
        assert_eq!(
            is_sent_anyway("Accept", "application/json, text/event-stream"),
            Ok(true)
        );
        assert_eq!(
            is_sent_anyway("content-type", "application/json; charset=utf-8"),
            Ok(true)
        );
        assert!(is_sent_anyway("accept", "application/json").is_err());
        assert!(is_sent_anyway("Mcp-Session-Id", "a").is_err());
    }

    #[test]
    fn header_values_that_would_be_altered_are_encoded() {
        assert_eq!(encode("issue.opened"), "issue.opened");
        assert_eq!(encode(" a"), "=?base64?IGE=?=");
        assert_eq!(encode("é"), "=?base64?w6k=?=");
        assert_eq!(encode("=?base64?w6k=?="), "=?base64?PT9iYXNlNjQ/dzZrPT89?=");
    }
}
