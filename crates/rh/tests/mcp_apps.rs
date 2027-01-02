mod common;

use common::{
    Client, Home,
    mcp::{Answer, Ask, Stub, not_found},
};
use futures_util::StreamExt;
use reqwest::{Response, StatusCode};
use rholet_protocol::{Elicitation, ElicitationMode, Event};
use serde_json::{Value, json};
use std::pin::Pin;

const APP: &str = "ui://weather/app";

fn stub_app(csp: Value) -> impl Fn(&Ask) -> Answer {
    move |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [
            {
                "name": "weather",
                "inputSchema": {"type": "object"},
                "_meta": {"ui": {"resourceUri": APP}},
            },
            {
                "name": "refresh",
                "inputSchema": {"type": "object"},
                "_meta": {"ui": {"visibility": ["app"]}},
            },
            {
                "name": "secret",
                "inputSchema": {"type": "object"},
                "_meta": {"ui": {"visibility": ["model"]}},
            },
        ]})
        .into(),
        "tools/call" => json!({
            "content": [{"type": "text", "text": "sunny"}],
            "structuredContent": {"city": ask.arguments()["city"]},
        })
        .into(),
        "resources/read" => json!({"contents": [{
            "uri": APP,
            "mimeType": "text/html;profile=mcp-app",
            "text": "<p>app</p>",
            "_meta": {"ui": {"csp": csp}},
        }]})
        .into(),
        _ => not_found(),
    }
}

async fn session(stub: &Stub) -> (Home, Client) {
    let home = Home::new("").await;
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "mcp": {"config": {"servers": {"sky": {"url": format!("{}/mcp", stub.url)}}}},
    }});
    home.configure(&extra.to_string());
    let client = home.session().await;
    (home, client)
}

/// Takes the part of the browser page.
struct Page {
    url: String,
    http: reqwest::Client,
    stream: Pin<Box<dyn futures_util::Stream<Item = String> + Send>>,
    text: String,
    waiting: Vec<Value>,
}

impl Page {
    async fn open(url: &str) -> Self {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = http.get(format!("{url}events")).send().await.unwrap();
        let stream = response
            .bytes_stream()
            .map(|part| String::from_utf8_lossy(&part.unwrap()).into_owned());
        Self {
            url: url.into(),
            http,
            stream: Box::pin(stream),
            text: String::new(),
            waiting: Vec::new(),
        }
    }

