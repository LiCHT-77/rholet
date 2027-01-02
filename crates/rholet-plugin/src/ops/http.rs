use crate::error;
use crate::ops::resources;
use crate::ops::utf8;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, error::Error, rc::Rc, sync::LazyLock, time::Duration};
use tokio::sync::Mutex;

static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("rholet/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| explain_client_failure(&e))
});

fn chain(e: &reqwest::Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    message
}

fn explain_client_failure(e: &reqwest::Error) -> String {
    let detail = chain(e);
    let advice = if detail.contains("No CA certificates were loaded from the system") {
        " HTTPS requires CA certificates. Install the ca-certificates package \
         (on Debian/Ubuntu: apt-get update && apt-get install -y ca-certificates) \
         or point SSL_CERT_FILE at a CA certificate bundle."
    } else {
        ""
    };
    format!("cannot initialize the HTTP client: {detail}.{advice}")
}

fn client() -> Result<&'static reqwest::Client, error::PluginError> {
    CLIENT.as_ref().map_err(|message| error::PluginError {
        name: "NetworkError".into(),
        message: message.clone(),
        retryable: false,
    })
}

pub struct Body(Mutex<(reqwest::Response, utf8::Utf8Stream)>);

#[derive(Deserialize)]
struct Request {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    body: Option<String>,
    timeout_ms: Option<u64>,
}

fn failure(e: reqwest::Error) -> error::PluginError {
    let message = chain(&e);
    error::PluginError {
        name: "NetworkError".into(),
        message,
        retryable: !(e.is_builder() || e.is_redirect()),
    }
}

pub async fn request(resources: &resources::Resources, args: Value) -> error::OpResult {
    let args: Request = resources::parse(args)?;
    let method = args
        .method
        .to_uppercase()
        .parse::<reqwest::Method>()
        .map_err(error::PluginError::new)?;
    let mut request = client()?.request(method, &args.url);
    for (name, value) in &args.headers {
        request = request.header(name, value);
    }
    if let Some(body) = args.body {
        request = request.body(body);
    }
    if let Some(ms) = args.timeout_ms {
        request = request.timeout(Duration::from_millis(ms));
    }
    let response = request.send().await.map_err(failure)?;
    let status = response.status().as_u16();
    let headers: BTreeMap<_, _> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let rid = resources.insert(Body(Mutex::new((response, utf8::Utf8Stream::default()))));
    Ok(json!({"status": status, "headers": headers, "rid": rid}))
}

pub async fn read(resources: &resources::Resources, args: Value) -> error::OpResult {
    let body: Rc<Body> = resources.get(
        resources::parse::<resources::Rid>(args)?.rid,
        "the response body is closed",
    )?;
    let (response, utf8) = &mut *body.0.lock().await;
    loop {
        let (text, done) = match response.chunk().await.map_err(failure)? {
            Some(bytes) => (utf8.push(&bytes), false),
            None => (utf8.finish(), true),
        };
        if !text.is_empty() {
            return Ok(text.into());
        }
        if done {
            return Ok(Value::Null);
        }
    }
}
