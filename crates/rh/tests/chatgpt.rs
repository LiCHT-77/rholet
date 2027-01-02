mod common;

use aws_lc_rs::{
    digest::{SHA256, digest},
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use common::{Client, Home, eventually, merge_json};
use reqwest::Url;
use rholet_protocol::{TurnOutcome, now_ms};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    os::unix::fs::PermissionsExt,
    process::{Output, Stdio},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time,
};

const AUTO: &str = r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#;
const PLAN: &str = "openid email offline_access resource.invoke chatgpt.tokens.use.direct";

static KEY: LazyLock<KeyPair> = LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());
static STRANGER: LazyLock<KeyPair> = LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());

type Form = HashMap<String, String>;

struct Script {
    subject: &'static str,
    scope: &'static str,
    signer: &'static LazyLock<KeyPair>,
    expires_in: u64,
    replies: VecDeque<(u16, Value)>,
    authorization: Form,
    arrived: usize,
    grants: usize,
    refresh_token: String,
    access_token: String,
    forms: Vec<(String, Form)>,
    requests: Vec<Value>,
    visits: Vec<(String, Instant)>,
    /// Answers given once instead of the usual one, by path. Status 0 hangs up.
    faults: VecDeque<(&'static str, u16, Value)>,
}

/// OpenAI as Rholet sees it: the sign-in service and the API.
#[derive(Clone)]
struct OpenAi {
    url: String,
    script: Arc<Mutex<Script>>,
}

fn sign(key: &KeyPair, claims: &Value) -> String {
    let encode = |part: &Value| BASE64.encode(part.to_string());
    let signed = format!(
        "{}.{}",
        encode(&json!({"alg": "RS256", "kid": "k1"})),
        encode(claims)
    );
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", BASE64.encode(signature))
}

impl OpenAi {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let this = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            script: Arc::new(Mutex::new(Script {
                subject: "user-1",
                scope: PLAN,
                signer: &KEY,
                expires_in: 3600,
                replies: VecDeque::new(),
                authorization: Form::new(),
                arrived: 0,
                grants: 0,
                refresh_token: String::new(),
                access_token: String::new(),
                forms: Vec::new(),
                requests: Vec::new(),
                visits: Vec::new(),
                faults: VecDeque::new(),
            })),
        };
        let server = this.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let server = server.clone();
                tokio::spawn(async move { server.serve(stream).await });
            }
        });
        this
    }

    async fn serve(&self, mut stream: TcpStream) -> Option<()> {
        let mut data = Vec::new();
        let (head, body) = loop {
            if stream.read_buf(&mut data).await.ok()? == 0 {
                return None;
            }
            let text = String::from_utf8_lossy(&data);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |l| l.parse().unwrap());
            if body.len() >= length {
                break (head.to_owned(), body.to_owned());
            }
        };
        let path = head.split(' ').nth(1)?;
        let bearer = head
            .lines()
            .find_map(|l| l.strip_prefix("authorization: Bearer "));
        if path == "/auth/token" {
            self.set(|s| s.arrived += 1);
            time::sleep(Duration::from_millis(200)).await;
        }
        let (status, body) = match self.fault(path) {
            Some((0, _)) => return None,
            Some(fault) => fault,
            None => self.answer(path, bearer, &body),
        };
        let (kind, body) = match body {
            Value::Array(events) => (
                "text/event-stream",
                events.iter().map(|e| format!("data: {e}\n\n")).collect(),
            ),
            body => ("application/json", body.to_string()),
        };
        let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n");
        stream.write_all((head + &body).as_bytes()).await.ok()
    }

    fn fault(&self, path: &str) -> Option<(u16, Value)> {
        let mut script = self.script.lock().unwrap();
        script.visits.push((path.into(), Instant::now()));
        let (_, status, body) = script.faults.pop_front_if(|(at, ..)| *at == path)?;
        Some((status, body))
    }

    fn answer(&self, path: &str, bearer: Option<&str>, body: &str) -> (u16, Value) {
        let url = &self.url;
        let mut script = self.script.lock().unwrap();
        let form = || -> Form {
            let url = Url::parse(&format!("http://x/?{body}")).unwrap();
            url.query_pairs().into_owned().collect()
        };
        match path {
            "/.well-known/openid-configuration" => (
                200,
                json!({
                    "issuer": url,
                    "authorization_endpoint": format!("{url}/auth/authorize"),
                    "token_endpoint": format!("{url}/auth/token"),
                    "revocation_endpoint": format!("{url}/auth/revoke"),
                    "jwks_uri": format!("{url}/keys"),
                }),
            ),
            "/keys" => {
                let key = KEY.public_key();
                let n = BASE64.encode(key.modulus().big_endian_without_leading_zero());
                let e = BASE64.encode(key.exponent().big_endian_without_leading_zero());
                (
                    200,
                    json!({"keys": [{"kid": "k1", "kty": "RSA", "alg": "RS256", "use": "sig", "n": n, "e": e}]}),
                )
            }
            "/auth/token" => {
                let form = form();
                script.forms.push((path.into(), form.clone()));
                let valid = match form["grant_type"].as_str() {
                    "refresh_token" => form["refresh_token"] == script.refresh_token,
                    _ => {
                        let challenge = BASE64.encode(digest(&SHA256, form["code_verifier"].as_bytes()));
                        script.authorization["code_challenge"] == challenge
                            && script.authorization["redirect_uri"] == form["redirect_uri"]
                            && form["code"] == "the-code"
                    }
                };
                if !valid || form["resource"] != "https://api.openai.com/v1" {
                    return (400, json!({"error": "invalid_grant"}));
                }
                script.grants += 1;
                script.refresh_token = format!("refresh-{}", script.grants);
                script.access_token = format!("access-{}", script.grants);
                let claims = json!({
                    "iss": url, "aud": form["client_id"], "sub": script.subject,
                    "email": "me@example.com", "exp": now_ms() / 1000 + 3600,
                    "nonce": script.authorization.get("nonce"),
                });
                let reply = json!({
                    "access_token": script.access_token, "refresh_token": script.refresh_token,
                    "expires_in": script.expires_in, "scope": script.scope, "token_type": "Bearer",
                    "id_token": sign(script.signer, &claims),
                });
                (200, reply)
            }
            "/auth/revoke" => {
                script.forms.push((path.into(), form()));
                (200, json!({}))
            }
            _ if bearer != Some(&script.access_token) => (401, json!({"detail": "who are you?"})),
            "/v1/models" => (
                200,
                json!({"models": [
                    {"slug": "gpt-a", "visibility": "list"},
                    {"slug": "gpt-hidden", "visibility": "hide"},
                ]}),
            ),
            "/v1/responses" => {
                script.requests.push(serde_json::from_str(body).unwrap());
                script.replies.pop_front().expect("a scripted reply")
            }
            _ => panic!("unexpected request to {path}"),
        }
    }

    fn set(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    fn reply(&self, items: &[Value]) {
        let mut events = Vec::new();
        for item in items {
            events.push(json!({"type": "response.output_item.added", "item": {"type": item["type"]}}));
            if let Some(text) = item["content"][0]["text"].as_str() {
                events.push(json!({"type": "response.output_text.delta", "delta": text}));
            }
            if let Some(text) = item["summary"][0]["text"].as_str() {
                events.push(json!({"type": "response.reasoning_summary_part.added", "summary_index": 0}));
                events.push(json!({"type": "response.reasoning_summary_text.delta", "delta": text}));
            }
            events.push(json!({"type": "response.output_item.done", "item": item}));
        }
        events.push(json!({"type": "response.completed", "response": {"usage": {
            "input_tokens": 10, "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 5,
        }}}));
        self.set(|s| s.replies.push_back((200, events.into())));
    }

    fn requests(&self) -> Vec<Value> {
        self.script.lock().unwrap().requests.clone()
    }

    fn forms(&self, path: &str) -> Vec<Form> {
        let script = self.script.lock().unwrap();
        let forms = script.forms.iter().filter(|(p, _)| p == path);
        forms.map(|(_, form)| form.clone()).collect()
    }

    fn fail(&self, path: &'static str, faults: &[(u16, Value)]) {
        let faults = faults.iter().map(|(status, body)| (path, *status, body.clone()));
        self.set(|s| s.faults.extend(faults));
    }

    fn visits(&self, path: &str) -> Vec<Instant> {
        let script = self.script.lock().unwrap();
        let visits = script.visits.iter().filter(|(p, _)| p == path);
        visits.map(|(_, at)| *at).collect()
    }

    async fn home(&self, extra: &str) -> Home {
        let mut config = json!({
            "plugins": {"chatgpt": {"config": {"base_url": format!("{}/v1", self.url), "revoke_retry_base_ms": 10}}}
        });
        if !extra.trim().is_empty() {
            merge_json(&mut config, serde_json::from_str(extra).unwrap());
        }
        Home::new(&config.to_string()).await
    }

    async fn open_login(&self, home: &Home, args: &[&str]) -> (Child, Form) {
        let mut command = home.command(&["login", "--no-browser", "--issuer", &self.url]);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = Command::from(command).kill_on_drop(true).spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
        let url = loop {
            let line = lines.next_line().await.unwrap().expect("the address is printed");
            if line.starts_with(&self.url) {
                break Url::parse(&line).unwrap();
            }
        };
        let form: Form = url.query_pairs().into_owned().collect();
        self.set(|s| s.authorization = form.clone());
        (child, form)
    }

    /// Signs in like a browser would and returns what the authorization request asked for.
    async fn login(&self, home: &Home, args: &[&str], client_id: &str) -> (Output, Form) {
        let (child, form) = self.open_login(home, args).await;
        let back = come_back(&form, client_id);
        assert!(reqwest::get(back).await.unwrap().status().is_success());
        (child.wait_with_output().await.unwrap(), form)
    }

    async fn login_without_client_id(&self, home: &Home, args: &[&str]) -> (Output, Form) {
        let (child, form) = self.open_login(home, args).await;
        let answer = [("code", "the-code"), ("state", form["state"].as_str())];
        let back = Url::parse_with_params(&form["redirect_uri"], answer).unwrap();
        assert!(reqwest::get(back).await.unwrap().status().is_success());
        (child.wait_with_output().await.unwrap(), form)
    }

    async fn connected(&self, extra: &str) -> Home {
        let home = self.home(extra).await;
        let (output, _) = self.login(&home, &[], "client-1").await;
        assert!(output.status.success(), "{}", stderr(&output));
        home
    }
}

