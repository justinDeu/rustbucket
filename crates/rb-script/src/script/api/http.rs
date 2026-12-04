//! `rb.http` (`lua-api.md` 2.3): web requests, for plugins that declared
//! `net`.
//!
//! One HTTP client serves the whole daemon's scripts. It never follows a
//! redirect by itself: the call follows them (at most five) so that the host
//! of every hop is checked against the plugin's `net` list before the request
//! goes out. A request has a wall-clock limit for the whole exchange and a
//! limit on the size of the body.

use super::access::{NetPolicy, net_policy};
use super::authority::Caller;
use super::context::ContextCell;
use super::fail;
use mlua::{IntoLua, Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode, Url};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The client every `rb.http` call uses.
fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                // Each VM has a runtime of its own, and a pooled connection
                // lives on the runtime that opened it: one that outlived its
                // VM would fail the next request that picked it.
                .pool_max_idle_per_host(0)
                .user_agent(concat!("rustbucket/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| format!("could not start the HTTP client: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// A request as the spec table described it.
struct Request {
    url: Url,
    method: Method,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
    max_bytes: usize,
    follow: bool,
}

fn text(what: &str, key: &str, value: &Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_string()),
        _ => Err(fail(what, format!("{key} must be a string"))),
    }
}

fn string_map(what: &str, key: &str, value: &Value) -> mlua::Result<Vec<(String, String)>> {
    let Value::Table(table) = value else {
        return Err(fail(what, format!("{key} must be a table of strings")));
    };
    let mut pairs = Vec::new();
    for pair in table.pairs::<String, Value>() {
        let (name, value) = pair?;
        pairs.push((name.clone(), text(what, &format!("{key}.{name}"), &value)?));
    }
    pairs.sort();
    Ok(pairs)
}

fn parse(what: &str, table: &Table) -> mlua::Result<Request> {
    let mut url: Option<String> = None;
    let mut method = Method::GET;
    let mut headers = Vec::new();
    let mut query = Vec::new();
    let mut body: Option<Vec<u8>> = None;
    let mut json: Option<serde_json::Value> = None;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut max_bytes = DEFAULT_MAX_BYTES;
    let mut follow = true;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(fail(what, "the spec has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        match key.as_str() {
            "url" => url = Some(text(what, &key, &value)?),
            "method" => {
                method =
                    Method::from_bytes(text(what, &key, &value)?.to_ascii_uppercase().as_bytes())
                        .map_err(|_| fail(what, "method is not a valid HTTP method"))?;
            }
            "headers" => headers = string_map(what, &key, &value)?,
            "query" => query = string_map(what, &key, &value)?,
            "body" => match &value {
                Value::String(data) => body = Some(data.as_bytes().to_vec()),
                _ => return Err(fail(what, "body must be a string")),
            },
            "json" => {
                json = Some(
                    rb_lua::json::from_lua(&value).map_err(|e| fail(what, format!("json: {e}")))?,
                );
            }
            "timeout_ms" => match value {
                Value::Integer(n) if n >= 1 => timeout = Duration::from_millis(n as u64),
                _ => return Err(fail(what, "timeout_ms must be a positive integer")),
            },
            "max_bytes" => match value {
                Value::Integer(n) if n >= 0 => max_bytes = n as usize,
                _ => return Err(fail(what, "max_bytes must be a non-negative integer")),
            },
            "follow_redirects" => match value {
                Value::Boolean(flag) => follow = flag,
                _ => return Err(fail(what, "follow_redirects must be a boolean")),
            },
            other => {
                return Err(fail(
                    what,
                    format!(
                        "unknown key {other:?} (known: url, method, headers, query, body, json, \
                         timeout_ms, max_bytes, follow_redirects)"
                    ),
                ));
            }
        }
    }
    let url = url.ok_or_else(|| fail(what, "url is required"))?;
    let mut url = Url::parse(&url).map_err(|e| fail(what, format!("url: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(fail(what, "url must be http or https"));
    }
    if url.host_str().is_none() {
        return Err(fail(what, "url has no host"));
    }
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (name, value) in &query {
            pairs.append_pair(name, value);
        }
    }
    if let Some(json) = json {
        if body.is_some() {
            return Err(fail(what, "give body or json, not both"));
        }
        body = Some(serde_json::to_vec(&json).map_err(|e| fail(what, e))?);
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("content-type".to_string(), "application/json".to_string()));
        }
    }
    Ok(Request {
        url,
        method,
        headers,
        body,
        timeout,
        max_bytes,
        follow,
    })
}

/// What a request came back with.
struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    url: String,
}

impl IntoLua for Response {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("status", self.status)?;
        let headers = lua.create_table()?;
        for (name, value) in &self.headers {
            headers.set(name.as_str(), value.as_str())?;
        }
        table.set("headers", headers)?;
        table.set("url", self.url)?;
        let body = self.body;
        table.set("body", lua.create_string(&body)?)?;
        table.set(
            "json",
            lua.create_function(move |lua, ()| {
                let value: serde_json::Value = serde_json::from_slice(&body)
                    .map_err(|e| fail("http", format!("the body is not JSON: {e}")))?;
                rb_lua::json::to_lua(lua, &value)
            })?,
        )?;
        Ok(Value::Table(table))
    }
}