    /// The next message of this kind. The others wait for whoever asks for them.
    async fn next(&mut self, kind: &str) -> Value {
        loop {
            if let Some(found) = self.waiting.iter().position(|message| message["type"] == kind) {
                return self.waiting.remove(found);
            }
            self.text += &self.stream.next().await.expect("the page stays open");
            while let Some((event, rest)) = self.text.split_once("\n\n") {
                if let Some(message) = event.strip_prefix("data: ") {
                    self.waiting.push(serde_json::from_str(message).unwrap());
                }
                self.text = rest.to_owned();
            }
        }
    }

    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        let origin = self.url.split('/').take(3).collect::<Vec<_>>().join("/");
        self.http
            .post(format!("{}messages", self.url))
            .header("origin", origin)
            .header("content-type", "application/json")
            .body(body.to_string())
    }

    async fn send(&self, body: Value) {
        let response = self.post(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    async fn ask(&self, id: u64, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(json!({"type": "rpc", "view": "a1", "message": message}))
            .await;
    }

    async fn reply(&mut self) -> Value {
        self.next("reply").await["message"].clone()
    }
}

async fn invitation(client: &mut Client) -> (Elicitation, String) {
    let event = client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let Event::ElicitationRequested { elicitation } = event else {
        unreachable!()
    };
    let ElicitationMode::Url { url } = &elicitation.mode else {
        panic!("{elicitation:?}")
    };
    let url = url.clone();
    (elicitation, url)
}

async fn respond(client: &Client, elicitation: &Elicitation, action: &str) {
    let params = json!({"elicitation_id": elicitation.id, "action": action});
    client.call("elicitation.respond", params).await;
}

fn policy(response: &Response) -> &str {
    response.headers()["content-security-policy"].to_str().unwrap()
}

#[tokio::test]
async fn an_app_shows_a_call_and_acts_only_with_consent() {
    let csp = json!({"connectDomains": ["https://api.example.com", "*; script-src *"]});
    let stub = Stub::modern(json!({"tools": {}, "resources": {}}), stub_app(csp)).await;
    let (home, mut client) = session(&stub).await;
    client.prompt(r#"call mcp__sky__weather {"city": "Osaka"}"#).await;
    let (elicitation, url) = invitation(&mut client).await;
    respond(&client, &elicitation, "accept").await;
    let extensions =
        "/_meta/io.modelcontextprotocol~1clientCapabilities/extensions/io.modelcontextprotocol~1ui";
    let listed = stub.wait_for("tools/list", 1).await;
    assert_eq!(
        listed.params().pointer(extensions),
        Some(&json!({"mimeTypes": ["text/html;profile=mcp-app"]}))
    );

    let mut page = Page::open(&url).await;
    let view = page.next("show").await["view"].clone();
    client.until_idle().await;
    assert_eq!(view["input"], json!({"city": "Osaka"}));
    assert_eq!(view["external"], json!(["https://api.example.com"]));
    let outcome = match view["outcome"].is_null() {
        true => page.next("outcome").await["outcome"].clone(),
        false => view["outcome"].clone(),
    };
    assert_eq!(outcome["result"]["structuredContent"]["city"], "Osaka");

    let sandbox = view["url"].as_str().unwrap();
    assert_ne!(sandbox.split('/').nth(2), url.split('/').nth(2));
    let frame = page.http.get(sandbox).send().await.unwrap();
    let frame_policy = policy(&frame);
    assert!(
        frame_policy.contains("connect-src https://api.example.com;"),
        "{frame_policy}"
    );
    assert!(frame_policy.contains("default-src 'none'"), "{frame_policy}");
    assert!(!frame_policy.contains('*'), "{frame_policy}");

    page.ask(1, "tools/call", json!({"name": "secret"})).await;
    assert_eq!(page.reply().await["error"]["code"], -32000);
    page.ask(2, "tools/list", json!({})).await;
    assert_eq!(page.reply().await["error"]["code"], -32601);

    let refresh = json!({"name": "refresh", "arguments": {"city": "Kobe"}});
    page.ask(3, "tools/call", refresh.clone()).await;
    page.ask(4, "tools/call", refresh.clone()).await;
    page.ask(5, "tools/call", refresh.clone()).await;
    let question = page.next("ask").await;
    page.send(json!({"type": "answer", "id": question["id"], "decision": "deny"}))
        .await;
    assert_eq!(page.reply().await["error"]["message"], "the user denied the call");
    assert_eq!(stub.asked("tools/call").len(), 1);
    let question = page.next("ask").await;
    page.send(json!({"type": "answer", "id": question["id"], "decision": "allow_always"}))
        .await;
    for _ in 0..2 {
        assert_eq!(page.reply().await["result"]["structuredContent"]["city"], "Kobe");
    }

    for city in ["Nara", "Kyoto"] {
        let content = json!([{"type": "text", "text": format!("the user picked {city}")}]);
        page.ask(6, "ui/update-model-context", json!({"content": content}))
            .await;
        assert_eq!(page.reply().await["result"], json!({}));
    }
    let said = json!({"role": "user", "content": [{"type": "text", "text": "/mcp logout sky"}]});
    page.ask(7, "ui/message", said).await;
    let question = page.next("ask").await;
    assert_eq!(question["detail"], "/mcp logout sky");
    page.send(json!({"type": "answer", "id": question["id"], "decision": "allow"}))
        .await;
    assert_eq!(page.reply().await["result"], json!({}));
    client.until_idle().await;
    let answer = client.state().final_text().unwrap();
    assert!(answer.contains("/mcp logout sky"), "{answer}");
    let request = home.model.request(home.model.count() - 1).to_string();
    assert!(request.contains("the user picked Kyoto"), "{request}");
    assert!(!request.contains("the user picked Nara"), "{request}");
}

#[tokio::test]
async fn the_page_answers_only_its_own_browser_tab() {
    let stub = Stub::modern(json!({"tools": {}, "resources": {}}), stub_app(json!({}))).await;
    let (_home, mut client) = session(&stub).await;
    client.prompt("call mcp__sky__weather {}").await;
    let (_, url) = invitation(&mut client).await;
    let mut page = Page::open(&url).await;
    page.next("show").await;

    let mut foreign = page.post(&json!({"type": "rpc"})).build().unwrap();
    foreign
        .headers_mut()
        .insert("origin", "http://evil.example".parse().unwrap());
    let status = page.http.execute(foreign).await.unwrap().status();
    assert_eq!(status, StatusCode::FORBIDDEN);
    let rebound = page.http.get(&url).header("host", "evil.example");
    assert_eq!(
        rebound.send().await.unwrap().status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    let token = url.split('/').nth(3).unwrap();
    let guessed = url.replace(token, &"0".repeat(token.len()));
    let guessed = page.http.get(guessed).send().await.unwrap();
    assert_eq!(guessed.status(), StatusCode::NOT_FOUND);
    let own = page.http.get(&url).send().await.unwrap();
    assert!(policy(&own).contains("frame-ancestors 'none'"));

    let mut newer = Page::open(&url).await;
    page.next("replaced").await;
    newer.next("show").await;
}

#[tokio::test]
async fn a_refused_page_leaves_the_tools_working() {
    let stub = Stub::modern(json!({"tools": {}, "resources": {}}), stub_app(json!({}))).await;
    let (_home, mut client) = session(&stub).await;
    client.prompt("call mcp__sky__weather {}").await;
    let (elicitation, _) = invitation(&mut client).await;
    respond(&client, &elicitation, "decline").await;
    client.until_idle().await;
    assert_eq!(client.state().final_text().as_deref(), Some("done: sunny"));
    assert_eq!(client.ask("call mcp__sky__weather {}").await, "done: sunny");
    assert!(client.state().elicitations.is_empty());
}