fn come_back(form: &Form, client_id: &str) -> Url {
    let answer = [
        ("code", "the-code"),
        ("state", &form["state"]),
        ("client_id", client_id),
    ];
    Url::parse_with_params(&form["redirect_uri"], answer).unwrap()
}

/// What the page that waits for the browser answers to `request`, however malformed.
async fn send_raw(form: &Form, request: &[u8]) -> String {
    let url = Url::parse(&form["redirect_uri"]).unwrap();
    let address = (url.host_str().unwrap(), url.port().unwrap());
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut answer = String::new();
    time::timeout(Duration::from_secs(10), stream.read_to_string(&mut answer))
        .await
        .expect("the connection is answered or closed")
        .unwrap();
    answer
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn message(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

async fn chat(home: &Home) -> Client {
    let client = home.session().await;
    client
        .call("session.update", json!({"model": "chatgpt/gpt-a"}))
        .await;
    client
}

fn error(client: &Client) -> String {
    match &client.state().last_outcome {
        Some(TurnOutcome::Failed { error }) => error.clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_conversation_runs_on_the_plan() {
    let openai = OpenAi::start().await;
    let home = openai.connected(AUTO).await;
    home.write("a.txt", "alpha\n");
    let reasoning = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "sealed",
        "summary": [{"type": "summary_text", "text": "hmm"}]});
    let call = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read",
        "arguments": "{\"path\":\"a.txt\"}"});
    openai.reply(&[reasoning.clone(), message("looking"), call]);
    openai.reply(&[message("it says alpha")]);
    let mut client = chat(&home).await;
    assert_eq!(client.ask("read it").await, "it says alpha");

    let requests = openai.requests();
    let first = &requests[0];
    assert_eq!(
        (&first["model"], &first["store"], &first["stream"]),
        (&json!("gpt-a"), &json!(false), &json!(true))
    );
    assert_eq!(first["tools"], Value::Null);
    let tools = &first["input"][0];
    assert_eq!(
        (&tools["type"], &tools["role"]),
        (&json!("additional_tools"), &json!("developer"))
    );
    assert!(
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "read" && t["strict"] == false)
    );
    assert_eq!(first["input"][1]["role"], "developer");
    assert_eq!(
        first["input"][2],
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "read it"}]})
    );
    assert_eq!(
        requests[1]["input"].as_array().unwrap()[3..],
        [
            reasoning,
            json!({"type": "message", "role": "assistant", "phase": "commentary",
                "content": [{"type": "output_text", "text": "looking"}]}),
            json!({"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a.txt\"}"}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": "1\talpha"}),
        ]
    );
    let usage = client.state().usage;
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.cache_read_tokens),
        (12, 10, 8)
    );

    let models = client.call("model.list", json!({})).await;
    let models: Vec<_> = models
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m.as_str().unwrap().starts_with("chatgpt/"))
        .collect();
    assert_eq!(models, ["chatgpt/gpt-a"]);

    openai.reply(&[message("ok")]);
    client
        .call(
            "session.update",
            json!({"model": "chatgpt/gpt-b", "effort": "high"}),
        )
        .await;
    client.ask("again").await;
    assert_eq!(openai.requests()[2]["reasoning"]["effort"], "high");
    assert!(!openai.requests()[2].to_string().contains("sealed"));
}

