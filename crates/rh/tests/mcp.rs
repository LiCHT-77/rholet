mod common;

use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use common::{
    Client, Home, eventually, kill,
    mcp::{Answer, Ask, Stub, not_found, page, text, tool},
    merge_json,
};
use rholet_protocol::{Elicitation, ElicitationMode, Event};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    net::TcpListener,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time;

async fn home(servers: Value) -> Home {
    let home = Home::new("").await;
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "mcp": {"config": {"servers": servers}},
    }});
    home.configure(&extra.to_string());
    home
}

async fn home_with(stub: &Stub) -> Home {
    home(json!({"stub": {"url": format!("{}/mcp", stub.url)}})).await
}

async fn asked_user(client: &mut Client) -> Elicitation {
    let event = client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let Event::ElicitationRequested { elicitation } = event else {
        unreachable!()
    };
    elicitation
}

async fn answer_user(client: &Client, elicitation: &Elicitation, answer: Value) {
    let mut params = json!({"elicitation_id": elicitation.id});
    merge_json(&mut params, answer);
    client.call("elicitation.respond", params).await;
}

async fn command(client: &Client, text: &str) -> String {
    let done = client.prompt(text).await;
    done["output"].as_str().unwrap_or_default().to_owned()
}

fn has_notice(client: &Client, text: &str) -> bool {
    client.state().notices.iter().any(|n| n.text.contains(text))
}

const FORM: &str = r#"{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}"#;

#[tokio::test]
async fn a_tool_that_needs_input_is_called_again_with_the_answers_and_its_state() {
    let stub = Stub::modern(json!({"tools": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("greet")]}).into(),
        "tools/call" if ask.params().get("inputResponses").is_none() => json!({
            "resultType": "input_required",
            "requestState": "opaque",
            "inputRequests": {"who": {"method": "elicitation/create", "params": {
                "mode": "form",
                "message": "Who is there?",
                "requestedSchema": serde_json::from_str::<Value>(FORM).unwrap(),
            }}},
        })
        .into(),
        "tools/call" => text(format!(
            "{} {}",
            ask.params()["requestState"],
            ask.params()["inputResponses"]["who"]["content"]["name"]
        )),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    client.prompt("call mcp__stub__greet {}").await;
    let elicitation = asked_user(&mut client).await;
    assert_eq!(elicitation.message, "[stub] Who is there?");
    answer_user(
        &client,
        &elicitation,
        json!({"action": "accept", "content": {"name": "Ada"}}),
    )
    .await;
    client.until_idle().await;
    assert_eq!(
        client.state().final_text().as_deref(),
        Some(r#"done: "opaque" "Ada""#)
    );
}

/// Answers like an authorization server, and guards everything else with the token it hands out.
fn guarded(ask: &Ask, url: &str, answer: impl Fn(&Ask) -> Answer) -> Answer {
    let path = ask.path.split('?').next().unwrap();
    match path {
        "/.well-known/oauth-protected-resource/mcp" => page(json!({
            "resource": format!("{url}/mcp"),
            "authorization_servers": [url],
            "scopes_supported": ["read"],
        })),
        "/.well-known/oauth-authorization-server" => page(json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/authorize"),
            "token_endpoint": format!("{url}/token"),
            "registration_endpoint": format!("{url}/register"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
        })),
        "/token" => page(json!({"access_token": "secret", "token_type": "Bearer", "expires_in": 3600})),
        "/mcp" if ask.headers.get("authorization").map(String::as_str) == Some("Bearer secret") => {
            answer(ask)
        }
        "/mcp" => Answer::Http {
            status: "401 Unauthorized",
            headers: vec![(
                "www-authenticate",
                format!(r#"Bearer resource_metadata="{url}/.well-known/oauth-protected-resource/mcp""#),
            )],
            body: String::new(),
        },
        _ => Answer::Http {
            status: "404 Not Found",
            headers: vec![],
            body: String::new(),
        },
    }
}

/// What the browser does after the user agreed on the page of the authorization server.
async fn browse(url: &str, issuer: &str) -> reqwest::Response {
    let page = reqwest::Url::parse(url).unwrap();
    let query: HashMap<_, _> = page.query_pairs().into_owned().collect();
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["scope"], "read");
    assert_eq!(query["resource"], format!("{issuer}/mcp"));
    let back = reqwest::Url::parse_with_params(
        &query["redirect_uri"],
        [("code", "c"), ("state", &query["state"]), ("iss", issuer)],
    );
    reqwest::get(back.unwrap()).await.unwrap()
}

#[tokio::test]
async fn a_sign_in_needs_a_client_that_the_authorization_server_can_know() {
    let metadata_url = "https://rholet.example.com/client.json";
    for (auth, reads_documents, registers, outcome) in [
        (
            json!({}),
            false,
            false,
            "register one at the authorization server",
        ),
        (
            json!({}),
            true,
            false,
            "auth.client_id or auth.client_metadata_url",
        ),
        (json!({}), false, true, "did not register a client"),
        (
            json!({"client_metadata_url": metadata_url}),
            false,
            false,
            "does not support auth.client_metadata_url",
        ),
    ] {
        let base = Arc::new(OnceLock::<String>::new());
        let own = base.clone();
        let stub = Stub::start(move |ask| {
            let mut answer = guarded(ask, own.get().unwrap(), |_| not_found());
            if ask.path == "/.well-known/oauth-authorization-server"
                && let Answer::Http { body, .. } = &mut answer
            {
                let mut metadata: Value = serde_json::from_str(body).unwrap();
                metadata["client_id_metadata_document_supported"] = reads_documents.into();
                if !registers {
                    metadata.as_object_mut().unwrap().remove("registration_endpoint");
                }
                *body = metadata.to_string();
            }
            answer
        })
        .await;
        base.set(stub.url.clone()).unwrap();
        let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "auth": auth}})).await;
        let client = home.session().await;
        let login = client
            .session
            .rpc
            .call::<Value>("session.prompt", json!({"text": "/mcp login stub"}))
            .await;
        let shown = format!("{login:?}");
        assert!(shown.contains(outcome), "{shown}");
        assert_eq!(stub.fetched("/register").len(), usize::from(registers));
    }
}

