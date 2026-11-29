//! MCP tools backed by the same per-network REST API as the explorer.
use anyhow::{bail, Context, Result};
use axum::{
    extract::ConnectInfo,
    http::{header, request::Parts},
    Router,
};
use ckbadger_api::cycles::CYCLES_RESULT_WAIT_TIMEOUT;
use ckbadger_api::routes::{self, Arguments, Exposure, Operation};
use reqwest::{Client, Url};
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ErrorData, ServerHandler,
};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CALCULATION_REQUEST_TIMEOUT: Duration =
    Duration::from_secs(CYCLES_RESULT_WAIT_TIMEOUT.as_secs() + 5);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const LARGE_RESPONSE_BYTES: usize = 8 * MAX_RESPONSE_BYTES;
const MAX_ERROR_BYTES: usize = 4096;
const MAX_OUTPUT_INDEX: u16 = i16::MAX as u16;

struct Endpoint {
    tool: Tool,
    path: &'static str,
    method: reqwest::Method,
    expects_body: bool,
    request_timeout: Duration,
    response_limit: usize,
    legacy: Option<&'static str>,
}

fn catalog() -> Result<BTreeMap<String, Endpoint>> {
    let mut catalog = BTreeMap::new();
    for route in routes::operations() {
        let exports = match &route.policy {
            Exposure::Read(args) | Exposure::LargeRead(args) => [Some((None, None, args)), None],
            Exposure::Legacy(name, args) => [Some((Some(*name), None, args)), None],
            Exposure::LegacyProjection(name, args) => {
                [Some((Some(*name), None, args)), Some((None, None, args))]
            }
            Exposure::Calculation(description, args) => {
                [Some((None, Some(*description), args)), None]
            }
            Exposure::RestOnly(_) => continue,
        };
        for (legacy, calculation, args) in exports.into_iter().flatten() {
            let endpoint = describe_endpoint(&route, legacy, calculation, args)?;
            let name = endpoint.tool.name.to_string();
            if catalog.insert(name.clone(), endpoint).is_some() {
                bail!("duplicate MCP tool {name}");
            }
        }
    }
    Ok(catalog)
}

fn describe_endpoint(
    route: &Operation,
    legacy: Option<&'static str>,
    calculation: Option<&'static str>,
    Arguments { path, query, body }: &Arguments,
) -> Result<Endpoint> {
    let module = route
        .module
        .rsplit("::")
        .next()
        .context("missing route module")?;
    let name = legacy
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{module}_{}", route.handler));
    let description = match (legacy, calculation) {
        (Some("get_transaction"), _) => "Read CKB transaction details by hash.".into(),
        (Some("get_cell"), _) => {
            "Read a live or spent CKB Cell by transaction hash and output index.".into()
        }
        (Some("get_sync_status"), _) => {
            "Read CKBadger's latest indexed block and sync status.".into()
        }
        (_, Some(description)) => description.to_owned(),
        _ => format!(
            "{} ({} /api/v1{}).",
            route.handler.replace('_', " "),
            route.method.to_ascii_uppercase(),
            route.path
        ),
    };
    let method = match route.method {
        "get" => reqwest::Method::GET,
        "post" => reqwest::Method::POST,
        _ => bail!("unsupported MCP method for {}", route.path),
    };
    let mut properties = Map::from_iter([(
        "network".into(),
        json!({
            "type": "string", "enum": ["mainnet", "testnet"]
        }),
    )]);
    let mut required = vec!["network".to_string()];
    let params = route
        .path
        .split('/')
        .filter_map(path_parameter)
        .collect::<Vec<_>>();
    if !params.is_empty() {
        let path = path
            .as_ref()
            .context("missing typed path extractor for MCP operation")?;
        let schemas = if params.len() == 1 {
            vec![path.clone()]
        } else {
            path["prefixItems"]
                .as_array()
                .cloned()
                .with_context(|| format!("expected tuple path extractor for {}", route.path))?
        };
        if schemas.len() != params.len() {
            bail!(
                "path parameter count does not match extractor for {}",
                route.path
            );
        }
        for (param, mut schema) in params.into_iter().zip(schemas) {
            let param = argument_name(legacy, param);
            if legacy.is_some() && param == "tx_hash" {
                schema["pattern"] = json!("^0x[0-9a-fA-F]{64}$");
            }
            if legacy == Some("get_cell") && param == "output_index" {
                schema = json!({"type":"integer","minimum":0,"maximum":MAX_OUTPUT_INDEX});
            }
            required.push(param.into());
            if properties.insert(param.into(), schema).is_some() {
                bail!("duplicate argument {param} in {}", route.path);
            }
        }
    }
    if let Some(query) = query {
        if query["required"]
            .as_array()
            .is_some_and(|fields| !fields.is_empty())
        {
            required.push("query".into());
        }
        properties.insert("query".into(), query.clone());
    }
    let expects_body = body.is_some();
    if let Some(body) = body {
        required.push("body".into());
        properties.insert("body".into(), body.clone());
    }
    let schema = Map::from_iter([
        ("type".into(), json!("object")),
        ("properties".into(), json!(properties)),
        ("required".into(), json!(required)),
        ("additionalProperties".into(), json!(legacy.is_some())),
    ]);
    let read_only = calculation.is_none();
    let tool =
        Tool::new(name.clone(), description, schema).with_annotations(ToolAnnotations::from_raw(
            None,
            Some(read_only),
            Some(false),
            Some(read_only),
            Some(true),
        ));
    Ok(Endpoint {
        tool,
        path: route.path,
        method,
        expects_body,
        response_limit: if matches!(route.policy, Exposure::LargeRead(_)) {
            LARGE_RESPONSE_BYTES
        } else {
            MAX_RESPONSE_BYTES
        },
        request_timeout: if read_only {
            DEFAULT_REQUEST_TIMEOUT
        } else {
            CALCULATION_REQUEST_TIMEOUT
        },
        legacy,
    })
}