#[tokio::test]
async fn sessions_that_find_an_expired_token_renew_it_once() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 1);
    let home = openai.connected("").await;
    openai.set(|s| s.expires_in = 3600);
    openai.reply(&[message("hi")]);
    openai.reply(&[message("hi")]);
    let (mut one, mut two) = (chat(&home).await, chat(&home).await);
    let answers = tokio::join!(one.ask("a"), two.ask("b"));
    assert_eq!(answers, ("hi".to_owned(), "hi".to_owned()));
    let grants: Vec<_> = openai.forms("/auth/token");
    assert_eq!(grants.len(), 2);
    assert_eq!(
        (&*grants[1]["refresh_token"], &*grants[1]["client_id"]),
        ("refresh-1", "client-1")
    );
}

#[tokio::test]
async fn short_lived_tokens_remain_usable() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 5);
    let home = openai.connected("").await;
    openai.reply(&[message("hi")]);
    assert_eq!(chat(&home).await.ask("hi").await, "hi");
    assert_eq!(openai.forms("/auth/token").len(), 2);
}

#[tokio::test]
async fn a_cancelled_turn_does_not_lose_the_renewed_token() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 1);
    let home = openai.connected("").await;
    openai.set(|s| s.expires_in = 3600);
    let mut client = chat(&home).await;
    client.prompt("never mind").await;
    eventually("the renewal starts", async || {
        openai.script.lock().unwrap().arrived == 2
    })
    .await;
    client.call("session.cancel", json!({})).await;
    client.until_idle().await;
    eventually("the renewal ends", async || {
        openai.script.lock().unwrap().grants == 2
    })
    .await;
    openai.reply(&[message("hi")]);
    assert_eq!(client.ask("still there?").await, "hi");
    assert_eq!(openai.forms("/auth/token").len(), 2);
}