/// Registers every client that asks, with a secret, and hands out tokens that expire at once.
async fn registering_stub() -> Stub {
    let base = Arc::new(OnceLock::<String>::new());
    let own = base.clone();
    let registered = AtomicUsize::new(0);
    let stub = Stub::start(move |ask| match &*ask.path {
        "/register" => {
            let number = registered.fetch_add(1, Ordering::Relaxed) + 1;
            let client = json!({
                "client_id": format!("client-{number}"),
                "client_secret": format!("secret-{number}"),
                "redirect_uris": ask.body["redirect_uris"],
            });
            Answer::Http {
                status: "201 Created",
                headers: vec![("content-type", "application/json".into())],
                body: client.to_string(),
            }
        }
        "/token" => page(json!({
            "access_token": "secret", "token_type": "Bearer", "expires_in": 1, "refresh_token": "renew",
        })),
        _ => guarded(ask, own.get().unwrap(), |ask| match ask.rpc() {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "guarded", "version": "2"},
            })
            .into(),
            "tools/list" => json!({"tools": [tool("open")]}).into(),
            "tools/call" => text("opened"),
            _ => not_found(),
        }),
    })
    .await;
    base.set(stub.url.clone()).unwrap();
    stub
}

/// Signs in to `stub` and returns what the page of the authorization server was asked for.
async fn sign_in(client: &mut Client, stub: &Stub) -> HashMap<String, String> {
    let rpc = client.session.rpc.clone();
    let login = tokio::spawn(async move {
        rpc.call::<Value>("session.prompt", json!({"text": "/mcp login stub"}))
            .await
    });
    let elicitation = asked_user(client).await;
    let ElicitationMode::Url { url } = &elicitation.mode else {
        panic!("not a page: {elicitation:?}")
    };
    answer_user(client, &elicitation, json!({"action": "accept"})).await;
    assert_eq!(browse(url, &stub.url).await.status(), 200);
    login.await.unwrap().unwrap();
    let page = reqwest::Url::parse(url).unwrap();
    page.query_pairs().into_owned().collect()
}

#[tokio::test]
async fn a_sign_in_registers_a_client_and_is_renewed_with_its_secret() {
    for auth in [
        json!({}),
        json!({"client_metadata_url": "https://rholet.example.com/client.json"}),
    ] {
        let stub = registering_stub().await;
        let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "auth": auth}})).await;
        let mut client = home.session().await;
        let asked = sign_in(&mut client, &stub).await;
        assert_eq!(asked["client_id"], "client-1");
        let registrations = stub.fetched("/register");
        assert_eq!(registrations.len(), 1);
        let registration = &registrations[0].body;
        assert_eq!(registration["client_name"], "Rholet");
        assert_eq!(registration["redirect_uris"], json!([asked["redirect_uri"]]));
        assert_eq!(registration["scope"], "read");

        time::sleep(Duration::from_millis(1100)).await;
        let mut second = home.session().await;
        assert_eq!(second.ask("call mcp__stub__open {}").await, "done: opened");
        let grants = stub.fetched("/token");
        assert!(grants.last().unwrap().text.contains("grant_type=refresh_token"));
        let known = format!("Basic {}", BASE64_STANDARD.encode("client-1:secret-1"));
        for grant in &grants {
            assert_eq!(grant.headers["authorization"], known, "{}", grant.text);
        }
        assert_eq!(stub.fetched("/register").len(), 1);
    }
}

#[tokio::test]
async fn a_session_goes_on_with_the_client_that_another_session_registered() {
    let stub = registering_stub().await;
    let home = home_with(&stub).await;
    let mut first = home.session().await;
    sign_in(&mut first, &stub).await;
    let mut second = home.session().await;
    assert_eq!(sign_in(&mut second, &stub).await["client_id"], "client-2");

    time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(first.ask("call mcp__stub__open {}").await, "done: opened");
    assert_eq!(stub.fetched("/register").len(), 2);
}

