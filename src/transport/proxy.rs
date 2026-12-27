use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, stream::FuturesUnordered};
use rmcp::{
    RoleServer,
    model::{
        ClientConfig, ClientJsonRpcMessage, ClientRequest, DiscoverRequest, DiscoverRequestParams,
        GetMeta, ProtocolVersion, RequestId, RequestMetaObject, ServerJsonRpcMessage, ServerResult,
    },
    transport::{
        StreamableHttpClientTransport, Transport, async_rw::AsyncRwTransport, stdio_pipes,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};

use super::{Config, token};

const DEFAULT_PORT: u16 = 8765;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

fn endpoint(cfg: &Config, url: &str) -> Result<String> {
    let host = match cfg.get("MCP_HOST").unwrap_or("127.0.0.1") {
        "127.0.0.1" => "127.0.0.1",
        "::1" | "[::1]" => "[::1]",
        name if name.eq_ignore_ascii_case("localhost") => "localhost",
        _ => bail!("The proxy requires a loopback MCP_HOST"),
    };
    let port = cfg
        .get("MCP_PORT")
        .map(str::parse::<u16>)
        .transpose()
        .context("Invalid MCP_PORT")?
        .unwrap_or(DEFAULT_PORT);
    ensure!(port != 0, "Invalid MCP_PORT");
    // Never let a client override the destination of the profile's secret.
    let target = format!("http://{host}:{port}/mcp");
    ensure!(
        url.is_empty() || url == target,
        "Proxy URL must match the configured loopback endpoint"
    );
    Ok(target)
}

pub async fn proxy(cfg: &Config, url: &str) -> Result<()> {
    let (reader, writer) = stdio_pipes();
    bridge(cfg, url, AsyncRwTransport::new(reader, writer)).await
}

// Stdio clients can skip discovery and open directly with an inline request.
// The HTTP worker treats its first POST as a handshake and waits for a final
// response, discarding intermediate notifications. Give it its own discovery
// in this case so that even a subscriptions/listen opener can stream.
async fn discover(remote: &mut StreamableHttpClientTransport<reqwest::Client>) -> Result<()> {
    let client = ClientConfig::default();
    let mut request = DiscoverRequest::new(DiscoverRequestParams {});
    request
        .extensions
        .insert(RequestMetaObject::with_client_context(
            ProtocolVersion::LATEST,
            client.client_info,
            client.capabilities,
        ));
    let id = RequestId::String(uuid::Uuid::new_v4().to_string().into());
    remote
        .send(ClientJsonRpcMessage::request(
            ClientRequest::DiscoverRequest(request),
            id.clone(),
        ))
        .await?;
    ensure!(
        matches!(remote.receive().await, Some(ServerJsonRpcMessage::Response(response))
            if response.id == id && matches!(response.result, ServerResult::DiscoverResult(_))),
        "Loopback MCP discovery failed"
    );
    Ok(())
}

pub(super) async fn bridge(
    cfg: &Config,
    url: &str,
    mut local: impl Transport<RoleServer>,
) -> Result<()> {
    let options = StreamableHttpClientTransportConfig::with_uri(endpoint(cfg, url)?)
        .auth_header(token(cfg)?)
        .reinit_on_expired_session(false);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
            ],
        )
        .connect_timeout(CONNECT_TIMEOUT)
        .build()?;
    let limit = options.max_concurrent_requests + options.channel_buffer_capacity;
    let Some(first) = local.receive().await else {
        local.close().await?;
        return Ok(());
    };
    let mut remote = StreamableHttpClientTransport::with_client(client, options);
    if let ClientJsonRpcMessage::Request(request) = &first
        && !matches!(
            request.request,
            ClientRequest::InitializeRequest(_) | ClientRequest::DiscoverRequest(_)
        )
        && request.request.get_meta().protocol_version().is_some()
    {
        tokio::time::timeout(CONNECT_TIMEOUT, discover(&mut remote))
            .await
            .context("Loopback MCP discovery timed out")??;
    }
    // A send may wait for the POST response. Continue forwarding concurrent
    // requests, stream notifications and cancellations while it is outstanding.
    let mut pending = FuturesUnordered::new();
    pending.push(remote.send(first));
    loop {
        tokio::select! {
            msg = local.receive(), if pending.len() < limit => match msg {
                Some(msg) => pending.push(remote.send(msg)),
                None => break,
            },
            Some(sent) = pending.next(), if !pending.is_empty() => {
                sent.context("Cannot reach the authenticated loopback MCP server")?;
            }
            msg = remote.receive() => {
                local.send(msg.context("Loopback MCP connection closed")?).await?;
            }
        }
    }
    // Dropping the worker also closes its startup channel if stdin ended mid-handshake.
    drop(pending);
    drop(remote);
    local.close().await?;
    Ok(())
}