#[tokio::test]
async fn a_rejected_renewal_asks_for_a_new_sign_in() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 1);
    let home = openai.connected("").await;
    openai.set(|s| s.refresh_token = "revoked".into());
    let mut client = chat(&home).await;
    client.ask("hi").await;
    assert_eq!(error(&client), "not signed in to ChatGPT; run `rh login chatgpt`");
    let (_, asked) = openai.login(&home, &[], "client-1").await;
    assert_eq!(asked["client_id"], "client-1");
}

#[tokio::test]
async fn limits_of_the_plan_are_explained_instead_of_retried() {
    let openai = OpenAi::start().await;
    let home = openai.connected("").await;
    let limit = json!({"code": "subscription_sharing_usage_limit_exceeded", "message": "Limit reached"});
    openai.set(|s| {
        s.replies.extend([
            (429, json!({"error": limit})),
            (
                200,
                json!([{"type": "response.failed", "response": {"error": limit}}]),
            ),
        ]);
    });
    let mut client = chat(&home).await;
    let hint = "Limit reached; manage usage at https://chatgpt.com/settings/usage";
    client.ask("hi").await;
    assert_eq!(error(&client), format!("ChatGPT error 429: {hint}"));
    client.ask("hi").await;
    assert_eq!(error(&client), format!("ChatGPT error: {hint}"));
    assert_eq!(openai.requests().len(), 2);

    let busy = json!([{"type": "response.failed", "response": {"error": {"code": "server_error", "message": "Oops"}}}]);
    openai.set(|s| s.replies.push_back((200, busy)));
    openai.reply(&[message("back")]);
    assert_eq!(client.ask("hi").await, "back");
}

#[tokio::test]
async fn signing_in_again_keeps_the_registration_until_another_is_wanted() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let (output, first) = openai.login(&home, &[], "client-1").await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("Signed in to ChatGPT as me@example.com"));
    assert_eq!(
        (&*first["client_id"], &*first["agent_name_hint"]),
        ("dynamic_agent_client", "Rholet")
    );
    assert!(first["ext_agent_host_id"].starts_with("urn:uuid:"));
    let file = home.paths().account_file("chatgpt");
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    let (output, second) = openai.login(&home, &[], "client-1").await;
    assert!(output.status.success());
    assert_eq!(
        (&*second["client_id"], &*second["login_hint"]),
        ("client-1", "me@example.com")
    );
    assert!(!second.contains_key("agent_name_hint") && !second.contains_key("prompt"));
    assert_eq!(second["ext_agent_host_id"], first["ext_agent_host_id"]);

    openai.set(|s| s.subject = "user-2");
    let before = fs::read(&file).unwrap();
    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(stderr(&output).contains("not the account connected before"));
    assert_eq!(fs::read(&file).unwrap(), before);

    let (output, third) = openai.login(&home, &["--another"], "client-2").await;
    assert!(output.status.success());
    assert_eq!(third["client_id"], "dynamic_agent_client");
    let revoked = openai.forms("/auth/revoke");
    assert_eq!(
        (&*revoked[0]["client_id"], &*revoked[0]["token"]),
        ("client-1", "refresh-2")
    );
}

#[tokio::test]
async fn a_rejected_code_keeps_the_registration_and_the_account() {
    let openai = OpenAi::start().await;
    let home = openai.connected("").await;
    let (child, form) = openai.open_login(&home, &["--another"]).await;
    openai.set(|s| {
        s.authorization.insert("code_challenge".into(), "expired".into());
    });
    let page = reqwest::get(come_back(&form, "client-2")).await.unwrap();
    assert!(page.text().await.unwrap().contains("The sign-in failed"));
    let output = child.wait_with_output().await.unwrap();
    assert!(stderr(&output).contains("run `rh login chatgpt` to try again"));
    openai.reply(&[message("hi")]);
    assert_eq!(chat(&home).await.ask("hi").await, "hi");

    let (output, asked) = openai.login(&home, &[], "client-2").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["client_id"], "client-2");
    assert!(!asked.contains_key("agent_name_hint"));
    assert_eq!(openai.forms("/auth/revoke")[0]["client_id"], "client-1");
}