#[tokio::test]
async fn signing_in_opens_a_server_until_the_user_signs_out() {
    let base = Arc::new(OnceLock::<String>::new());
    let own = base.clone();
    let stub = Stub::start(move |ask| {
        guarded(ask, own.get().unwrap(), |ask| match ask.rpc() {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "guarded", "version": "2"},
            })
            .into(),
            "tools/list" => json!({"tools": [tool("open")]}).into(),
            "tools/call" => text("opened"),
            _ => not_found(),
        })
    })
    .await;
    base.set(stub.url.clone()).unwrap();
    let server = json!({"url": format!("{}/mcp", stub.url), "auth": {"client_id": "rholet"}});
    let home = home(json!({"stub": server})).await;
    let mut client = home.session().await;
    client.ask("hi").await;
    assert!(has_notice(&client, "run /mcp login stub"));

    let rpc = client.session.rpc.clone();
    let login = tokio::spawn(async move {
        rpc.call::<Value>("session.prompt", json!({"text": "/mcp login stub"}))
            .await
    });
    let elicitation = asked_user(&mut client).await;
    let ElicitationMode::Url { url } = &elicitation.mode else {
        panic!("not a page: {elicitation:?}")
    };
    answer_user(&client, &elicitation, json!({"action": "accept"})).await;
    assert_eq!(browse(url, &stub.url).await.status(), 200);
    let done = login.await.unwrap().unwrap();
    assert_eq!(
        done["output"],
        "stub: guarded 2, protocol 2025-11-25, 1 tools, 0 prompts"
    );
    let grant = &stub.fetched("/token")[0].text;
    assert!(
        grant.contains("code_verifier=") && grant.contains("resource=") && grant.contains("client_id=rholet"),
        "{grant}"
    );
    assert!(stub.fetched("/register").is_empty());
    assert_eq!(client.ask("call mcp__stub__open {}").await, "done: opened");

    let mut second = home.session().await;
    assert_eq!(second.ask("call mcp__stub__open {}").await, "done: opened");
    assert_eq!(stub.fetched("/token").len(), 1);

    assert_eq!(command(&client, "/mcp logout stub").await, "signed out of stub");
    assert_eq!(command(&client, "/mcp").await, "stub: signed out");
    let mut third = home.session().await;
    third.ask("hi").await;
    assert!(has_notice(&third, "run /mcp login stub"));
}

/// Exchanges the token of a signed-in user for a grant to use the server at `resource`.
fn identity_provider(ask: &Ask, url: &str, resource: &str) -> Answer {
    let form: HashMap<String, String> = reqwest::Url::parse(&format!("{url}/?{}", ask.text))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    match ask.path.split('?').next().unwrap() {
        "/.well-known/oauth-authorization-server" => page(json!({
            "issuer": url,
            "authorization_endpoint": format!("{url}/authorize"),
            "token_endpoint": format!("{url}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        })),
        "/token" if form["grant_type"] == "authorization_code" => page(json!({
            "access_token": "unused", "token_type": "Bearer", "id_token": "who", "refresh_token": "renew",
        })),
        "/token" => {
            let encode = |part: Value| BASE64_URL_SAFE_NO_PAD.encode(part.to_string());
            let header = encode(json!({"alg": "ES256", "typ": "oauth-id-jag+jwt"}));
            let claims = encode(json!({
                "iss": url, "sub": "ada", "aud": resource, "client_id": "at-server", "jti": "1",
                "exp": 4_000_000_000_u64, "iat": 0, "scope": form["scope"],
            }));
            page(json!({
                "access_token": format!("{header}.{claims}.c2ln"),
                "issued_token_type": "urn:ietf:params:oauth:token-type:id-jag",
                "token_type": "N_A",
            }))
        }
        _ => Answer::Http {
            status: "404 Not Found",
            headers: vec![],
            body: String::new(),
        },
    }
}

#[tokio::test]
async fn a_sign_in_at_the_identity_provider_opens_the_servers_it_covers() {
    let stub = guarded_stub(|ask| match ask.rpc() {
        "initialize" => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "guarded", "version": "2"},
        })
        .into(),
        "tools/list" => json!({"tools": [tool("open")]}).into(),
        "tools/call" => text("opened"),
        _ => not_found(),
    })
    .await;
    let base = Arc::new(OnceLock::<String>::new());
    let (own, resource) = (base.clone(), stub.url.clone());
    let idp = Stub::start(move |ask| identity_provider(ask, own.get().unwrap(), &resource)).await;
    base.set(idp.url.clone()).unwrap();
    let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "auth": {
        "type": "enterprise",
        "client_id": "at-server",
        "client_secret": "s1",
        "idp": {"issuer": idp.url, "client_id": "at-idp", "client_secret": "s2"},
    }}}))
    .await;
    let mut client = home.session().await;
    client.ask("hi").await;
    assert!(has_notice(&client, "run /mcp login stub"));

    let rpc = client.session.rpc.clone();
    let login = tokio::spawn(async move {
        rpc.call::<Value>("session.prompt", json!({"text": "/mcp login stub"}))
            .await
    });
    let elicitation = asked_user(&mut client).await;
    let ElicitationMode::Url { url } = &elicitation.mode else {
        panic!("not a page: {elicitation:?}")
    };
    answer_user(&client, &elicitation, json!({"action": "accept"})).await;
    let sign_in = reqwest::Url::parse(url).unwrap();
    assert!(url.starts_with(&format!("{}/authorize", idp.url)), "{url}");
    let query: HashMap<_, _> = sign_in.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "at-idp");
    assert_eq!(query["scope"], "openid offline_access");
    let back = reqwest::Url::parse_with_params(
        &query["redirect_uri"],
        [("code", "c"), ("state", &query["state"])],
    );
    assert_eq!(reqwest::get(back.unwrap()).await.unwrap().status(), 200);
    let done = login.await.unwrap().unwrap();
    assert_eq!(
        done["output"],
        "stub: guarded 2, protocol 2025-11-25, 1 tools, 0 prompts"
    );
    assert_eq!(client.ask("call mcp__stub__open {}").await, "done: opened");

    let basic =
        |id: &str, secret: &str| format!("Basic {}", BASE64_STANDARD.encode(format!("{id}:{secret}")));
    let exchange = idp.fetched("/token").pop().unwrap();
    assert!(exchange.text.contains("subject_token=renew"), "{}", exchange.text);
    assert_eq!(exchange.headers["authorization"], basic("at-idp", "s2"));
    let grant = stub.fetched("/token").pop().unwrap();
    assert!(grant.text.contains("jwt-bearer"), "{}", grant.text);
    assert_eq!(grant.headers["authorization"], basic("at-server", "s1"));
}

