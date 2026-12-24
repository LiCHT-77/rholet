use super::{Resource, Resources, Rid, Utf8Stream, parse};
use crate::host::{OpResult, PluginError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, error::Error, rc::Rc, sync::LazyLock, time::Duration};
use tokio::sync::Mutex;

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("rholet/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(300))
        .build()
        .expect("the TLS backend initializes")
});

pub struct Body(Mutex<(reqwest::Response, Utf8Stream)>);

#[derive(Deserialize)]
struct Request {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    body: Option<String>,
    timeout_ms: Option<u64>,
}

fn failure(e: reqwest::Error) -> PluginError {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    PluginError {
        name: "NetworkError".into(),
        message,
        retryable: !(e.is_builder() || e.is_redirect()),
    }
}

impl Resources {
    pub(super) async fn http_request(&self, args: Value) -> OpResult {
        let args: Request = parse(args)?;
        let method = args
            .method
            .to_uppercase()
            .parse::<reqwest::Method>()
            .map_err(PluginError::new)?;
        let mut request = CLIENT.request(method, &args.url);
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
        let rid = self.insert(Resource::Http(Rc::new(Body(Mutex::new((
            response,
            Utf8Stream::default(),
        ))))));
        Ok(json!({"status": status, "headers": headers, "rid": rid}))
    }

    pub(super) async fn http_read(&self, args: Value) -> OpResult {
        let body = self.http(parse::<Rid>(args)?.rid)?;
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
}