#[tokio::test]
async fn signing_out_revokes_the_session() {
    let openai = OpenAi::start().await;
    let home = openai.connected("").await;
    assert_eq!(home.ok(&["logout"]).await, "Signed out of ChatGPT");
    assert_eq!(openai.forms("/auth/revoke")[0]["token"], "refresh-1");
    let saved = fs::read_to_string(home.paths().account_file("chatgpt")).unwrap();
    assert!(!saved.contains("refresh-1") && !saved.contains("access-1") && saved.contains("client-1"));
    let output = home.rh(&["logout"]).await;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "No ChatGPT account was signed in\n"
    );
    assert_eq!(stderr(&output), "");
    let mut client = chat(&home).await;
    client.ask("hi").await;
    assert_eq!(error(&client), "not signed in to ChatGPT; run `rh login chatgpt`");
}

#[tokio::test]
async fn a_sign_in_without_the_plan_asks_for_consent_next_time() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    openai.set(|s| s.scope = "openid email");
    let (output, first) = openai.login(&home, &[], "client-1").await;
    assert!(stderr(&output).contains("was not allowed"));
    assert!(!first.contains_key("prompt"));
    openai.set(|s| s.scope = PLAN);
    let (output, second) = openai.login(&home, &[], "client-1").await;
    assert!(output.status.success());
    assert_eq!(
        (&*second["client_id"], &*second["prompt"]),
        ("client-1", "consent")
    );
}

#[tokio::test]
async fn a_disabled_plugin_can_still_sign_out() {
    let openai = OpenAi::start().await;
    let home = openai.connected("").await;
    home.ok(&["plugin", "disable", "chatgpt"]).await;
    assert_eq!(home.ok(&["logout", "chatgpt"]).await, "Signed out of ChatGPT");
    assert_eq!(openai.forms("/auth/revoke").len(), 1);
}

#[tokio::test]
async fn forged_answers_do_not_sign_in() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    openai.set(|s| s.signer = &STRANGER);
    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(stderr(&output).contains("the ID token is not valid"));

    openai.set(|s| s.signer = &KEY);
    let (child, form) = openai.open_login(&home, &[]).await;
    openai.set(|s| {
        s.authorization.insert("nonce".into(), "other".into());
    });
    let mut wrong = form.clone();
    wrong.insert("state".into(), "guess".into());
    let refused = reqwest::get(come_back(&wrong, "client-1")).await.unwrap();
    assert_eq!(refused.status(), 404);
    reqwest::get(come_back(&form, "client-1")).await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(stderr(&output).contains("belongs to another sign-in"));
    assert!(
        !fs::read_to_string(home.paths().account_file("chatgpt"))
            .unwrap()
            .contains("access-")
    );
}

#[tokio::test]
async fn the_address_can_be_pasted_when_the_browser_is_elsewhere() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let (mut child, form) = openai.open_login(&home, &[]).await;
    let mut stdin = child.stdin.take().unwrap();
    let address = format!("\n{}\n", come_back(&form, "client-1"));
    stdin.write_all(address.as_bytes()).await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    openai.reply(&[message("hi")]);
    assert_eq!(chat(&home).await.ask("hi").await, "hi");
}

#[tokio::test]
async fn a_failed_provider_override_does_not_capture_login() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let plugin = home.project().join("badchat");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("rholet.toml"),
        r#"name = "badchat"
version = "0.1.0"
providers = ["chatgpt"]
"#,
    )
    .unwrap();
    fs::write(
        plugin.join("index.ts"),
        r#"import { definePlugin } from "@rholet/sdk";
        export default definePlugin((rholet) => {
          rholet.providers.register({
            id: "chatgpt",
            auth: {
              type: "oauth",
              display_name: "BadGPT",
              issuer: "https://issuer.invalid",
              scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
              registration_client_id: "dynamic_agent_client",
            },
            async *stream() {},
          });
          throw new Error("broken after registering");
        });"#,
    )
    .unwrap();
    home.configure(
        &json!({
            "plugins": {
                "chatgpt": {"config": {"base_url": format!("{}/v1", openai.url)}},
                "badchat": {"path": plugin},
            }
        })
        .to_string(),
    );

    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Signed in to ChatGPT"));
    assert!(!stdout.contains("BadGPT"));
}

