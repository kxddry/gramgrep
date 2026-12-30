use std::time::Duration;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header, request::Builder},
    response::{Redirect, Response},
    routing::post,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{ClientConfig, ProtocolVersion, ServerNotification},
    transport::async_rw::AsyncRwTransport,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::{
    io::{DuplexStream, duplex, split},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};
use tower::ServiceExt as _;

use super::*;

const HOST: &str = "127.0.0.1:8765";
const ORIGIN: &str = "http://localhost:3000";
const BEARER: &str = "Bearer synthetic-secret";
const DEADLINE: Duration = Duration::from_secs(10);

async fn fixture(settings: &[(&str, &str)]) -> Result<(TempDir, Arc<Server>)> {
    let dir = tempfile::tempdir()?;
    let values = [(TOKEN, "synthetic-secret"), ("TG_UPDATE_CHECK", "off")]
        .into_iter()
        .chain(settings.iter().copied())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let config = Config::from_values(values, &dir.path().join("test.env"))?;
    Ok((dir, Arc::new(Server::new(App::start(config, true).await?))))
}

fn request(method: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
}

async fn send(router: &Router, req: Builder, body: Value) -> Response {
    router
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

async fn response_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn start_proxy(server: &Server) -> (DuplexStream, JoinHandle<Result<()>>) {
    let (client_io, proxy_io) = duplex(16 * 1024);
    let (reader, writer) = split(proxy_io);
    let cfg = server.app.config.clone();
    let bridge = tokio::spawn(async move {
        proxy::bridge(&cfg, "", AsyncRwTransport::new(reader, writer)).await
    });
    (client_io, bridge)
}

#[tokio::test]
async fn http_requires_auth_but_liveness_reveals_no_state() -> Result<()> {
    let (_dir, no_token) = fixture(&[(TOKEN, "")]).await?;
    assert!(http::router(no_token.clone(), CancellationToken::new()).is_err());
    assert!(proxy(&no_token.app.config, "").await.is_err());

    let (_dir, server) = fixture(&[]).await?;
    let router = http::router(server, CancellationToken::new())?;
    let health = send(&router, Request::get("/healthz"), Value::Null).await;
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(response_json(health).await, json!({"ok": true}));

    for fields in [
        vec![],
        vec!["Bearer wrong"],
        vec!["Basic synthetic-secret"],
        vec!["Bearer  synthetic-secret"],
        vec!["Bearer "],
        vec![BEARER, BEARER],
    ] {
        let mut req = request("POST")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN);
        for value in fields {
            req = req.header(header::AUTHORIZATION, value);
        }
        let response = send(&router, req, Value::Null).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN
        );
        assert_eq!(response_json(response).await["error"]["code"], -32001);
    }
    Ok(())
}