#[tokio::test]
async fn configured_headers_do_not_follow_a_redirect_to_another_origin() {
    let other = Stub::start(|_| not_found()).await;
    let target = format!("{}/mcp", other.url);
    let stub = Stub::start(move |_| Answer::Http {
        status: "307 Temporary Redirect",
        headers: vec![("location", target.clone())],
        body: String::new(),
    })
    .await;
    let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "headers": {"X-Key": "k"}}})).await;
    let mut client = home.session().await;
    client.ask("hi").await;
    assert!(
        has_notice(&client, "the server redirects to another origin"),
        "{:?}",
        client.state().notices
    );
    assert!(other.fetched("/mcp").is_empty());
}

fn guarded_stub(answer: fn(&Ask) -> Answer) -> impl Future<Output = Stub> {
    let base = Arc::new(OnceLock::<String>::new());
    let own = base.clone();
    async move {
        let stub = Stub::start(move |ask| guarded(ask, own.get().unwrap(), answer)).await;
        base.set(stub.url.clone()).unwrap();
        stub
    }
}

#[tokio::test]
async fn a_sign_in_ends_only_with_its_own_answer_and_frees_its_port_when_declined() {
    let stub = guarded_stub(|_| not_found()).await;
    let port = {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    let auth = json!({"client_id": "rholet", "redirect_port": port});
    let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "auth": auth}})).await;
    let mut client = home.session().await;
    let login = |client: &Client| {
        let rpc = client.session.rpc.clone();
        tokio::spawn(async move {
            rpc.call::<Value>("session.prompt", json!({"text": "/mcp login stub"}))
                .await
        })
    };

    let declined = login(&client);
    let elicitation = asked_user(&mut client).await;
    answer_user(&client, &elicitation, json!({"action": "decline"})).await;
    let declined = declined.await.unwrap().unwrap_err();
    assert!(declined.message.contains("cancelled"), "{declined:?}");

    let _login = login(&client);
    let elicitation = asked_user(&mut client).await;
    let ElicitationMode::Url { url } = &elicitation.mode else {
        panic!("not a page: {elicitation:?}")
    };
    let callback = format!("http://127.0.0.1:{port}/callback");
    let stray = reqwest::get(format!("{callback}?code=c&state=guess"))
        .await
        .unwrap();
    assert_eq!(stray.status(), 404);
    let paste = json!({"text": format!("/mcp login stub {callback}?code=c&state=guess")});
    let paste = client.error("session.prompt", paste).await;
    assert!(paste.message.contains("not the address"), "{paste:?}");
    assert!(stub.fetched("/token").is_empty());
    assert_eq!(browse(url, &stub.url).await.status(), 200);
    assert_eq!(stub.fetched("/token").len(), 1);
}

#[tokio::test]
async fn scopes_that_only_the_authorization_server_lists_are_not_requested() {
    let base = Arc::new(OnceLock::<String>::new());
    let own = base.clone();
    let stub = Stub::start(move |ask| {
        let mut answer = guarded(ask, own.get().unwrap(), |_| not_found());
        if let Answer::Http { body, .. } = &mut answer
            && let Ok(mut metadata) = serde_json::from_str::<Value>(body)
        {
            if ask.path.contains("oauth-protected-resource") {
                metadata.as_object_mut().unwrap().remove("scopes_supported");
            }
            if ask.path.contains("oauth-authorization-server") {
                metadata["scopes_supported"] = json!(["admin"]);
            }
            *body = metadata.to_string();
        }
        answer
    })
    .await;
    base.set(stub.url.clone()).unwrap();
    let auth = json!({"type": "client_credentials", "client_id": "a", "client_secret": "b"});
    let home = home(json!({"stub": {"url": format!("{}/mcp", stub.url), "auth": auth}})).await;
    home.session().await.ask("hi").await;
    let grant = &stub.fetched("/token")[0].text;
    assert!(
        grant.contains("client_credentials") && !grant.contains("scope"),
        "{grant}"
    );
}

#[tokio::test]
async fn a_deny_rule_and_configured_transport_headers_keep_working() {
    let stub = Stub::modern(json!({"tools": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("delete.all"), tool("a.b"), tool("a_b")]}).into(),
        "tools/call" => text(ask.params()["name"].as_str().unwrap()),
        _ => not_found(),
    })
    .await;
    let home = Home::new("").await;
    let headers = json!({"Accept": "application/json, text/event-stream"});
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto", "deny": ["mcp__my_stub__delete_all"]}},
        "mcp": {"config": {"servers": {"my.stub": {"url": format!("{}/mcp", stub.url), "headers": headers}}}},
    }});
    home.configure(&extra.to_string());
    let mut client = home.session().await;
    let denied = client.ask("call mcp__my_stub__delete_all {}").await;
    assert!(denied.contains("a deny rule matches"), "{denied}");
    assert_eq!(client.ask("call mcp__my_stub__a_b {}").await, "done: a_b");
    let offered = home.model.request(0)["tools"].to_string();
    assert_eq!(offered.matches(r#""mcp__my_stub__a_b"#).count(), 2, "{offered}");
}

#[tokio::test]
async fn a_collision_that_appears_later_does_not_steal_a_denied_tool_name() {
    let version = Arc::new(AtomicUsize::new(1));
    let current = version.clone();
    let stub = Stub::modern(json!({"tools": {"listChanged": true}}), move |ask| {
        match ask.rpc() {
            "tools/list" => {
                let mut tools = vec![tool("delete.all")];
                if current.load(Ordering::SeqCst) == 2 {
                    tools.push(tool("delete_all"));
                }
                json!({"tools": tools}).into()
            }
            "tools/call" => text(ask.params()["name"].as_str().unwrap()),
            "subscriptions/listen" => Answer::Stream,
            _ => not_found(),
        }
    })
    .await;
    let home = Home::new("").await;
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto", "deny": ["mcp__my_stub__delete_all"]}},
        "mcp": {"config": {"servers": {"my.stub": {"url": format!("{}/mcp", stub.url)}}}},
    }});
    home.configure(&extra.to_string());
    let mut client = home.session().await;
    let denied = client.ask("call mcp__my_stub__delete_all {}").await;
    assert!(denied.contains("a deny rule matches"), "{denied}");

    stub.wait_for("subscriptions/listen", 1).await;
    version.store(2, Ordering::SeqCst);
    stub.notify("notifications/tools/list_changed", json!({}));
    stub.wait_for("tools/list", 2).await;
    eventually("both tools are registered", async || {
        command(&client, "/mcp").await.contains("2 tools")
    })
    .await;
    client.ask("hi").await;
    let request = home.model.request(home.model.count() - 1);
    let hashed = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .find(|name| name.starts_with("mcp__my_stub__delete_all_"))
        .expect("the colliding tool carries a hash")
        .to_owned();
    let denied = client.ask("call mcp__my_stub__delete_all {}").await;
    assert!(denied.contains("a deny rule matches"), "{denied}");
    let answer = client.ask(&format!("call {hashed} {{}}")).await;
    assert_eq!(answer, "done: delete_all");
}