#[tokio::test]
async fn provider_plugins_extend_login_and_logout() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let plugin = home.project().join("testauth.ts");
    fs::write(
        &plugin,
        r#"import { definePlugin } from "@rholet/sdk";
        export default definePlugin((rholet) => {
          const streamFor = (provider) => async function* () {
            const account = await rholet.accounts.get(provider);
            yield { type: "text", text: account.token ? `hello ${account.id}` : "missing" };
            yield { type: "stop", reason: "end_turn" };
          };
          rholet.providers.register({
            id: "testgpt",
            auth: {
              type: "oauth",
              display_name: "TestGPT",
              issuer: "https://issuer.invalid",
              resource: "https://api.openai.com/v1",
              scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
              required_scope: "chatgpt.tokens.use.direct",
              registration_client_id: "dynamic_agent_client",
              agent_name_hint: "Rholet",
              host_id_parameter: "ext_agent_host_id",
            },
            stream: streamFor("testgpt"),
          });
          rholet.providers.register({
            id: "teststatic",
            auth: {
              type: "oauth",
              display_name: "StaticGPT",
              issuer: "https://issuer.invalid",
              resource: "https://api.openai.com/v1",
              scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
              required_scope: "chatgpt.tokens.use.direct",
              client_id: "static-client",
            },
            stream: streamFor("teststatic"),
          });
        });"#,
    )
    .unwrap();
    home.configure(
        &json!({
            "plugins": {
                "chatgpt": {"config": {"base_url": format!("{}/v1", openai.url)}},
                "testauth": {"path": plugin},
            }
        })
        .to_string(),
    );

    let output = home.rh(&["login", "--no-browser", "--issuer", &openai.url]).await;
    assert!(!output.status.success());
    assert!(stderr(&output).contains("more than one provider can sign in"));

    let (output, asked) = openai.login(&home, &["testgpt"], "client-9").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["client_id"], "dynamic_agent_client");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Signed in to TestGPT"));
    assert!(home.paths().account_file("testgpt").exists());

    let mut client = home.session().await;
    client
        .call("session.update", json!({"model": "testgpt/test"}))
        .await;
    assert_eq!(client.ask("hi").await, "hello user-1");

    assert_eq!(home.ok(&["logout", "testgpt"]).await, "Signed out of TestGPT");
    let saved = fs::read_to_string(home.paths().account_file("testgpt")).unwrap();
    assert!(saved.contains("client-9") && !saved.contains("refresh-1"));

    let (output, asked) = openai.login_without_client_id(&home, &["teststatic"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["client_id"], "static-client");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Signed in to StaticGPT"));
    assert!(home.paths().account_file("teststatic").exists());
    client
        .call("session.update", json!({"model": "teststatic/test"}))
        .await;
    assert_eq!(client.ask("hi").await, "hello user-1");

    let (output, asked) = openai.login_without_client_id(&home, &["teststatic"]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["login_hint"], "me@example.com");

    let revoked_before = openai.forms("/auth/revoke").len();
    openai.set(|s| s.subject = "user-2");
    let (output, _) = openai
        .login_without_client_id(&home, &["teststatic", "--another"])
        .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(openai.forms("/auth/revoke").len(), revoked_before + 1);
    assert_eq!(client.ask("hi").await, "hello user-2");
}

#[tokio::test]
async fn a_renewal_that_fails_for_now_is_tried_again_and_keeps_the_sign_in() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 1);
    let home = openai.connected("").await;
    openai.set(|s| s.expires_in = 3600);
    let mut client = chat(&home).await;

    openai.fail(
        "/auth/token",
        &[(400, json!({"error": "invalid_client"})), (200, json!("what?"))],
    );
    client.ask("hi").await;
    assert_eq!(
        error(&client),
        "cannot renew the ChatGPT sign-in: 400 Bad Request: invalid_client"
    );
    client.ask("hi").await;
    let unreadable = error(&client);
    assert!(
        unreadable.contains("error decoding response body"),
        "{unreadable}"
    );
    assert_eq!(openai.visits("/auth/token").len(), 3);

    openai.fail(
        "/auth/token",
        &[(503, json!({})), (429, json!({})), (0, Value::Null)],
    );
    openai.reply(&[message("hi")]);
    assert_eq!(client.ask("hi").await, "hi");
    assert_eq!(openai.visits("/auth/token").len(), 7);
}

#[tokio::test]
async fn a_new_token_that_has_already_expired_is_not_used() {
    let openai = OpenAi::start().await;
    openai.set(|s| s.expires_in = 0);
    let home = openai.connected("").await;
    let mut client = chat(&home).await;
    client.ask("hi").await;
    assert_eq!(
        error(&client),
        "cannot renew the ChatGPT sign-in: the new token has already expired"
    );
    assert_eq!(openai.forms("/auth/token").len(), 2);
}

#[tokio::test]
async fn signing_out_insists_on_the_revocation_only_while_that_can_help() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let busy = (503, json!({}));
    let logout = async |path: &'static str, faults: &[(u16, Value)]| {
        let (output, _) = openai.login(&home, &[], "client-1").await;
        assert!(output.status.success(), "{}", stderr(&output));
        openai.set(|s| s.visits.clear());
        openai.fail(path, faults);
        let output = home.rh(&["logout"]).await;
        let saved = fs::read_to_string(home.paths().account_file("chatgpt")).unwrap();
        assert!(!saved.contains("refresh-"));
        (output, openai.visits(path))
    };

    let (output, visits) = logout("/auth/revoke", &[busy.clone(), busy.clone()]).await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(visits.len(), 3);
    assert!(visits[2] - visits[0] >= Duration::from_millis(25));

    let refused = (400, json!({"error": "unsupported_token_type"}));
    for (path, faults, tries) in [
        ("/auth/revoke", vec![busy.clone(), busy.clone(), busy], 3),
        ("/auth/revoke", vec![refused], 1),
        (
            "/.well-known/openid-configuration",
            vec![(200, json!("what?"))],
            1,
        ),
    ] {
        let (output, visits) = logout(path, &faults).await;
        assert!(stderr(&output).contains("signed out on this machine, but ChatGPT did not confirm it"));
        assert_eq!(visits.len(), tries, "{path} {faults:?}");
    }
}