#[tokio::test]
async fn enforce_host_origin_and_preflight_before_dispatch() -> Result<()> {
    let (_dir, server) = fixture(&[]).await?;
    let router = http::router(server, CancellationToken::new())?;
    for method in ["POST", "GET", "DELETE", "OPTIONS"] {
        for host in [
            "evil.example:8765",
            "localhost:80@evil.example",
            "127.0.0.1:8765.evil",
            "localhost:0",
            "localhost:65536",
            "localhost:+80",
            "localhost:abc",
            "localhost:*",
        ] {
            let req = request(method).header(header::HOST, host);
            assert_eq!(
                send(&router, req, Value::Null).await.status(),
                StatusCode::MISDIRECTED_REQUEST
            );
        }
        let duplicate = request(method)
            .header(header::HOST, HOST)
            .header(header::HOST, HOST);
        assert_eq!(
            send(&router, duplicate, Value::Null).await.status(),
            StatusCode::MISDIRECTED_REQUEST
        );
        for origins in [
            vec![""],
            vec!["https://evil.example"],
            vec!["http://localhost:3000.evil"],
            vec!["null"],
            vec![ORIGIN, ORIGIN],
        ] {
            let mut req = request(method).header(header::HOST, HOST);
            for value in origins {
                req = req.header(header::ORIGIN, value);
            }
            assert_eq!(
                send(&router, req, Value::Null).await.status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    let req = request("OPTIONS")
        .header(header::HOST, "[::1]:8080")
        .header(header::ORIGIN, ORIGIN);
    let response = send(&router, req, Value::Null).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let headers = response.headers();
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
    assert_eq!(headers[header::VARY], "Origin");
    assert!(
        headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()?
            .contains("Mcp-Method")
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupts_an_incomplete_authenticated_post() -> Result<()> {
    let (_dir, server) = fixture(&[]).await?;
    let stop = CancellationToken::new();
    let router = http::router(server, stop.clone())?;
    let stream = futures::stream::pending::<std::io::Result<Vec<u8>>>();
    let req = request("POST")
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, BEARER)
        .body(Body::from_stream(stream))?;
    let mut response = std::pin::pin!(router.oneshot(req));
    assert!(futures::poll!(&mut response).is_pending());
    stop.cancel();
    let response = timeout(DEADLINE, response).await??;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[tokio::test]
async fn http_accepts_an_omitted_default_port_but_checks_authority() -> Result<()> {
    let (_dir, server) = fixture(&[]).await?;
    let router = http::router(server, CancellationToken::new())?;
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        let req = request("POST")
            .header(header::HOST, host)
            .header(header::ORIGIN, format!("http://{host}"))
            .header(header::AUTHORIZATION, BEARER);
        assert_eq!(
            send(&router, req, body.clone()).await.status(),
            StatusCode::OK
        );
    }
    let conflicting = request("POST")
        .uri("http://different.example/mcp")
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, BEARER);
    assert_eq!(
        send(&router, conflicting, body).await.status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn stateless_calls_apply_the_advertised_prefix_and_policy() -> Result<()> {
    let (_dir, server) = fixture(&[
        ("TG_TOOL_PREFIX", "tg_"),
        ("TELEGRAM_ALLOWED_CHAT_IDS", "101"),
    ])
    .await?;
    let router = http::router(server, CancellationToken::new())?;
    let post = async |method: &str, params: Value| {
        let req = request("POST")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, BEARER);
        let res = send(
            &router,
            req,
            json!({"jsonrpc":"2.0","id":42,"method":method,"params":params}),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
        assert!(!res.headers().contains_key("mcp-session-id"));
        let json = response_json(res).await;
        assert_eq!(json["id"], 42);
        json
    };
    let tools = post("tools/list", json!({})).await;
    let tools = tools["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "tg_health"));
    assert!(!tools.iter().any(|t| t["name"] == "tg_sql"));
    for name in ["health", "tg_sql", "tg_send"] {
        let response = post("tools/call", json!({"name":name})).await;
        assert_eq!(response["error"]["code"], -32602);
    }
    let health = post("tools/call", json!({"name":"tg_health"})).await;
    let payload: Value =
        serde_json::from_str(health["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(payload["ok"], true);
    assert!(health["result"].get("structuredContent").is_none());
    let rejected = post(
        "tools/call",
        json!({"name":"tg_health","arguments":{"unexpected":true}}),
    )
    .await;
    assert_eq!(rejected["result"]["isError"], true);
    let failure: Value =
        serde_json::from_str(rejected["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(failure["ok"], false);

    let list = post("resources/list", json!({})).await;
    assert_eq!(list["result"]["resources"].as_array().unwrap().len(), 2);
    for uri in ["telegram://schema", INBOX, "telegram://health/private"] {
        let response = post("resources/read", json!({"uri":uri})).await;
        assert_eq!(response["error"]["code"], -32002);
    }
    let notes = post("resources/read", json!({"uri":"telegram://changelog"})).await;
    assert_eq!(notes["result"]["contents"][0]["mimeType"], "text/markdown");
    Ok(())
}

#[tokio::test]
async fn discovery_is_private_and_custom_allowlists_replace_defaults() -> Result<()> {
    let (_dir, server) = fixture(&[
        ("MCP_ALLOWED_HOSTS", "mcp.example:443"),
        ("MCP_ALLOWED_ORIGINS", "https://app.example"),
    ])
    .await?;
    let router = http::router(server, CancellationToken::new())?;
    let req = request("OPTIONS").header(header::HOST, HOST);
    assert_eq!(
        send(&router, req, Value::Null).await.status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    for method in ["server/discover", "tools/list", "resources/list"] {
        let req = request("POST")
            .header(header::HOST, "mcp.example:443")
            .header(header::ORIGIN, "https://app.example")
            .header(header::AUTHORIZATION, "bEaReR synthetic-secret")
            .header("Mcp-Method", method)
            .header("MCP-Protocol-Version", "2026-07-28");
        let body = json!({"jsonrpc":"2.0","id":"modern","method":method,"params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":{}
        }}});
        let response = send(&router, req, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let result = &response_json(response).await["result"];
        assert_eq!(result["ttlMs"], DISCOVERY_TTL_MS);
        assert_eq!(result["cacheScope"], "private");
        if method == "resources/list" {
            assert!(
                result["resources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["uri"] == INBOX)
            );
        }
    }
    Ok(())
}

#[test]
fn responses_keep_text_and_jpegs_in_order() {
    let mut output = Output::new(json!({"frames":2}));
    output.images = vec![vec![1, 2], vec![3]];
    let result = tool_result(Ok(output));
    assert_eq!(result.is_error, Some(false));
    assert!(result.content[0].as_text().is_some());
    assert_eq!(result.content[1].as_image().unwrap().data, "AQI=");
    assert_eq!(result.content[2].as_image().unwrap().data, "Aw==");
    assert_eq!(
        result.content[2].as_image().unwrap().mime_type,
        "image/jpeg"
    );
}

#[tokio::test]
async fn proxy_rejects_non_loopback_hosts_and_endpoint_overrides() -> Result<()> {
    let (_dir, server) = fixture(&[]).await?;
    for url in [
        "https://example.com/mcp",
        "http://127.0.0.1:8765@evil.example/mcp",
        "http://127.0.0.1:3333/mcp",
        "http://127.0.0.1:8765/mcp?token=bad",
    ] {
        assert!(proxy(&server.app.config, url).await.is_err());
    }
    let (_dir, server) = fixture(&[("MCP_HOST", "0.0.0.0")]).await?;
    assert!(proxy(&server.app.config, "").await.is_err());
    Ok(())
}

#[tokio::test]
async fn proxy_does_not_follow_http_redirects() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port().to_string();
    let (_dir, server) = fixture(&[("MCP_PORT", &port)]).await?;
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(post(move |uri: axum::http::Uri| async move {
        tx.send(uri.path().to_owned()).unwrap();
        Redirect::temporary("/elsewhere")
    }));
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let http = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
    });
    let (io, bridge) = start_proxy(&server);
    let handshake =
        ClientConfig::default().serve_with_lifecycle(io, ClientLifecycleMode::Initialize);
    assert!(timeout(DEADLINE, handshake).await?.is_err());
    assert!(timeout(DEADLINE, bridge).await??.is_err());
    stop.cancel();
    timeout(DEADLINE, http).await???;
    assert_eq!(requests.recv().await.as_deref(), Some("/mcp"));
    assert!(requests.recv().await.is_none());
    Ok(())
}

#[tokio::test]
async fn stdio_limits_subscriptions_and_stops_with_a_listener() -> Result<()> {
    let (_dir, server) = fixture(&[(TOKEN, ""), ("TELEGRAM_ALLOWED_CHAT_IDS", "101:7")]).await?;
    let (client_io, server_io) = duplex(16 * 1024);
    let stop = CancellationToken::new();
    let events = server.app.events.clone();
    let task = tokio::spawn(server.serve_with_ct(server_io, stop.child_token()));
    let client = timeout(
        DEADLINE,
        ClientConfig::default().serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        ),
    )
    .await??;
    let filter = SubscriptionFilter::builder()
        .resource_subscriptions([HEALTH, INBOX])
        .build();
    let mut subscription = timeout(DEADLINE, client.listen(filter)).await??;
    let service = timeout(DEADLINE, task).await???;
    assert_eq!(
        subscription.acknowledged(),
        &SubscriptionFilter::builder()
            .resource_subscription(HEALTH)
            .build()
    );
    events.publish(json!({"chat_id":101,"topic_id":7,"kind":"edit","text":"private"}));
    let notification = timeout(DEADLINE, subscription.next()).await??;
    assert!(
        matches!(notification, Some(ServerNotification::ResourceUpdatedNotification(r)) if r.params.uri == HEALTH)
    );
    stop.cancel();
    timeout(DEADLINE, service.waiting()).await??;
    timeout(DEADLINE, client.cancel()).await??;
    Ok(())
}

#[tokio::test]
async fn proxy_accepts_an_inline_subscription_without_a_discovery_request() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port().to_string();
    let (_dir, server) = fixture(&[("MCP_PORT", &port)]).await?;
    let stop = CancellationToken::new();
    let router = http::router(server.clone(), stop.child_token())?;
    let shutdown = stop.clone();
    let http = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
    });
    let (mut io, bridge) = start_proxy(&server);
    let request = json!({"jsonrpc":"2.0","id":"sub","method":"subscriptions/listen","params":{
        "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                 "io.modelcontextprotocol/clientCapabilities":{}},
        "notifications":{"resourceSubscriptions":[INBOX]}
    }});
    io.write_all(format!("{request}\n").as_bytes()).await?;
    let mut line = String::new();
    timeout(DEADLINE, BufReader::new(&mut io).read_line(&mut line)).await??;
    let ack: Value = serde_json::from_str(&line)?;
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    drop(io);
    timeout(DEADLINE, bridge).await???;
    stop.cancel();
    timeout(DEADLINE, http).await???;
    Ok(())
}

#[tokio::test]
async fn stdio_proxy_round_trips_both_protocol_lifecycles_and_cancels() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port().to_string();
    let (_dir, server) = fixture(&[("MCP_PORT", &port), ("MCP_HOST", "localhost")]).await?;
    let stop = CancellationToken::new();
    let router = http::router(server.clone(), stop.child_token())?;
    let shutdown = stop.clone();
    let http = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
    });
    for modern in [false, true] {
        let (client_io, bridge) = start_proxy(&server);
        let lifecycle = if modern {
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            }
        } else {
            ClientLifecycleMode::Initialize
        };
        let client = timeout(
            DEADLINE,
            ClientConfig::default().serve_with_lifecycle(client_io, lifecycle),
        )
        .await??;
        assert_eq!(
            client
                .peer_info()
                .unwrap()
                .capabilities
                .resources
                .as_ref()
                .unwrap()
                .subscribe,
            modern.then_some(true)
        );
        let result = timeout(
            DEADLINE,
            client.call_tool(CallToolRequestParams::new("health")),
        )
        .await??;
        assert_eq!(result.is_error, Some(false));
        if modern {
            // The proxy must deliver the subscription while the first POST is
            // waiting. Only its acknowledgment lets us publish the wakeup event.
            let args = json!({"after_seq": 0});
            let wait = client.call_tool(
                CallToolRequestParams::new("wait")
                    .with_arguments(args.as_object().unwrap().clone()),
            );
            let listen = async {
                let filter = SubscriptionFilter::builder()
                    .resource_subscription(INBOX)
                    .build();
                let mut subscription = client.listen(filter.clone()).await?;
                assert_eq!(subscription.acknowledged(), &filter);
                server.app.inbox_changed();
                let notification = subscription.next().await?;
                assert!(
                    matches!(notification, Some(ServerNotification::ResourceUpdatedNotification(r)) if r.params.uri == INBOX)
                );
                server
                    .app
                    .events
                    .publish(json!({"chat_id":123,"kind":"new","text":"private"}));
                let notification = subscription.next().await?;
                assert!(
                    matches!(notification, Some(ServerNotification::ResourceUpdatedNotification(r)) if r.params.uri == INBOX)
                );
                subscription.cancel().await
            };
            let (events, ()) =
                timeout(DEADLINE, async { tokio::try_join!(biased; wait, listen) }).await??;
            let response: Value = serde_json::from_str(&events.content[0].as_text().unwrap().text)?;
            assert_eq!(response["data"]["events"][0]["chat_id"], 123);
        }
        timeout(DEADLINE, client.cancel()).await??;
        timeout(DEADLINE, bridge).await???;
    }
    stop.cancel();
    timeout(DEADLINE, http).await???;
    Ok(())
}

