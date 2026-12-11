//! PyroxService：按拓扑快照分发请求的 Tower Service。
//!
//! 外层的 `axum::Router` 通过 `fallback_service` 挂载它；热更新时用 `replace` 原子替换快照，
//! 进行中的请求继续持有旧快照直至结束。

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::body::Body;
use hyper::http::{header, HeaderValue, Request, Response, StatusCode};
use tracing::Instrument;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::topology::{PassHost, RemoteCluster, RouteMatch, Topology, Upstream};

type HttpClient = Client<HttpConnector, Body>;

pub struct PyroxService {
    topology: ArcSwap<Topology>,
    /// 全局共享的上游连接池。
    client: HttpClient,
}

impl PyroxService {
    pub fn new(topology: Topology) -> Self {
        let client: HttpClient = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .build(HttpConnector::new());
        PyroxService {
            topology: ArcSwap::from_pointee(topology),
            client,
        }
    }

    /// 原子替换拓扑快照。
    pub fn replace(&self, topology: Topology) {
        self.topology.store(Arc::new(topology));
    }

    /// 处理一个请求。失败路径全部映射为 HTTP 状态码，不向上返回错误。
    /// 处理一个请求。失败路径全部映射为 HTTP 状态码，不向上返回错误。
    pub async fn handle(&self, req: Request<Body>) -> Response<Body> {
        // 链路追踪：延续入站请求携带的 trace，否则开启一条新的 trace。
        let parent = crate::telemetry::extract(req.headers());
        let span = tracing::info_span!(
            "pyrox.route",
            otel.kind = "server",
            http.request.method = %req.method(),
            url.path = %req.uri().path(),
            otel.name = "pyrox.route"
        );
        // span 尚未进入，设置父级一定成功。
        let _ = tracing_opentelemetry::OpenTelemetrySpanExt::set_parent(&span, parent);
        let _guard = span.enter();
        let topo = self.topology.load();
        let (path, query) = split_uri(req.uri());
        let (route, m, path_params) = topo.match_route(&path, req.method());
        let route = match (route, m) {
            (Some(r), RouteMatch::Yes) => r,
            (_, RouteMatch::MethodNotAllowed) => return plain(StatusCode::METHOD_NOT_ALLOWED, "error=method_not_allowed"),
            _ => return plain(StatusCode::NOT_FOUND, "error=no_route_matched"),
        };
        tracing::info!(route = %route.id, "路由已匹配");
        let Some(target) = route.service.pick() else {
            return plain(StatusCode::SERVICE_UNAVAILABLE, "service has no available target");
        };
        let fut = async {
            match &*target.upstream {
                Upstream::Remote(cluster) => self.forward(req, cluster, &path, &query).await,
                Upstream::Local(handler) => self.call_local(handler, req, &path, &query, path_params).await,
            }
        };
        // 异步部分用 instrument 绑定到路由 span，子 span 由此挂在它下面。
        fut.instrument(span.clone()).await
    }

    /// 转发到远程节点。连接失败时把该节点标记为不可用，并尝试下一个优先级组。
    async fn forward(
        &self,
        req: Request<Body>,
        cluster: &RemoteCluster,
        path: &str,
        query: &str,
    ) -> Response<Body> {
        let span = tracing::info_span!(
            "pyrox.upstream.remote",
            otel.kind = "client",
            otel.name = "pyrox.upstream.remote"
        );
        async move {
            self.forward_inner(req, cluster, path, query).await
        }
        .instrument(span)
        .await
    }