fn path_parameter(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
}

fn argument_name<'a>(legacy: Option<&str>, path_name: &'a str) -> &'a str {
    if legacy == Some("get_transaction") && path_name == "hash" {
        "tx_hash"
    } else {
        path_name
    }
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

impl Endpoint {
    fn url(&self, mut base: Url, arguments: &Map<String, Value>) -> Result<Url, ErrorData> {
        let properties = self
            .tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("tools always have an object schema");
        for key in arguments.keys() {
            if self.legacy.is_none() && !properties.contains_key(key) {
                return Err(invalid(format!("unknown argument: {key}")));
            }
        }
        {
            let mut segments = base
                .path_segments_mut()
                .expect("HTTP is a hierarchical URL");
            segments.pop_if_empty();
            for segment in self.path.trim_start_matches('/').split('/') {
                match path_parameter(segment) {
                    None => {
                        segments.push(segment);
                    }
                    Some(param) => {
                        let name = argument_name(self.legacy, param);
                        let value = arguments
                            .get(name)
                            .ok_or_else(|| invalid(format!("missing {name}")))?;
                        let value = if self.legacy.is_some() && name == "tx_hash" {
                            normalize_hash(
                                value
                                    .as_str()
                                    .ok_or_else(|| invalid("tx_hash must be a string"))?,
                            )?
                        } else if self.legacy == Some("get_cell") && name == "output_index" {
                            value
                                .as_u64()
                                .filter(|n| *n <= u64::from(MAX_OUTPUT_INDEX))
                                .ok_or_else(|| invalid("output_index must be 0–32767"))?
                                .to_string()
                        } else {
                            scalar(value)
                                .filter(|v| !matches!(v.as_str(), "" | "." | ".."))
                                .ok_or_else(|| invalid(format!("invalid path argument: {name}")))?
                        };
                        segments.push(&value);
                    }
                }
            }
        }
        let query = arguments
            .get("query")
            .filter(|_| properties.contains_key("query"))
            .map(|query| {
                query
                    .as_object()
                    .ok_or_else(|| invalid("query must be an object"))
            })
            .transpose()?;
        if let Some(required) = self
            .tool
            .input_schema
            .get("properties")
            .and_then(|p| p["query"]["required"].as_array())
        {
            let fields = query.ok_or_else(|| invalid("missing query"))?;
            for field in required.iter().filter_map(Value::as_str) {
                if fields.get(field).is_none_or(Value::is_null) {
                    return Err(invalid(format!("missing query.{field}")));
                }
            }
        }
        if let Some(fields) = query {
            for (key, val) in fields {
                if val.is_null() {
                    continue;
                }
                let val =
                    scalar(val).ok_or_else(|| invalid(format!("invalid query argument: {key}")))?;
                base.query_pairs_mut().append_pair(key, &val);
            }
        }
        Ok(base)
    }