fn describe(error: &reqwest::Error) -> String {
    use std::error::Error;
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Send `request`, following redirects by hand.
async fn exchange(mut request: Request, policy: NetPolicy) -> Result<Response, String> {
    let client = client()?;
    let mut hops = 0;
    loop {
        let mut builder = client.request(request.method.clone(), request.url.clone());
        let mut map = HeaderMap::new();
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("http: {name:?} is not a header name"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| format!("http: the value of {name} is not a valid header value"))?;
            map.append(name, value);
        }
        builder = builder.headers(map);
        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }
        let mut response = builder
            .send()
            .await
            .map_err(|e| format!("http: {}", describe(&e)))?;
        let status = response.status();
        if request.follow
            && status.is_redirection()
            && let Some(location) = response.headers().get("location")
        {
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(format!("http: more than {MAX_REDIRECTS} redirects"));
            }
            let location = location
                .to_str()
                .map_err(|_| "http: a redirect's Location is not text".to_string())?;
            let next = request
                .url
                .join(location)
                .map_err(|e| format!("http: a redirect's Location is not a URL: {e}"))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(format!(
                    "http: a redirect to {} is not http or https",
                    next.scheme()
                ));
            }
            let host = next.host_str().unwrap_or_default().to_string();
            policy
                .check(&host)
                .map_err(|e| format!("http: redirect refused: {e}"))?;
            if next.host_str() != request.url.host_str() {
                request.headers.retain(|(name, _)| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "authorization" | "cookie"
                    )
                });
            }
            // A redirect after a POST becomes a GET, as browsers do. The
            // 307 and 308 keep the method and the body.
            if !matches!(
                status,
                StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
            ) && request.method != Method::HEAD
            {
                request.method = Method::GET;
                request.body = None;
                request
                    .headers
                    .retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
            }
            request.url = next;
            continue;
        }
        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in response.headers() {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
            headers
                .entry(name.as_str().to_ascii_lowercase())
                .and_modify(|held| {
                    held.push_str(", ");
                    held.push_str(&value);
                })
                .or_insert(value);
        }
        let url = response.url().to_string();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("http: {}", describe(&e)))?
        {
            if body.len() + chunk.len() > request.max_bytes {
                return Err(format!(
                    "http: the response is over max_bytes ({})",
                    request.max_bytes
                ));
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(Response {
            status: status.as_u16(),
            headers,
            body,
            url,
        });
    }
}

fn start(
    lua: &Lua,
    context: &ContextCell,
    what: &'static str,
    request: Request,
) -> mlua::Result<impl std::future::Future<Output = Result<Response, String>> + Send + use<>> {
    let lease = super::admit_effect(lua, what)?;
    let caller = Caller::now(lua);
    let policy = net_policy(lua, &caller, &context.get(), what)?;
    let host = request.url.host_str().unwrap_or_default().to_string();
    policy.check(&host).map_err(|e| fail(what, e))?;
    let timeout = request.timeout;
    Ok(async move {
        let _lease = lease;
        match tokio::time::timeout(timeout, exchange(request, policy)).await {
            Ok(result) => result,
            Err(_) => Err(format!("http: timed out after {} ms", timeout.as_millis())),
        }
    })
}

pub fn install(lua: &Lua, context: ContextCell) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "http")?;
    let spec = "{ url: string, method: string?, headers: table<string, string>?, query: table<string, string>?, body: string?, json: json?, timeout_ms: integer?, max_bytes: integer?, follow_redirects: boolean? }";
    let opts = "{ headers: table<string, string>?, query: table<string, string>?, body: string?, json: json?, timeout_ms: integer?, max_bytes: integer?, follow_redirects: boolean? }";
    let returns = "{ status: integer, headers: table<string, string>, body: string, url: string, json: fun(): json }";

    let ctx = context.clone();
    let request =
        rb_lua::actor::waiting_function(lua, "rb.http.request", move |lua, table: Table| {
            let what = "rb.http.request";
            let request = parse(what, &table)?;
            start(lua, &ctx, what, request)
        })?;
    ns.set("request", request)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.http.request",
            &format!("fun(spec: {spec}): {returns}"),
            "Send a request and wait for the response. A 4xx or 5xx status is a result. A DNS, TLS, timeout or size failure raises `http: <reason>`. The host of the URL and of every redirect (at most five, followed here) must be in the plugin's `net` list. Header names come back lowercased. `timeout_ms` (30000) covers the whole exchange, `max_bytes` (8 MiB) the body. Needs the `net` capability.",
        )
        .capability("net")
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )?;

    let get = rb_lua::actor::waiting_function(
        lua,
        "rb.http.get",
        move |lua, (url, opts): (String, Option<Table>)| {
            let what = "rb.http.get";
            let table = lua.create_table()?;
            if let Some(opts) = opts {
                for pair in opts.pairs::<Value, Value>() {
                    let (key, value) = pair?;
                    if matches!(&key, Value::String(k) if matches!(&*k.to_str()?, "url" | "method"))
                    {
                        return Err(fail(
                            what,
                            "url is the first argument and the method is GET",
                        ));
                    }
                    table.set(key, value)?;
                }
            }
            table.set("url", url)?;
            let request = parse(what, &table)?;
            start(lua, &context, what, request)
        },
    )?;
    ns.set("get", get)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.http.get",
            &format!("fun(url: string, opts: {opts}?): {returns}"),
            "`rb.http.request` with the method GET. `opts` takes the other fields of the spec.",
        )
        .capability("net")
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}