    async fn forward_inner(
        &self,
        req: Request<Body>,
        cluster: &RemoteCluster,
        path: &str,
        query: &str,
    ) -> Response<Body> {
        let (parts, body) = req.into_parts();
        // 请求体是只能消费一次的流；为了在节点失败时能够重试，先把它缓冲起来。
        let bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
            Ok(b) => b,
            Err(e) => return plain(StatusCode::BAD_REQUEST, &e.to_string()),
        };
        let mut tried: Vec<String> = Vec::new();
        loop {
            let Some(node) = cluster.pick(&tried) else { break };
            let upstream_req = match build_upstream_request(&parts, Body::from(bytes.clone()), path, query, node.addr.as_str(), cluster) {
                Ok(r) => r,
                Err(e) => return plain(StatusCode::BAD_GATEWAY, &e),
            };
            let timeout = Duration::from_secs(cluster.timeout_secs.max(1));
            match tokio::time::timeout(timeout, self.client.request(upstream_req)).await {
                Ok(Ok(resp)) => return to_axum_response(resp),
                Ok(Err(e)) => eprintln!("[forward] 节点 {} 失败: {e}", node.addr),
                Err(_) => eprintln!("[forward] 节点 {} 超时（{}s）", node.addr, cluster.timeout_secs),
            }
            tried.push(node.addr.clone());
        }
        plain(StatusCode::BAD_GATEWAY, "all upstream nodes failed")
    }

    /// 调用同进程的 Python handler。
    async fn call_local(
        &self,
        local: &crate::topology::LocalHandler,
        req: Request<Body>,
        path: &str,
        query: &str,
        path_params: HashMap<String, String>,
    ) -> Response<Body> {
        let span = tracing::info_span!(
            "pyrox.upstream.local",
            otel.kind = "client",
            otel.name = "pyrox.upstream.local"
        );
        self.call_local_inner(local, req, path, query, path_params).instrument(span).await
    }

    async fn call_local_inner(
        &self,
        local: &crate::topology::LocalHandler,
        req: Request<Body>,
        path: &str,
        query: &str,
        path_params: HashMap<String, String>,
    ) -> Response<Body> {
        let (parts, body) = req.into_parts();
        let traceparent = crate::telemetry::current_traceparent();
        tracing::info!(traceparent = ?traceparent, "调用 Python handler");
        // handler 的第一个参数命名为 req 时传入 Request 代理对象（请求体按需读取）；
        // 其他命名（如 ctx）传入字典并提前读取请求体，保持对已有代码的兼容。
        let wants_request = Python::attach(|py| -> PyResult<bool> {
            local.handler.param_is_request(py)
        })
        .unwrap_or(false);
        let args: Py<PyAny> = if wants_request {
            let r = Python::attach(|py| -> PyResult<Py<PyAny>> {
                let request = Py::new(py, crate::request::Request::new(py, &parts, path, path_params.clone(), body)?)?;
                let list = PyList::new(py, vec![request.into_any()])?;
                Ok(list.unbind().into_any())
            });
            match r {
                Ok(a) => a,
                Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        } else {
            let bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
                Ok(b) => b,
                Err(e) => return plain(StatusCode::BAD_REQUEST, &format!("读取请求体失败: {e}")),
            };
            let c = Python::attach(|py| dict_ctx(py, &parts, path, query, &bytes, &path_params));
            match c {
                Ok(a) => a,
                Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        };
        let obj = match local.handler.call_with_context_pyerr(args, vec![("traceparent".to_string(), traceparent.unwrap_or_default())]).await {
            Ok(o) => o,
            Err(e) => return parameter_error_response(&e),
        };
        // 约定：handler 返回 Response 对象时按其内容构造响应；返回字典时序列化为 JSON。
        let custom = Python::attach(|py| -> PyResult<Option<(i64, Vec<(String, String)>, Vec<u8>)>> {
            let bound = obj.bind(py);
            let is_response = bound.get_type().getattr("__name__")?.to_string().contains("Response");
            if !is_response {
                return Ok(None);
            }
            let triple = bound.call_method0("to_http")?;
            let status: i64 = triple.get_item(0)?.extract()?;
            let headers: Vec<(String, String)> = triple
                .get_item(1)?
                .cast::<PyDict>()?
                .iter()
                .map(|(k, v)| Ok((k.extract::<String>()?, v.extract::<String>()?)))
                .collect::<PyResult<_>>()?;
            let body: Vec<u8> = triple.get_item(2)?.extract()?;
            Ok(Some((status, headers, body)))
        });
        match custom {
            Ok(Some((status, headers, body))) => {
                let mut builder = Response::builder().status(status as u16);
                for (k, v) in &headers {
                    if let (Ok(name), Ok(val)) = (k.parse::<hyper::http::HeaderName>(), v.parse::<HeaderValue>()) {
                        builder = builder.header(name, val);
                    }
                }
                builder.body(Body::from(body)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "无效的响应头"))
            }
            Ok(None) => {
                let json = Python::attach(|py| -> PyResult<String> {
                    let json = py.import("json")?;
                    let s: String = json.call_method1("dumps", (obj.bind(py),))?.extract()?;
                    Ok(s)
                });
                match json {
                    Ok(s) => Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(s))
                        .unwrap(),
                    Err(e) => plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("序列化 handler 返回值失败: {e}")),
                }
            }
            Err(e) => plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("读取 handler 返回的 Response 失败: {e}")),
        }
    }
}



/// 参数绑定失败时，由 pyrox.error_response 生成 400 或 422 的响应；其他异常按 500 处理。
fn parameter_error_response(err: &PyErr) -> Response<Body> {
    let mapped = Python::attach(|py| -> PyResult<Option<(u16, Vec<u8>)>> {
        let pyrox = py.import("pyrox")?;
        let base = pyrox.getattr("ParameterError")?;
        let is_parameter_error = err.matches(py, &base)?;
        if !is_parameter_error {
            return Ok(None);
        }
        let resp = pyrox.call_method1("error_response", (err.clone_ref(py),))?;
        let triple = resp.call_method0("to_http")?;
        let status: i64 = triple.get_item(0)?.extract()?;
        let body: Vec<u8> = triple.get_item(2)?.extract()?;
        Ok(Some((status as u16, body)))
    });
    match mapped {
        Ok(Some((status, body))) => Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(body))
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "无效的参数错误响应")),
        _ => plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// 以字典的形式提供请求数据，兼容已有的 handler 写法。