#[tokio::test]
async fn a_registration_belongs_to_the_service_that_issued_it() {
    let (one, two) = (OpenAi::start().await, OpenAi::start().await);
    let home = one.home("").await;
    one.fail("/auth/token", &[(400, json!({"error": "invalid_grant"}))]);
    let (output, _) = one.login(&home, &[], "client-1").await;
    assert!(stderr(&output).contains("did not complete the sign-in"));

    let (output, asked) = two.login(&home, &[], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["client_id"], "dynamic_agent_client");

    let (output, asked) = one.login(&home, &[], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(asked["client_id"], "dynamic_agent_client");
    let revoked = two.forms("/auth/revoke");
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0]["token"], "refresh-1");
}

#[tokio::test]
async fn answers_from_elsewhere_end_the_sign_in() {
    let openai = OpenAi::start().await;
    let home = openai.connected("").await;
    for (name, value, reason) in [
        (
            "iss",
            "https://issuer.invalid",
            "the answer came from another sign-in service",
        ),
        (
            "client_id",
            "client-2",
            "the answer belongs to another registration",
        ),
        ("error", "access_denied", "the sign-in was refused: access_denied"),
    ] {
        let (child, form) = openai.open_login(&home, &[]).await;
        let answer = [("code", "the-code"), ("state", &form["state"]), (name, value)];
        let back = Url::parse_with_params(&form["redirect_uri"], answer).unwrap();
        let page = reqwest::get(back).await.unwrap().text().await.unwrap();
        assert!(page.contains("The sign-in failed"), "{page}");
        let output = child.wait_with_output().await.unwrap();
        assert!(stderr(&output).contains(reason), "{}", stderr(&output));
    }
    assert_eq!(openai.forms("/auth/token").len(), 1);

    let (child, form) = openai.open_login(&home, &[]).await;
    let mut back = come_back(&form, "client-1");
    back.query_pairs_mut().append_pair("iss", &openai.url);
    reqwest::get(back).await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
}

#[tokio::test]
async fn every_sign_in_has_secrets_of_its_own() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let (_, first) = openai.login(&home, &[], "client-1").await;
    let (_, second) = openai.login(&home, &[], "client-1").await;
    let grants = openai.forms("/auth/token");
    let secrets = [
        &first["state"],
        &first["nonce"],
        &grants[0]["code_verifier"],
        &second["state"],
        &second["nonce"],
        &grants[1]["code_verifier"],
    ];
    assert!(secrets.iter().all(|s| s.len() >= 43), "{secrets:?}");
    assert_eq!(secrets.iter().collect::<HashSet<_>>().len(), 6, "{secrets:?}");
}

#[tokio::test]
async fn the_page_that_waits_for_the_browser_copes_with_any_request() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let (child, form) = openai.open_login(&home, &[]).await;
    let request = |target: &str, cookie: &[u8]| {
        let head = format!("GET {target} HTTP/1.1\r\ncookie: ");
        [head.as_bytes(), cookie, b"\r\n\r\n"].concat()
    };
    assert_eq!(send_raw(&form, b"GET /").await, "");

    let most = 64 * 1024;
    let padding = most - request("/", b"").len();
    let answer = send_raw(&form, &request("/", &vec![b'x'; padding])).await;
    assert!(answer.starts_with("HTTP/1.1 404 "), "{answer}");
    assert_eq!(send_raw(&form, &request("/", &vec![b'x'; padding + 1])).await, "");

    let back = come_back(&form, "client-1");
    let target = format!("{}?{}", back.path(), back.query().unwrap());
    let answer = send_raw(&form, &request(&target, b"name=Andr\xe9")).await;
    assert!(answer.contains("You are signed in"), "{answer:?}");
    assert!(child.wait_with_output().await.unwrap().status.success());
}

#[tokio::test]
async fn an_account_file_that_cannot_be_read_is_not_taken_for_a_missing_one() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    fs::create_dir_all(home.paths().account_file("chatgpt")).unwrap();
    let output = home.rh(&["logout"]).await;
    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot read"), "{}", stderr(&output));
}