    fn body<'a>(&self, arguments: &'a Map<String, Value>) -> Result<Option<&'a Value>, ErrorData> {
        if self.expects_body {
            let body = arguments
                .get("body")
                .filter(|v| v.is_object())
                .ok_or_else(|| invalid("body must be an object"))?;
            Ok(Some(body))
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone)]
struct Explorer {
    endpoints: Arc<BTreeMap<String, Endpoint>>,
    client: Client,
    origins: Arc<HashMap<&'static str, Url>>,
    version: String,
}

impl ServerHandler for Explorer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ckbadger", self.version.clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.endpoints
            .get(name)
            .map(|endpoint| endpoint.tool.clone())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            self.endpoints
                .values()
                .map(|endpoint| endpoint.tool.clone())
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let endpoint = self
            .endpoints
            .get(request.name.as_ref())
            .ok_or_else(|| invalid("unknown tool"))?;
        let args = request.arguments.unwrap_or_default();
        let network = args
            .get("network")
            .and_then(Value::as_str)
            .filter(|name| matches!(*name, "mainnet" | "testnet"))
            .ok_or_else(|| invalid("network must be mainnet or testnet"))?;
        let base = self
            .origins
            .get(network)
            .ok_or_else(|| invalid("network is not configured"))?;
        let url = endpoint.url(base.clone(), &args)?;
        let body = endpoint.body(&args)?;
        let parts = context
            .extensions
            .get::<Parts>()
            .ok_or_else(|| ErrorData::internal_error("MCP request context unavailable", None))?;
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        let client_ip = ckbadger_api::utils::resolve_client_ip(
            peer.map(|address| address.0.ip()),
            &parts.headers,
        )
        .ok_or_else(|| ErrorData::internal_error("MCP client address unavailable", None))?;
        let response = read_json(&self.client, endpoint, url, body, client_ip).await;
        let response = match response {
            Ok(data) if endpoint.legacy != Some("get_sync_status") => Ok(data),
            Ok(data) if data["latestBlock"].is_u64() && data["syncStatus"].is_object() => {
                Ok(json!({ "latestBlock": data["latestBlock"], "syncStatus": data["syncStatus"] }))
            }
            Ok(_) => Err("CKBadger did not return a valid sync status".to_string()),
            Err(error) => Err(error),
        };
        Ok(match response {
            Ok(data) if data.is_object() => CallToolResult::structured(data),
            Ok(data) => CallToolResult::structured(json!({"data": data})),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        }
        .into())
    }
}

fn normalize_hash(hash: &str) -> Result<String, ErrorData> {
    if hash.len() != 66
        || !hash.starts_with("0x")
        || !hash.as_bytes()[2..].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(ErrorData::invalid_params(
            "tx_hash must be a 0x-prefixed 32-byte hexadecimal hash",
            None,
        ));
    }
    Ok(hash.to_ascii_lowercase())
}

fn transport_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "CKBadger API request timed out"
    } else {
        "CKBadger API request failed"
    }
    .to_string()
}

async fn read_json(
    client: &Client,
    endpoint: &Endpoint,
    url: Url,
    body: Option<&Value>,
    client_ip: IpAddr,
) -> Result<Value, String> {
    let client_ip = client_ip.to_string();
    let request = client
        .request(endpoint.method.clone(), url)
        .timeout(endpoint.request_timeout)
        .header(header::ACCEPT, "application/json")
        .header("x-forwarded-for", &client_ip)
        .header("x-real-ip", &client_ip);
    let request = if let Some(body) = body {
        request.json(body)
    } else {
        request
    };
    let response = request.send().await.map_err(transport_error)?;
    let status = response.status();
    if !status.is_success() {
        let mut message = format!("CKBadger API returned HTTP {}", status.as_u16());
        if endpoint.legacy.is_none() && status == reqwest::StatusCode::BAD_REQUEST {
            if let Ok(body) = bounded_json(response, MAX_ERROR_BYTES).await {
                if body["error"] == "bad_request" {
                    if let Some(detail) = body["message"].as_str().filter(|s| s.len() <= 512) {
                        message.push_str(": ");
                        message.push_str(detail);
                    }
                }
            }
        }
        return Err(message);
    }
    bounded_json(response, endpoint.response_limit).await
}