#[tokio::test]
async fn merged_history_over_stdio_preserves_distinct_saved_chats() -> Result<()> {
    use grammers_client::tl::types as t;

    let (_dir, mut server) = fixture(&[
        ("TG_TOOL_PREFIX", "tg_"),
        ("TELEGRAM_SESSION_NAME_A", "a"),
        ("TELEGRAM_SESSION_NAME_B", "b"),
    ])
    .await?;
    let app = &mut Arc::get_mut(&mut server).unwrap().app;
    app.install_offline(crate::Account::offline("a", 101));
    app.install_offline(crate::Account::offline("b", 102));
    app.history_page = Some(Arc::new(|label, ascending, bound, _| {
        assert!(ascending);
        assert_eq!(bound, 0);
        let user_id = if label == "a" { 101 } else { 102 };
        let row = crate::record::tests::fixture(t::PeerUser { user_id }.into(), 7);
        Ok(t::messages::Messages {
            messages: vec![row.into()],
            chats: vec![],
            users: vec![],
            topics: vec![],
        }
        .into())
    }));
    let (client_io, server_io) = duplex(16 * 1024);
    let stop = CancellationToken::new();
    let task = tokio::spawn(server.serve_with_ct(server_io, stop.child_token()));
    let client = timeout(DEADLINE, ClientConfig::default().serve(client_io)).await??;
    let service = timeout(DEADLINE, task).await???;
    let tools = timeout(DEADLINE, client.list_all_tools()).await??;
    let messages = tools.iter().find(|t| t.name == "tg_messages").unwrap();
    let mut args = json!({"account":"all","chat":"me","after_id":0,"limit":1});
    for (label, chat) in [("a", 101), ("b", 102)] {
        let request = CallToolRequestParams::new("tg_messages")
            .with_arguments(args.as_object().unwrap().clone());
        let reply = timeout(DEADLINE, client.call_tool(request)).await??;
        assert_eq!(reply.is_error, Some(false));
        let result: Value = serde_json::from_str(&reply.content[0].as_text().unwrap().text)?;
        let rows = result["data"]["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["account"], label);
        assert_eq!(rows[0]["chat_id"], chat);
        assert_eq!(rows[0]["id"], 7);
        let meta = &result["meta"];
        assert_eq!(meta["order"], "asc");
        assert_eq!(meta["truncated"], label == "a");
        if label == "a" {
            assert!(meta["next_cursor"].is_string());
            args["cursor"] = meta["next_cursor"].clone();
        } else {
            assert!(meta.get("next_cursor").is_none());
        }
    }
    assert!(messages.input_schema["properties"]["cursor"].is_object());
    stop.cancel();
    timeout(DEADLINE, service.waiting()).await??;
    timeout(DEADLINE, client.cancel()).await??;
    Ok(())
}