/// A plugin directory named `name` whose entry registers what `body` says.
fn provider_plugin(home: &Home, name: &str, manifest: &str, body: &str) -> Value {
    let plugin = home.project().join(name);
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("rholet.toml"),
        format!("name = \"{name}\"\n{manifest}"),
    )
    .unwrap();
    let code = format!(
        r#"import {{ definePlugin }} from "@rholet/sdk";
        export default definePlugin((rholet) => {{
          const provider = (id, auth) => rholet.providers.register({{
            id,
            auth: {{
              type: "oauth",
              display_name: id,
              issuer: "https://issuer.invalid",
              resource: "https://api.openai.com/v1",
              scope: "openid",
              registration_client_id: "dynamic_agent_client",
              ...auth,
            }},
            async *stream() {{}},
          }});
          {body}
        }});"#
    );
    fs::write(plugin.join("index.ts"), code).unwrap();
    json!({"path": plugin})
}

#[tokio::test]
async fn a_provider_can_look_around_while_it_declares_its_sign_in() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let body = r#"
        rholet.log.info("declaring");
        rholet.ui.notify("using the preview");
        provider("draft", {}).dispose();
        provider("final", { display_name: rholet.env("HOME") ? "Final" : "Homeless" });
    "#;
    let plugin = provider_plugin(&home, "looker", "", body);
    home.configure(&json!({"plugins": {"chatgpt": {"enabled": false}, "looker": plugin}}).to_string());
    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Signed in to Final"));
    assert!(stderr(&output).contains("rh: looker: using the preview\n"));
}

#[tokio::test]
async fn a_provider_that_is_off_or_needs_configuration_does_not_sign_in() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let manifest = "activate = \"demand\"\nproviders = [\"lazy\"]\nneeds_config = true";
    let plugin = provider_plugin(&home, "lazy", manifest, r#"provider("lazy", {});"#);
    let configure = |change: Value| {
        let mut plugins = json!({"chatgpt": {"enabled": false}, "lazy": plugin});
        merge_json(&mut plugins, json!({"lazy": change}));
        home.configure(&json!({"plugins": plugins}).to_string());
    };
    for change in [
        json!({}),
        json!({"config": {}}),
        json!({"config": {"team": "a"}, "enabled": false}),
    ] {
        configure(change);
        let output = home.rh(&["login", "--no-browser", "lazy"]).await;
        assert!(
            stderr(&output).contains("no plugin provides the account of lazy"),
            "{}",
            stderr(&output)
        );
        let output = home.rh(&["login", "--no-browser"]).await;
        assert!(
            stderr(&output).contains("no provider with an account sign-in is installed"),
            "{}",
            stderr(&output)
        );
    }
    configure(json!({"config": {"team": "a"}}));
    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
}

#[tokio::test]
async fn an_invalid_declaration_is_explained_and_does_not_block_other_providers() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let body = r#"provider("bad", { scope: undefined }); provider("good", {});"#;
    let plugin = provider_plugin(&home, "pair", "", body);
    home.configure(&json!({"plugins": {"pair": plugin}}).to_string());
    let reason = "the account sign-in of bad is invalid: missing field `scope`";
    let output = home.rh(&["login", "--no-browser", "bad"]).await;
    assert!(!output.status.success());
    assert!(stderr(&output).contains("the account sign-in of bad is invalid"));
    assert!(stderr(&output).contains("missing field `scope`"));
    let (output, _) = openai.login(&home, &["good"], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains(reason), "{}", stderr(&output));
}

#[tokio::test]
async fn the_memory_limit_of_plugins_holds_during_a_sign_in() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let filling = |name: &str, mebibytes: u32| {
        let body = format!(
            r#"provider("{name}", {{}});
            const all = [];
            for (let i = 0; i < {mebibytes}; i++) all.push("x".repeat(1024 * 1024 + i));"#
        );
        provider_plugin(&home, name, "", &body)
    };
    let plugins = json!({"greedy": filling("greedy", 64), "modest": filling("modest", 8)});
    home.configure(&json!({"limits": {"js_memory_mb": 32}, "plugins": plugins}).to_string());
    let (output, _) = openai.login(&home, &["modest"], "client-1").await;
    assert!(output.status.success(), "{}", stderr(&output));
    let output = home.rh(&["login", "--no-browser", "greedy"]).await;
    assert!(
        stderr(&output).contains("plugin greedy was stopped: out of memory"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn a_provider_that_asks_for_a_prompt_of_its_own_keeps_it() {
    let openai = OpenAi::start().await;
    let home = openai.home("").await;
    let body = r#"provider("own", { required_scope: "plan", authorization_params: { prompt: "login" } });"#;
    let plugin = provider_plugin(&home, "own", "", body);
    home.configure(&json!({"plugins": {"chatgpt": {"enabled": false}, "own": plugin}}).to_string());
    let (output, _) = openai.login(&home, &[], "client-1").await;
    assert!(stderr(&output).contains("was not allowed"), "{}", stderr(&output));
    let (_, asked) = openai.login(&home, &[], "client-1").await;
    assert_eq!((&*asked["client_id"], &*asked["prompt"]), ("client-1", "login"));
}