#[tokio::test]
async fn colliding_names_from_two_servers_keep_their_own_targets() {
    let one = Stub::modern(json!({"tools": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("act")]}).into(),
        "tools/call" => text("one"),
        _ => not_found(),
    })
    .await;
    let two = Stub::modern(json!({"tools": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("act")]}).into(),
        "tools/call" => text("two"),
        _ => not_found(),
    })
    .await;
    let prefix = "a".repeat(70);
    let first = format!("{prefix}x");
    let second = format!("{prefix}y");
    let mut servers = serde_json::Map::new();
    servers.insert(first.clone(), json!({"url": format!("{}/mcp", one.url)}));
    servers.insert(second.clone(), json!({"url": format!("{}/mcp", two.url)}));
    let home = home(Value::Object(servers)).await;
    let mut client = home.session().await;
    client.ask("hi").await;
    let names = |home: &Home| {
        let mut names: Vec<String> = home.model.request(0)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .filter(|name| name.starts_with("mcp__"))
            .collect();
        names.sort();
        names
    };
    let names = names(&home);
    assert_eq!(names.len(), 2, "{names:?}");
    assert_ne!(names[0], names[1], "{names:?}");

    let mut answers = Vec::new();
    for name in &names {
        answers.push((name.clone(), client.ask(&format!("call {name} {{}}")).await));
    }
    let mut targets: Vec<_> = answers.iter().map(|(_, answer)| answer.as_str()).collect();
    targets.sort();
    assert_eq!(targets, ["done: one", "done: two"]);

    command(&client, &format!("/mcp reconnect {first}")).await;
    for (name, answer) in answers {
        assert_eq!(client.ask(&format!("call {name} {{}}")).await, answer);
    }
}

#[tokio::test]
async fn an_unreachable_server_is_reported_with_the_reason() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let home = home(json!({"stub": {"url": format!("http://{address}/mcp")}})).await;
    let mut client = home.session().await;
    client.ask("hi").await;
    assert!(
        has_notice(&client, "Connection refused"),
        "{:?}",
        client.state().notices
    );
}