/// 解析全部在 Rust 侧完成：查询串与表单体用 serde_urlencoded，JSON 用 serde_json。
fn dict_ctx(py: Python<'_>, parts: &hyper::http::request::Parts, path: &str, query: &str, bytes: &[u8], path_params: &HashMap<String, String>) -> PyResult<Py<PyAny>> {
    let ctx = PyDict::new(py);
    ctx.set_item("method", parts.method.as_str())?;
    ctx.set_item("path", path)?;
    let q = PyDict::new(py);
    for (k, v) in crate::request::parse_query(query) {
        q.set_item(k, v)?;
    }
    ctx.set_item("query", q)?;
    ctx.set_item("query_string", query)?;
    let pp = PyDict::new(py);
    for (k, v) in path_params {
        pp.set_item(k, v)?;
    }
    ctx.set_item("path_params", pp)?;
    let headers = PyDict::new(py);
    for (k, v) in &parts.headers {
        if let Ok(vs) = v.to_str() {
            headers.set_item(k.as_str(), vs)?;
        }
    }
    ctx.set_item("headers", headers)?;
    let content_type = parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    if content_type.starts_with("application/x-www-form-urlencoded") {
        ctx.set_item("form", crate::request::parse_form(py, bytes)?)?;
    } else if content_type.starts_with("application/json") && !bytes.is_empty() {
        let value: serde_json::Value = serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null);
        ctx.set_item("json", pyrox_rt::pyjson::json_to_py(py, &value)?)?;
    } else if !bytes.is_empty() {
        ctx.set_item("body", bytes.to_vec())?;
    }
    let list = PyList::new(py, vec![ctx])?;
    Ok(list.unbind().into_any())
}

/// 让 PyroxService 可以直接作为 axum 的 fallback_service。
/// 每个请求克隆一份句柄：ArcSwap 与连接池内部都是共享的。
#[derive(Clone)]
pub struct SharedPyroxService(pub Arc<PyroxService>);

impl tower::Service<Request<Body>> for SharedPyroxService {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let svc = self.0.clone();
        Box::pin(async move { Ok(svc.handle(req).await) })
    }
}

impl PyroxService {
    /// 包装为可用于 `fallback_service` 的共享句柄。
    pub fn shared(self) -> SharedPyroxService {
        SharedPyroxService(Arc::new(self))
    }
}

fn split_uri(uri: &hyper::http::Uri) -> (String, String) {
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or("").to_string();
    (path, query)
}

/// 构造发往上游的请求：URI 指向节点地址，Host 头按 pass_host 处理。
fn build_upstream_request(
    parts: &hyper::http::request::Parts,
    body: Body,
    path: &str,
    query: &str,
    addr: &str,
    cluster: &RemoteCluster,
) -> Result<Request<Body>, String> {
    let target = if query.is_empty() { format!("http://{addr}{path}") } else { format!("http://{addr}{path}?{query}") };
    let mut builder = Request::builder().method(&parts.method).uri(&target);
    {
        let headers = builder.headers_mut().ok_or("无法取得请求头构造器")?;
        *headers = parts.headers.clone();
        headers.remove(header::HOST);
        headers.remove(header::CONNECTION);
        // 延续当前 trace：下游服务会以本 span 为父级创建它的 span。
        crate::telemetry::inject(headers);
        match cluster.pass_host {
            PassHost::Pass => {
                if let Some(h) = parts.headers.get(header::HOST) {
                    headers.insert(header::HOST, h.clone());
                }
            }
            PassHost::Node => {
                headers.insert(header::HOST, HeaderValue::from_str(addr).map_err(|e| e.to_string())?);
            }
            PassHost::Rewrite => {
                let host = cluster.upstream_host.as_deref().ok_or("pass_host 为 rewrite 但未设置 upstream_host")?;
                headers.insert(header::HOST, HeaderValue::from_str(host).map_err(|e| e.to_string())?);
            }
        }
    }
    builder.body(body).map_err(|e| e.to_string())
}

/// 把 Hyper 的上游响应转换为 axum 的响应，响应体流式透传。
fn to_axum_response(resp: hyper::Response<hyper::body::Incoming>) -> Response<Body> {
    let (parts, body) = resp.into_parts();
    Response::from_parts(parts, Body::new(body))
}

fn plain(status: StatusCode, msg: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(format!("{msg}\n")))
        .unwrap()
}