async fn bounded_json(mut response: reqwest::Response, limit: usize) -> Result<Value, String> {
    let oversize = || format!("CKBadger API response exceeds {limit} bytes");
    if response.content_length().unwrap_or(0) > limit as u64 {
        return Err(oversize());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(oversize());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Value>(&body)
        .map_err(|_| "CKBadger API did not return valid JSON".into())
}

pub fn router<'a>(
    targets: impl IntoIterator<Item = (&'a str, &'a str, u16)>,
    version: &str,
) -> Result<Router> {
    let mut origins = HashMap::new();
    for (network, host, port) in targets {
        let name = ckbadger_config::canonical_network_name(network)?;
        let mut url = Url::parse("http://localhost/api/v1/")?;
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) if ip.is_unspecified() => url.set_host(Some("127.0.0.1"))?,
            Ok(IpAddr::V6(ip)) if ip.is_unspecified() => url.set_host(Some("[::1]"))?,
            Ok(ip) => url
                .set_ip_host(ip)
                .map_err(|_| anyhow::anyhow!("invalid CKBadger API IP"))?,
            Err(_) => url
                .set_host(Some(host))
                .context("invalid CKBadger API host")?,
        }
        url.set_port(Some(port))
            .map_err(|_| anyhow::anyhow!("invalid CKBadger API port"))?;
        if origins.insert(name, url).is_some() {
            bail!("duplicate network {name} in CKBadger MCP");
        }
    }
    let adapter = Explorer {
        endpoints: Arc::new(catalog()?),
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
        origins: Arc::new(origins),
        version: version.to_string(),
    };
    let service: StreamableHttpService<_, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(adapter.clone()),
        Default::default(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(16 * 1024)
            // Match public REST ingress (including aliases); the SDK still parses
            // the authority, and we neither route by it nor allow browser origins.
            .disable_allowed_hosts()
            .enforce_origin_validation(),
    );
    Ok(Router::new().route_service("/mcp", service))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Path,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json,
    };
    use ckbadger_api::entry::{build_frontend_router, FrontendNetwork, FrontendServiceConfig};
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    async fn spawn(app: Router) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        (port, task)
    }

    #[tokio::test]
    async fn http_tools_use_the_selected_networks_and_validate_inputs() {
        let (mainnet, main_task) = spawn(Router::new().route(
            "/api/v1/cells/{hash}/{index}",
            get(|Path((hash, index)): Path<(String, u16)>| async move {
                if index != 0 {
                    return (StatusCode::NOT_FOUND, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"txHash": hash, "outputIndex": index})),
                )
            }),
        ))
        .await;
        let (testnet, test_task) = spawn(Router::new()
            .route("/api/v1/transactions/{hash}/detail", get(|Path(hash): Path<String>, headers: HeaderMap| async move {
                Json(json!({"hash": hash, "clientIp": headers["x-forwarded-for"].to_str().unwrap()}))
            }))
            .route("/api/v1/blocks", get(|axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| async move {
                Json(json!([query]))
            }))
            .route("/api/v1/search", get(|axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| async move {
                match query.get("q").map(String::as_str) {
                    Some("invalid") => (StatusCode::BAD_REQUEST, Json(json!({"error":"bad_request","message":"Search term is invalid"}))),
                    Some("large") => (StatusCode::OK, Json(json!({"data":"x".repeat(MAX_RESPONSE_BYTES)}))),
                    _ => (StatusCode::OK, Json(json!(query))),
                }
            }))
            .route("/api/v1/charts/most-utilized-scripts", get(|| async {
                Json(json!({"data": "x".repeat(MAX_RESPONSE_BYTES)}))
            }))
            .route("/api/v1/transactions/{hash}/cell-deps", get(|Path(hash): Path<String>| async move {
                Json(json!({"hash": hash}))
            }))
            .route("/api/v1/transactions/{hash}/calculate-cycles", post(|Path(hash): Path<String>| async move {
                tokio::time::sleep(CYCLES_RESULT_WAIT_TIMEOUT).await;
                Json(json!({"hash": hash, "status": "calculating", "cycles": null, "error": null}))
            }))
            .route("/api/v1/transactions/{hash}/cycles", get(|Path(hash): Path<String>| async move {
                Json(json!({"hash": hash, "status": "done", "cycles": 123}))
            }))
            .route("/api/v1/blocks/{id}/fee-stats", get(|Path(id): Path<String>| async move {
                Json(json!({"block": id, "totalCycles": 456}))
            }))
            .route("/api/v1/scripts/lookup", post(|Json(body): Json<Value>| async move {
                Json(body)
            }))
            .route("/api/v1/statistics/network", get(|| async {
                Json(json!({"latestBlock": 123, "syncStatus": {"isSyncing": true}, "unused": true}))
            }))
        ).await;
        let frontend = tempfile::tempdir().unwrap();
        std::fs::write(frontend.path().join("index.html"), "<title>fixture</title>").unwrap();
        let config = FrontendServiceConfig {
            host: "127.0.0.1".into(),
            port: 0,
            public_origin: Some("https://explorer.example.com".into()),
            api_port: mainnet,
            ckb_network: "mainnet".into(),
            ckb_rpc_url: String::new(),
            build_version: "test-version".into(),
            frontend_dir: Some(frontend.path().to_path_buf()),
            default_network: "mainnet".into(),
            networks: [("mainnet", mainnet), ("testnet", testnet)]
                .into_iter()
                .map(|(name, port)| FrontendNetwork {
                    name: name.into(),
                    api_host: if name == "mainnet" {
                        "0.0.0.0"
                    } else {
                        "127.0.0.1"
                    }
                    .into(),
                    api_port: port,
                    ckb_rpc_url: String::new(),
                })
                .collect(),
        };
        let router = build_frontend_router(config.clone())
            .unwrap()
            .merge(crate::frontend_mcp_routes(&config).unwrap());
        let (port, mcp_task) = spawn(router).await;
        let client = Client::builder()
            .no_proxy()
            .timeout(CALCULATION_REQUEST_TIMEOUT + Duration::from_secs(3))
            .build()
            .unwrap();
        let rest: Value = client
            .get(format!(
                "http://127.0.0.1:{port}/api/testnet/v1/statistics/network"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rest["latestBlock"], 123);
        let url = format!("http://127.0.0.1:{port}/mcp");
        let req = || {
            client
                .post(&url)
                .header(header::HOST, "explorer.example.com")
                .header(header::ACCEPT, "application/json, text/event-stream")
        };
        let response = req()
            .header(header::ORIGIN, "https://example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let init: Value = req().json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }})).send().await.unwrap().json().await.unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "ckbadger");
        let version = init["result"]["protocolVersion"].as_str().unwrap();
        let list: Value = req()
            .header("MCP-Protocol-Version", version)
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            routes::operations()
                .iter()
                .map(|route| match route.policy {
                    Exposure::RestOnly(_) => 0,
                    Exposure::LegacyProjection(..) => 2,
                    _ => 1,
                })
                .sum::<usize>()
        );
        let calculations = [
            "transactions_trigger_cycles_calculation",
            "transactions_get_cycles_status",
            "blocks_get_block_fee_stats",
        ];
        for item in tools {
            let is_calculation = calculations.contains(&item["name"].as_str().unwrap());
            assert_eq!(item["annotations"]["readOnlyHint"], !is_calculation);
            if is_calculation {
                assert_eq!(item["annotations"]["destructiveHint"], false);
                assert!(item["description"].as_str().unwrap().contains("enqueue"));
            }
        }

        let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name);
        assert_eq!(
            tool("blocks_list_blocks").unwrap()["inputSchema"]["properties"]["query"]["properties"]
                ["limit"]["type"],
            "integer"
        );
        assert!(tool("transactions_get_cell_deps").is_some());
        assert!(tool("scripts_lookup_scripts").is_some());
        assert!(tool("verify_export_entity_statistics").is_some());
        for name in calculations {
            assert!(tool(name).is_some(), "{name}");
        }
        for excluded in ["spore_serve_media", "spore_render_spore_svg"] {
            assert!(tool(excluded).is_none());
        }

        let call = |name: &str, args: Value| {
            let request = req().header("X-Forwarded-For", "203.0.113.7").header("MCP-Protocol-Version", version).json(&json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":args}
            }));
            async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
        };
        let hash = format!("0x{}", "ab".repeat(32));
        let tx = call(
            "get_transaction",
            json!({"network": "testnet", "tx_hash": hash, "query": "ignored-legacy-extra"}),
        )
        .await;
        assert_eq!(tx["result"]["structuredContent"]["hash"], hash);
        assert_eq!(tx["result"]["structuredContent"]["clientIp"], "203.0.113.7");
        let args = |index| json!({"network": "mainnet", "tx_hash": hash, "output_index": index});
        let cell = call("get_cell", args(0)).await;
        assert_eq!(cell["result"]["structuredContent"]["txHash"], hash);
        let status = call("get_sync_status", json!({"network":"testnet"})).await;
        assert_eq!(
            status["result"]["structuredContent"],
            json!({"latestBlock": 123, "syncStatus": {"isSyncing": true}})
        );
        let network_stats =
            call("statistics_get_network_stats", json!({"network":"testnet"})).await;
        assert_eq!(
            network_stats["result"]["structuredContent"],
            json!({"latestBlock": 123, "syncStatus": {"isSyncing": true}, "unused": true})
        );
        let page = call(
            "blocks_list_blocks",
            json!({"network":"testnet","query":{"limit":7,"cursor":"a&b=c"}}),
        )
        .await;
        assert_eq!(
            page["result"]["structuredContent"]["data"][0],
            json!({"limit":"7","cursor":"a&b=c"}),
            "{page}"
        );
        for (arguments, error) in [
            (json!({"network": "testnet"}), "missing query"),
            (
                json!({"network": "testnet", "query": {}}),
                "missing query.q",
            ),
        ] {
            let rejected = call("search_search", arguments).await;
            assert_eq!(rejected["error"]["code"], -32602);
            assert_eq!(rejected["error"]["message"], error);
        }
        let searched = call(
            "search_search",
            json!({"network": "testnet", "query": {"q": "A&B"}}),
        )
        .await;
        assert_eq!(searched["result"]["structuredContent"]["q"], "A&B");
        let rejected = call(
            "search_search",
            json!({"network":"testnet","query":{"q":"invalid"}}),
        )
        .await;
        assert_eq!(
            rejected["result"]["content"][0]["text"],
            "CKBadger API returned HTTP 400: Search term is invalid"
        );
        let large = call(
            "search_search",
            json!({"network":"testnet","query":{"q":"large"}}),
        )
        .await;
        assert_eq!(large["result"]["isError"], true);
        let chart = call(
            "statistics_get_most_utilized_scripts_chart",
            json!({"network":"testnet"}),
        )
        .await;
        assert_eq!(
            chart["result"]["structuredContent"]["data"]
                .as_str()
                .unwrap()
                .len(),
            MAX_RESPONSE_BYTES
        );
        let deps = call(
            "transactions_get_cell_deps",
            json!({"network":"testnet","hash":hash}),
        )
        .await;
        assert_eq!(deps["result"]["structuredContent"]["hash"], hash);
        let post = call(
            "scripts_lookup_scripts",
            json!({"network":"testnet","body":{"codeHashes":[hash]}}),
        )
        .await;
        assert_eq!(
            post["result"]["structuredContent"]["codeHashes"],
            json!([hash])
        );
        assert_eq!(
            call(
                "transactions_get_cell_deps",
                json!({"network":"testnet","hash":".."})
            )
            .await["error"]["code"],
            -32602
        );
        let tx_args = json!({"network":"testnet","hash":hash});
        let queued = call("transactions_trigger_cycles_calculation", tx_args.clone()).await;
        assert_eq!(
            queued["result"]["structuredContent"],
            json!({"hash": hash, "status": "calculating", "cycles": null, "error": null}),
            "{queued}"
        );
        let cycles = call("transactions_get_cycles_status", tx_args).await;
        assert_eq!(cycles["result"]["structuredContent"]["cycles"], 123);
        let fees = call(
            "blocks_get_block_fee_stats",
            json!({"network":"testnet","id":"42"}),
        )
        .await;
        assert_eq!(
            fees["result"]["structuredContent"],
            json!({"block": "42", "totalCycles": 456})
        );

        let rejected = call("get_cell", args(32768)).await;
        assert_eq!(rejected["error"]["code"], -32602);
        let missing = call("get_cell", args(1)).await;
        assert_eq!(missing["result"]["isError"], true);
        assert_eq!(
            missing["result"]["content"][0]["text"],
            "CKBadger API returned HTTP 404"
        );
        for task in [main_task, test_task, mcp_task] {
            task.abort();
        }
    }
}