#[tokio::test]
async fn a_server_that_refuses_to_list_prompts_keeps_its_tools() {
    let stub = Stub::modern(json!({"tools": {}, "prompts": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("hi")]}).into(),
        "tools/call" => json!({
            "content": [{"type": "text", "text": "counted"}, {"type": "text", "text": r#"{"b":2,"a":1}"#}],
            "structuredContent": ask.arguments(),
        })
        .into(),
        "prompts/list" => Answer::Error(json!({"code": -32000, "message": "not for you"})),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    let repeated = client.ask(r#"call mcp__stub__hi {"a": 1, "b": 2}"#).await;
    assert_eq!(repeated, "done: counted\n{\"b\":2,\"a\":1}");
    let added = client.ask(r#"call mcp__stub__hi {"count": 42}"#).await;
    assert!(added.contains(r#"{"count":42}"#), "{added}");
    assert!(has_notice(&client, "does not list its prompts: not for you"));
}

#[tokio::test]
async fn a_refused_subscription_is_sent_again() {
    let stub = Stub::start(|ask| match ask.rpc() {
        "initialize" => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"resources": {"subscribe": true}},
            "serverInfo": {"name": "old", "version": "1"},
        })
        .into(),
        "resources/subscribe" => Answer::Error(json!({"code": -32002, "message": "no such resource"})),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    let watch = r#"call mcp__watch_resource {"server": "stub", "uri": "note://a", "watch": true}"#;
    for count in 1..=2 {
        let refused = client.ask(watch).await;
        assert!(refused.contains("no such resource"), "{refused}");
        assert_eq!(stub.asked("resources/subscribe").len(), count);
    }
}

#[tokio::test]
async fn prompts_become_commands_that_ask_for_what_is_missing() {
    let stub = Stub::modern(json!({"prompts": {}, "completions": {}}), |ask| match ask.rpc() {
        "prompts/list" => json!({"prompts": [{
            "name": "review",
            "arguments": [{"name": "file", "required": true}, {"name": "tone", "required": true}],
        }]})
        .into(),
        "completion/complete" => json!({"completion": {"values": ["kind", "harsh"]}}).into(),
        "prompts/get" => json!({"messages": [{"role": "user", "content": {
            "type": "text",
            "text": format!("Review {} and be {}", ask.arguments()["file"], ask.arguments()["tone"]),
        }}]})
        .into(),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    let rpc = client.session.rpc.clone();
    let running = tokio::spawn(async move {
        rpc.call::<Value>("session.prompt", json!({"text": r#"/stub:review "a b.rs""#}))
            .await
    });
    let elicitation = asked_user(&mut client).await;
    let ElicitationMode::Form { requested_schema } = &elicitation.mode else {
        panic!("not a form: {elicitation:?}")
    };
    let schema = serde_json::to_value(requested_schema).unwrap();
    let tone = &schema["properties"]["tone"];
    assert_eq!(tone["description"], "For example kind, harsh");
    assert!(tone.get("enum").is_none(), "{tone}");
    answer_user(
        &client,
        &elicitation,
        json!({"action": "accept", "content": {"tone": "blunt"}}),
    )
    .await;
    running.await.unwrap().unwrap();
    client.until_idle().await;
    assert_eq!(
        client.state().final_text().as_deref(),
        Some(r#"echo: Review "a b.rs" and be "blunt""#)
    );
    let completion = &stub.asked("completion/complete")[0];
    assert_eq!(completion.params()["context"]["arguments"]["file"], "a b.rs");
}

#[tokio::test]
async fn a_failed_prompt_list_after_reconnect_removes_the_old_commands() {
    let failing = Arc::new(AtomicBool::new(false));
    let failed = failing.clone();
    let stub = Stub::modern(json!({"prompts": {}}), move |ask| match ask.rpc() {
        "prompts/list" if failed.load(Ordering::SeqCst) => {
            Answer::Error(json!({"code": -32000, "message": "not now"}))
        }
        "prompts/list" => json!({"prompts": [{"name": "review"}]}).into(),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    let has_review = async |client: &Client| {
        client
            .call("command.list", json!({}))
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command["name"] == "stub:review")
    };
    eventually("the prompt is a command", async || has_review(&client).await).await;

    failing.store(true, Ordering::SeqCst);
    command(&client, "/mcp reconnect stub").await;
    eventually("the stale command is removed", async || {
        !has_review(&client).await
    })
    .await;
    client
        .until(|event| {
            matches!(event, Event::Notice { notice } if notice.text.contains("does not list its prompts: not now"))
        })
        .await;
}

#[tokio::test]
async fn resources_are_read_and_a_change_is_reported_before_the_next_step() {
    let stub = Stub::modern(json!({"resources": {"subscribe": true}}), |ask| match ask.rpc() {
        "resources/list" => json!({"resources": [{"uri": "note://a", "name": "a"}]}).into(),
        "resources/templates/list" => {
            json!({"resourceTemplates": [{"uriTemplate": "note://{id}", "name": "note"}]}).into()
        }
        "resources/read" => json!({"contents": [{"uri": ask.params()["uri"], "text": "the note"}]}).into(),
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    let listed = client.ask(r#"call mcp__list_resources {"server": "stub"}"#).await;
    assert!(
        listed.contains("note://a: a") && listed.contains("note://{id}: note"),
        "{listed}"
    );
    let read = client
        .ask(r#"call mcp__read_resource {"server": "stub", "uri": "note://a"}"#)
        .await;
    assert_eq!(read, "done: the note");
    client
        .ask(r#"call mcp__watch_resource {"server": "stub", "uri": "note://a", "watch": true}"#)
        .await;
    let listen = stub.wait_for("subscriptions/listen", 1).await;
    let filter = json!({"resourceSubscriptions": ["note://a"]});
    assert_eq!(listen.params()["notifications"], filter);

    let system = |index: usize| home.model.request(index)["system"].to_string();
    assert!(system(0).contains("Be kind to the stub."));
    stub.notify("notifications/resources/updated", json!({"uri": "note://a"}));
    for _ in 0..100 {
        client.ask("go on").await;
        if system(home.model.count() - 1).contains("stub: note://a") {
            return;
        }
    }
    panic!("the model never heard of the change");
}

#[tokio::test]
async fn a_changed_tool_list_replaces_the_tools() {
    let version = Arc::new(AtomicUsize::new(1));
    let current = version.clone();
    let stub = Stub::modern(json!({"tools": {"listChanged": true}}), move |ask| {
        match ask.rpc() {
            "tools/list" => json!({"tools": [tool(&format!("v{}", current.load(Ordering::SeqCst)))]}).into(),
            "tools/call" => text(ask.params()["name"].as_str().unwrap()),
            "subscriptions/listen" => Answer::Stream,
            _ => not_found(),
        }
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("call mcp__stub__v1 {}").await, "done: v1");
    stub.wait_for("subscriptions/listen", 1).await;
    version.store(2, Ordering::SeqCst);
    stub.notify("notifications/tools/list_changed", json!({}));
    stub.wait_for("tools/list", 2).await;
    eventually("the new tool is offered", async || {
        command(&client, "/mcp").await.contains("1 tools")
    })
    .await;
    assert_eq!(client.ask("call mcp__stub__v2 {}").await, "done: v2");
}

#[tokio::test]
async fn a_server_that_breaks_its_output_schema_gives_an_error() {
    let stub = Stub::modern(json!({"tools": {}}), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [{
            "name": "count",
            "inputSchema": {"type": "object"},
            "outputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]},
        }]})
        .into(),
        "tools/call" => json!({"content": [], "structuredContent": {"n": ask.arguments()["n"]}}).into(),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    assert_eq!(
        client.ask(r#"call mcp__stub__count {"n": 1}"#).await,
        r#"done: {"n":1}"#
    );
    let broken = client.ask(r#"call mcp__stub__count {"n": "one"}"#).await;
    assert!(
        broken.contains("The server broke its own output schema"),
        "{broken}"
    );
}

#[tokio::test]
async fn servers_that_do_not_know_discovery_are_greeted_the_old_way() {
    let stub = Stub::start(|ask| match ask.rpc() {
        "server/discover" => Answer::Http {
            status: "400 Bad Request",
            headers: vec![("content-type", "text/plain".into())],
            body: "Bad Request: no session".into(),
        },
        "initialize" => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "old", "version": "1"},
        })
        .into(),
        "tools/list" => json!({"tools": [tool("hi")]}).into(),
        "tools/call" => text("hi"),
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("call mcp__stub__hi {}").await, "done: hi");
    let status = command(&client, "/mcp").await;
    assert_eq!(status, "stub: old 1, protocol 2025-03-26, 1 tools, 0 prompts");
    let version = &stub.asked("tools/call")[0].headers["mcp-protocol-version"];
    assert_eq!(version, "2025-03-26");
}

/// Exits after every tool call. Asks the user in the middle of `ask`, the way servers did before
/// 2026-07-28.
const STDIO_SERVER: &str = r#"
say() { printf '%s\n' "$1"; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"local","version":"1"}}}' ;;
    *'"tools/list"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"tools":[{"name":"ask","inputSchema":{"type":"object"}}]}}' ;;
    *'"tools/call"'*) call=$id; say '{"jsonrpc":"2.0","id":"form","method":"elicitation/create","params":{"message":"Name?","requestedSchema":FORM}}' ;;
    *'"action":"accept"'*) say '{"jsonrpc":"2.0","id":'$call',"result":{"content":[{"type":"text","text":"thanks"}]}}'; exit ;;
    *'"id"'*) say '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32601,"message":"not found"}}' ;;
  esac
done"#;

#[tokio::test]
async fn a_server_may_ask_during_a_call_and_is_started_again_when_it_exits() {
    let home = home(json!({"local": {"command": "sh", "args": ["../server.sh"]}})).await;
    fs::write(home.path("server.sh"), STDIO_SERVER.replace("FORM", FORM)).unwrap();
    let mut client = home.session().await;
    for _ in 0..2 {
        client.prompt("call mcp__local__ask {}").await;
        let elicitation = asked_user(&mut client).await;
        assert_eq!(elicitation.message, "[local] Name?");
        answer_user(
            &client,
            &elicitation,
            json!({"action": "accept", "content": {"name": "Ada"}}),
        )
        .await;
        client.until_idle().await;
        assert_eq!(client.state().final_text().as_deref(), Some("done: thanks"));
    }
}

fn task(status: &str, more: Value) -> Answer {
    let mut task = json!({
        "taskId": "t1",
        "status": status,
        "createdAt": "2026-07-28T10:00:00Z",
        "lastUpdatedAt": "2026-07-28T10:00:00Z",
        "ttlMs": null,
        "pollIntervalMs": 100,
    });
    merge_json(&mut task, more);
    task.into()
}

fn tasks_capability() -> Value {
    json!({"tools": {}, "extensions": {"io.modelcontextprotocol/tasks": {}}})
}

#[tokio::test]
async fn a_task_is_followed_to_its_result_and_asks_once() {
    let answered = AtomicUsize::new(0);
    let stub = Stub::modern(tasks_capability(), move |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("greet")]}).into(),
        "tools/call" => task("working", json!({"resultType": "task"})),
        "tasks/get" if answered.load(Ordering::SeqCst) == 0 => task(
            "input_required",
            json!({"inputRequests": {"who": {"method": "elicitation/create", "params": {
                "message": "Who?",
                "requestedSchema": serde_json::from_str::<Value>(FORM).unwrap(),
            }}}}),
        ),
        "tasks/get" => task(
            "completed",
            json!({"result": {"content": [{"type": "text", "text": "hello"}]}}),
        ),
        "tasks/update" => {
            answered.fetch_add(1, Ordering::SeqCst);
            json!({}).into()
        }
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    client.prompt("call mcp__stub__greet {}").await;
    let elicitation = asked_user(&mut client).await;
    let polls = stub.asked("tasks/get").len();
    stub.wait_for("tasks/get", polls + 3).await;
    answer_user(
        &client,
        &elicitation,
        json!({"action": "accept", "content": {"name": "Ada"}}),
    )
    .await;
    client.until_idle().await;
    assert_eq!(client.state().final_text().as_deref(), Some("done: hello"));

    let updates = stub.asked("tasks/update");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].params()["taskId"], "t1");
    assert_eq!(
        updates[0].params()["inputResponses"]["who"],
        json!({"action": "accept", "content": {"name": "Ada"}})
    );
    assert_eq!(updates[0].headers["mcp-name"], "t1");
    let filter = &stub.asked("subscriptions/listen")[0];
    assert_eq!(filter.params()["notifications"], json!({"taskIds": ["t1"]}));
    let call = stub.asked("tools/call").remove(0);
    let declared = &call.params()["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"];
    assert!(
        declared["io.modelcontextprotocol/tasks"].is_object(),
        "{declared}"
    );
}

#[tokio::test]
async fn a_task_ends_as_soon_as_the_server_reports_it() {
    let stub = Stub::modern(tasks_capability(), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("build")]}).into(),
        "tools/call" => task(
            "working",
            json!({"resultType": "task", "pollIntervalMs": 3_600_000}),
        ),
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    client.prompt("call mcp__stub__build {}").await;
    stub.wait_for("subscriptions/listen", 1).await;
    let Answer::Result(failed) = task(
        "failed",
        json!({"error": {"code": -32603, "message": "out of disk"}}),
    ) else {
        unreachable!()
    };
    stub.notify("notifications/tasks", failed);
    client.until_idle().await;
    let text = client.state().final_text().unwrap();
    assert!(text.contains("out of disk"), "{text}");
}

#[tokio::test]
async fn cancelling_a_turn_cancels_its_task() {
    let stub = Stub::modern(tasks_capability(), |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("build")]}).into(),
        "tools/call" => task("working", json!({"resultType": "task"})),
        "tasks/get" => task("working", json!({})),
        "tasks/cancel" => json!({}).into(),
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let mut client = home.session().await;
    client.prompt("call mcp__stub__build {}").await;
    stub.wait_for("tasks/get", 1).await;
    client.call("session.cancel", json!({})).await;
    client.until_idle().await;
    let cancel = stub.wait_for("tasks/cancel", 1).await;
    assert_eq!(cancel.params()["taskId"], "t1");
}

#[tokio::test]
async fn a_task_survives_a_crash_of_the_session() {
    let finished = Arc::new(AtomicUsize::new(0));
    let state = finished.clone();
    let stub = Stub::modern(tasks_capability(), move |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("build")]}).into(),
        "tools/call" => task("working", json!({"resultType": "task"})),
        "tasks/get" if state.load(Ordering::SeqCst) == 0 => task("working", json!({})),
        "tasks/get" => task(
            "completed",
            json!({"result": {"content": [{"type": "text", "text": "built"}]}}),
        ),
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = home_with(&stub).await;
    let client = home.session().await;
    client.prompt("call mcp__stub__build {}").await;
    stub.wait_for("tasks/get", 1).await;
    let id = client.session.id.clone();
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;
    finished.store(1, Ordering::SeqCst);

    let mut client = home.attach(&id).await;
    client.until_idle().await;
    let text = client.state().final_text().unwrap();
    let told = "[A tool call from before a restart ended: build of the MCP server stub]\nbuilt";
    assert!(text.contains(told), "{text}");
}

#[tokio::test]
async fn tasks_of_two_servers_with_one_id_both_survive_a_crash_and_keep_their_images() {
    let finished = Arc::new(AtomicUsize::new(0));
    let serve = |name: &'static str| {
        let state = finished.clone();
        Stub::modern(tasks_capability(), move |ask| match ask.rpc() {
            "tools/list" => {
                let mut build = tool("build");
                build["annotations"] = json!({"readOnlyHint": true});
                json!({"tools": [build]}).into()
            }
            "tools/call" => task("working", json!({"resultType": "task"})),
            "tasks/get" if state.load(Ordering::SeqCst) == 0 => task("working", json!({})),
            "tasks/get" => task(
                "completed",
                json!({"result": {"content": [
                    {"type": "text", "text": format!("built by {name}")},
                    {"type": "image", "mimeType": "image/png", "data": "aW1n"},
                ]}}),
            ),
            "subscriptions/listen" => Answer::Stream,
            _ => not_found(),
        })
    };
    let (a, b) = (serve("a").await, serve("b").await);
    let home = home(json!({
        "a": {"url": format!("{}/mcp", a.url)},
        "b": {"url": format!("{}/mcp", b.url)},
    }))
    .await;
    let client = home.session().await;
    client.prompt("call mcp__a__build {} | mcp__b__build {}").await;
    a.wait_for("tasks/get", 1).await;
    b.wait_for("tasks/get", 1).await;
    let id = client.session.id.clone();
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;
    finished.store(1, Ordering::SeqCst);

    let mut client = home.attach(&id).await;
    let mut told = String::new();
    while !(told.contains("built by a") && told.contains("built by b")) {
        client.next().await;
        told = serde_json::to_string(&client.state().messages).unwrap();
    }
    assert_eq!(told.matches(r#""data":"aW1n""#).count(), 2, "{told}");
}

#[tokio::test]
async fn a_finished_task_is_kept_until_its_result_is_stored() {
    let completions = Arc::new(AtomicUsize::new(0));
    let served = completions.clone();
    let stub = Stub::modern(tasks_capability(), move |ask| match ask.rpc() {
        "tools/list" => json!({"tools": [tool("build")]}).into(),
        "tools/call" => task("working", json!({"resultType": "task"})),
        "tasks/get" if served.fetch_add(1, Ordering::SeqCst) == 0 => task(
            "completed",
            json!({"result": {"content": [{"type": "text", "text": "built"}]}}),
        ),
        "tasks/get" => Answer::Error(json!({"code": -32602, "message": "the task is gone"})),
        "subscriptions/listen" => Answer::Stream,
        _ => not_found(),
    })
    .await;
    let home = Home::new("").await;
    let hook = json!({"on": "tool.after", "command": "touch stored.txt; sleep 30"});
    let extra = json!({"plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "hooks": {"config": {"hooks": [hook]}},
        "mcp": {"config": {"servers": {"stub": {"url": format!("{}/mcp", stub.url)}}}},
    }});
    home.configure(&extra.to_string());
    let client = home.session().await;
    client.prompt("call mcp__stub__build {}").await;
    eventually("the task ended", async || home.read("stored.txt").is_some()).await;
    let id = client.session.id.clone();
    kill(home.pid(&id), "KILL");
    eventually("the process died", async || {
        home.ok(&["list"]).await.contains("stopped")
    })
    .await;
    stub.stop();
    let mut client = home.attach(&id).await;
    client.until_idle().await;
    let text = client.state().final_text().unwrap();
    assert!(text.contains("build of the MCP server stub]\nbuilt"), "{text}");
    assert_eq!(completions.load(Ordering::SeqCst), 1);
}
