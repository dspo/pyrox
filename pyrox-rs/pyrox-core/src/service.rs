use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::extract::{RawPathParams, Request};
use hyper::http::{header, HeaderValue, Response, StatusCode};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use tracing::Instrument;

use crate::topology::{Filter, PassHost, RemoteCluster, Route, Topology, Upstream};

type HttpClient = Client<HttpConnector, Body>;

/// Python 子框架：对 Axum 而言，它是挂在 Router 上的 handler。
///
/// 路由匹配由 Axum 完成：每条 Python 声明的路由都注册在 [`Snapshot::router`] 上，
/// 匹配到的 handler 把路由与路径参数交给 [`PyroxService::handle`]，由它执行过滤器、
/// 做负载均衡、分发到 upstream。热更新时整个 Snapshot 被原子替换。
pub struct PyroxService {
    snapshots: ArcSwap<Snapshot>,
}

/// 一代拓扑的完整快照：路由器、拓扑、过滤器链、连接池来自同一时刻。
struct Snapshot {
    #[allow(dead_code)]
    topology: Arc<Topology>,
    /// 已 `with_state` 的路由器，可直接 oneshot。
    router: axum::Router,
    /// 全局过滤器：对所有请求生效，在 Service 与 Route 的过滤器之前执行。
    global_filters: Vec<Filter>,
    client: HttpClient,
}

/// 烤进每个端点的状态：handler 据此调用 PyroxService，并拿到与路由器同代的拓扑与路由。
#[derive(Clone)]
struct RouteState {
    svc: Arc<PyroxService>,
    #[allow(dead_code)] // 评审建议用 HashMap 索引路由时会在 handle 中读取
    topo: Arc<Topology>,
    route: Arc<Route>,
}

/// 构建服务与它的路由器。`global_filters` 对所有请求生效。
pub fn build_service(topology: Topology) -> Arc<PyroxService> {
    let client = Client::builder(TokioExecutor::new()).pool_idle_timeout(Duration::from_secs(60)).build(HttpConnector::new());
    let svc = Arc::new(PyroxService { snapshots: ArcSwap::from_pointee(Snapshot {
        topology: Arc::new(Topology::default()),
        router: axum::Router::new(),
        global_filters: Vec::new(),
        client,
    }) });
    svc.replace(topology);
    svc
}

impl PyroxService {
    /// 原子替换拓扑快照：重新构建 Axum 路由器并整体换掉。
    pub fn replace(self: &Arc<Self>, topology: Topology) {
        let client = self.snapshots.load().client.clone();
        let global_filters = topology.global_filters.clone();
        let topo = Arc::new(topology);
        let router = build_router(&topo, self);
        self.snapshots.store(Arc::new(Snapshot { topology: topo, router, global_filters, client }));
    }

    /// 当前生效的路由器。外层 Router 以它作为 fallback。
    pub fn router(&self) -> axum::Router {
        self.snapshots.load().router.clone()
    }

    /// 处理一个已匹配的请求。失败路径全部映射为 HTTP 状态码，不向上返回错误。
    ///
    /// 请求的生命周期与 APISIX 同构：rewrite → access → balancer → upstream →
    /// header_filter → body_filter → log。`rewrite` 与 `access` 阶段的过滤器可以返回
    /// 响应直接结束请求；其余阶段的返回值被忽略。
    async fn handle(&self, state: RouteState, req: Request<Body>) -> Response<Body> {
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
        // 注意：不要用 span.enter() 的同步 guard，它会跨越下面的 .await。
        self.handle_in_span(state, req).instrument(span).await
    }

    async fn handle_in_span(&self, state: RouteState, mut req: Request<Body>) -> Response<Body> {
        let RouteState { svc, route, .. } = state;
        let (path, query) = split_uri(req.uri());
        let path_params: HashMap<String, String> = req.extensions().get::<HashMap<String, String>>().cloned().unwrap_or_default();
        tracing::info!(route = %route.id, "路由已匹配");
        // 先把请求信息提取成可 Send 的形式，过滤器阶段不再借用 req。
        let req_info: (String, Vec<(String, String)>) = (req.method().to_string(), req.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect());

        // 同一请求内各阶段共享的状态：一个 Python 字典，过滤器写入，handler 可读。
        // ``set_headers`` / ``del_headers`` 是过滤器在 rewrite 阶段设置、转发到远程上游时应用的
        // 请求头修改（所有过滤器与阶段共享同一份 dict / list）。
        let ctx_state: Py<PyDict> = Python::attach(|py| {
            let state = PyDict::new(py);
            let _ = state.set_item("set_headers", PyDict::new(py));
            let _ = state.set_item("del_headers", PyList::empty(py));
            state.unbind()
        });

        // 过滤器按作用域排序：全局 → Service → Route；同一作用域内按优先级降序。
        let mut filters: Vec<&Filter> = Vec::new();
        let snapshot = svc.snapshots.load();
        filters.extend(snapshot.global_filters.iter());
        filters.extend(route.service.filters.iter());
        filters.extend(route.filters.iter());

        // rewrite 与 access 阶段：返回 Some(Response) 时短路。
        for phase in [Phase::Rewrite, Phase::Access] {
            for f in &filters {
                if let Some(resp) = run_filter(f, phase, &ctx_state, (&req_info.0, &req_info.1), &path, &query, &path_params).await {
                    return resp;
                }
            }
        }

        // 过滤器写入的请求头修改：只影响转发到远程上游的请求（本地 handler 看到原始请求头）。
        let header_overrides = Python::attach(|py| read_header_overrides(py, &ctx_state)).unwrap_or_else(|e| {
            tracing::error!(error = %e, "读取过滤器设置的请求头失败");
            HeaderOverrides::default()
        });
        if !header_overrides.is_empty() {
            req.extensions_mut().insert(header_overrides);
        }

        // balancer 阶段：过滤器可以选择上游节点；未干预时由 Service 加权轮询。
        // balancer 阶段：当前由 Service 加权轮询选择；过滤器干预负载均衡的接口留待后续接入。
        let Some(target) = route.service.pick().cloned() else {
            return plain(StatusCode::SERVICE_UNAVAILABLE, "service has no available target");
        };

        let resp = match &*target.upstream {
            Upstream::Remote(cluster) => {
                // 进程内测试客户端不模拟网络：命中远程上游时由客户端侧转换为 NotImplementedError。
                let marker = req.extensions().get::<crate::client::TestClientMarker>().cloned();
                if let Some(marker) = marker {
                    marker.remote.store(true, std::sync::atomic::Ordering::SeqCst);
                    plain(StatusCode::NOT_IMPLEMENTED, "remote upstream is not supported by the test client")
                } else {
                    self.forward(req, cluster, &path, &query).await
                }
            }
            Upstream::Local(handler) => self.call_local(handler, req, &path, &query, path_params, Python::attach(|py| ctx_state.clone_ref(py)), &route).await,
            Upstream::Static(dir) => serve_static(dir, &path).await,
        };
        let resp = run_header_filters(&filters, &ctx_state, resp).await;
        run_log_filters(&filters, ctx_state, &resp);
        resp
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
      let overrides = parts.extensions.get::<HeaderOverrides>().cloned().unwrap_or_default();
      let mut tried: Vec<String> = Vec::new();
      loop {
          let Some(node) = cluster.pick(&tried) else { break };
          let mut upstream_req = match build_upstream_request(&parts, Body::from(bytes.clone()), path, query, node.addr.as_str(), cluster) {
              Ok(r) => r,
              Err(e) => return plain(StatusCode::BAD_GATEWAY, &e),
          };
          if let Err(e) = apply_header_overrides(upstream_req.headers_mut(), &overrides) {
              return plain(StatusCode::BAD_GATEWAY, &e);
          }
          let timeout = Duration::from_secs(cluster.timeout_secs.max(1));
          match tokio::time::timeout(timeout, self.snapshots.load().client.request(upstream_req)).await {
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
        ctx_state: Py<PyDict>,
        route: &crate::topology::Route,
    ) -> Response<Body> {
        let span = tracing::info_span!(
            "pyrox.upstream.local",
            otel.kind = "client",
            otel.name = "pyrox.upstream.local"
        );
        self.call_local_inner(local, req, path, query, path_params, ctx_state, route).instrument(span).await
    }

    async fn call_local_inner(
        &self,
        local: &crate::topology::LocalHandler,
        req: Request<Body>,
        path: &str,
        query: &str,
        path_params: HashMap<String, String>,
        ctx_state: Py<PyDict>,
        route: &crate::topology::Route,
    ) -> Response<Body> {
        let status_code = route.status_code;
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
            let c = Python::attach(|py| dict_ctx(py, &parts, path, query, &bytes, &path_params, &ctx_state));
            match c {
                Ok(a) => a,
                Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        };
        // traceparent 与过滤器的共享状态放进同一个字典：它既是 REQUEST_CONTEXT（签名绑定的依赖
        // 从这里读），也是 ctx["state"]（ctx 写法的 handler 从这里读）。
        let context = Python::attach(|py| -> Py<PyDict> {
            let _ = ctx_state.bind(py).set_item("traceparent", traceparent.unwrap_or_default());
            ctx_state.clone_ref(py)
        });
        let obj = match local.handler.call_with_context_dict(args, context).await {
            Ok(o) => o,
            Err(e) => return parameter_error_response(&e),
        };
        // 流式响应：handler 返回带 __pyrox_stream_parts__ 的对象时，构造逐块拉取的响应体，不等待读完。
        match Python::attach(|py| stream_parts(py, &obj)) {
            Ok(Some(parts)) => return self.streamed_response(&local.handler, parts, ctx_state).await,
            Ok(None) => {}
            Err(e) => return parameter_error_response(&e),
        }
        // 约定：handler 返回 Response 对象时按其内容构造响应；返回字典时序列化为 JSON。
        let custom = Python::attach(|py| -> PyResult<Option<(i64, Vec<(String, String)>, Vec<u8>)>> {
            let bound = obj.bind(py);
            let is_response = bound.get_type().getattr("__name__")?.to_string().contains("Response");
            if !is_response {
                return Ok(None);
            }
            let triple = bound.call_method0("to_http")?;
            let status: i64 = triple.get_item(0)?.extract()?;
            let headers = response_headers(&triple.get_item(1)?)?;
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
                // response_model：先校验并过滤多余字段，再序列化。校验失败是服务端 bug，返回 500。
                let json = Python::attach(|py| -> PyResult<String> {
                    let validated = match &route.response_validator {
                        Some(validator) => validator.call_sync(py, obj.bind(py))?, 
                        None => obj.bind(py).clone(),
                    };
                    // pyrox._signature.dumps_json：datetime / UUID / Decimal / Enum / Pydantic 模型等
                    // 自动转为 JSON 原生类型；原生类型直接走 json.dumps，没有额外开销。
                    let dumps = py.import("pyrox._signature")?.getattr("dumps_json")?;
                    let s: String = dumps.call1((validated,))?.extract()?;
                    Ok(s)
                });
                match json {
                    Ok(s) => Response::builder()
                        .status(StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK))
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



/// 参数绑定失败时，由 pyrox._signature.error_response 生成 400 或 422 的响应；其他异常按 500 处理。
/// ``HTTPException(headers=...)`` 给出的响应头（例如 401 的 ``WWW-Authenticate``）一并带上。
fn parameter_error_response(err: &PyErr) -> Response<Body> {
    let mapped = Python::attach(|py| -> PyResult<Option<(u16, Vec<(String, String)>, Vec<u8>)>> {
        // 引擎与 Python 的契约：pyrox._signature 暴露 ParameterError 与 error_response。
        let sig = py.import("pyrox._signature")?;
        let base = sig.getattr("ParameterError")?;
        let is_parameter_error = err.matches(py, &base)?;
        if !is_parameter_error {
            return Ok(None);
        }
        let resp = sig.call_method1("error_response", (err.clone_ref(py),))?;
        let triple = resp.call_method0("to_http")?;
        let status: i64 = triple.get_item(0)?.extract()?;
        let headers = response_headers(&triple.get_item(1)?)?;
        let body: Vec<u8> = triple.get_item(2)?.extract()?;
        Ok(Some((status as u16, headers, body)))
    });
    match mapped {
        Ok(Some((status, headers, body))) => {
            let mut builder = Response::builder().status(status);
            // to_http() 已给出 Content-Type；没有时补上。
            let has_content_type = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
            for (k, v) in &headers {
                if let (Ok(name), Ok(val)) = (k.parse::<hyper::http::HeaderName>(), v.parse::<HeaderValue>()) {
                    builder = builder.header(name, val);
                }
            }
            if !has_content_type {
                builder = builder.header(header::CONTENT_TYPE, "application/json; charset=utf-8");
            }
            builder.body(Body::from(body)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "无效的参数错误响应"))
        }
        _ => plain(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// 流式响应的三个部分：``__pyrox_stream_parts__()`` 返回 ``(status_code, headers, iterator)``。
/// ``headers`` 是 ``[(name, value), ...]``；``iterator`` 是同步或异步迭代器，产出 ``bytes`` / ``str`` / ``memoryview``。
struct StreamParts {
    status: u16,
    headers: Vec<(String, String)>,
    iterator: Py<PyAny>,
}

fn stream_parts(py: Python<'_>, obj: &Py<PyAny>) -> PyResult<Option<StreamParts>> {
    let bound = obj.bind(py);
    if !bound.hasattr("__pyrox_stream_parts__")? {
        return Ok(None);
    }
    let parts = bound.call_method0("__pyrox_stream_parts__")?;
    let status: i64 = parts.get_item(0)?.extract()?;
    let headers: Vec<(String, String)> = parts
        .get_item(1)?
        .try_iter()?
        .map(|pair| -> PyResult<(String, String)> {
            let pair = pair?;
            Ok((pair.get_item(0)?.extract()?, pair.get_item(1)?.extract()?))
        })
        .collect::<PyResult<_>>()?;
    let iterator = parts.get_item(2)?.unbind();
    Ok(Some(StreamParts { status: status as u16, headers, iterator }))
}

impl PyroxService {
    /// 构造流式响应：响应体是一个逐块从 Python 迭代器拉取的 Stream，不把内容全部读入内存。
    /// 每块拉取都在与 handler 相同的任务上下文与请求上下文中执行；流结束或被丢弃时关闭迭代器
    /// （执行生成器的 ``finally``）。迭代器抛异常时中断响应（连接被重置）。
    async fn streamed_response(&self, callable: &pyrox_rt::PyCallable, parts: StreamParts, ctx_state: Py<PyDict>) -> Response<Body> {
        let mut builder = Response::builder().status(parts.status);
        for (k, v) in &parts.headers {
            if let (Ok(name), Ok(val)) = (k.parse::<hyper::http::HeaderName>(), v.parse::<HeaderValue>()) {
                builder = builder.header(name, val);
            }
        }
        // 没有 Content-Length 时 hyper 自动用 chunked。
        let locals = Python::attach(|py| -> PyResult<pyo3_async_runtimes::TaskLocals> {
            let per_call = callable.locals_with_context_dict(py, ctx_state.bind(py))?;
            Ok(per_call)
        });
        let locals = match locals {
            Ok(l) => Arc::new(l),
            Err(e) => return parameter_error_response(&e),
        };
        let stream = chunk_stream(parts.iterator, locals);
        builder.body(Body::from_stream(stream)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "无效的响应头"))
    }
}

/// 迭代器的当前状态：正在产出，或已结束。
enum ChunkState {
    Open,
    Done,
}

/// 把 Python 迭代器变成字节块流。同步迭代器用 ``next()``，异步迭代器用 ``__anext__()``。
fn chunk_stream(iterator: Py<PyAny>, locals: Arc<pyo3_async_runtimes::TaskLocals>) -> impl futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    futures_util::stream::unfold(
        (iterator, locals, ChunkState::Open),
        |(iterator, locals, state)| async move {
            if matches!(state, ChunkState::Done) {
                return None;
            }
            match pull_chunk(&iterator, locals.clone()).await {
                Ok(Some(bytes)) => Some((Ok(bytes), (iterator, locals, ChunkState::Open))),
                Ok(None) => {
                    let _ = close_iterator(&iterator, locals.clone()).await;
                    None
                }
                Err(e) => {
                    tracing::error!(error = %e, "流式响应的迭代器抛出异常");
                    let _ = close_iterator(&iterator, locals.clone()).await;
                    Some((Err(std::io::Error::other(e)), (iterator, locals, ChunkState::Done)))
                }
            }
        },
    )
}

/// 拉取一块：返回 ``Ok(Some(bytes))``；耗尽时 ``Ok(None)``。
async fn pull_chunk(iterator: &Py<PyAny>, locals: Arc<pyo3_async_runtimes::TaskLocals>) -> Result<Option<bytes::Bytes>, String> {
    let is_async = Python::attach(|py| iterator.bind(py).hasattr("__anext__")).unwrap_or(false);
    if !is_async {
        // 同步迭代器：用内置 next()，生成器对象没有 next 方法。
        return Python::attach(|py| -> PyResult<Option<bytes::Bytes>> {
            let next = py.import("builtins")?.getattr("next")?;
            match next.call1((iterator.bind(py),)) {
                Ok(v) => Ok(Some(to_bytes(&v)?)),
                Err(e) if e.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => Ok(None),
                Err(e) => Err(e),
            }
        })
        .map_err(|e| e.to_string());
    }
    // 异步迭代器：在任务上下文中 await __anext__()。
    let coro = Python::attach(|py| -> PyResult<Py<PyAny>> { Ok(iterator.bind(py).call_method0("__anext__")?.unbind()) })
        .map_err(|e| e.to_string())?;
    let fut = pyo3_async_runtimes::tokio::scope((*locals).clone(), async move {
        Python::attach(|py| -> PyResult<_> { Ok(pyo3_async_runtimes::into_future_with_locals(locals.as_ref(), coro.into_bound(py))?) })
    })
    .await;
    match fut {
        Ok(fut) => match fut.await {
            Ok(v) => Python::attach(|py| -> PyResult<Option<bytes::Bytes>> { Ok(Some(to_bytes(v.bind(py))?)) }).map_err(|e| e.to_string()),
            Err(e) => {
                let stop = Python::attach(|py| e.is_instance_of::<pyo3::exceptions::PyStopAsyncIteration>(py));
                if stop {
                    Ok(None)
                } else {
                    Err(e.to_string())
                }
            }
        },
        Err(e) => Err(e.to_string()),
    }
}

/// 关闭迭代器：异步迭代器调用 ``aclose()``，同步迭代器调用 ``close()``（存在时）。
async fn close_iterator(iterator: &Py<PyAny>, locals: Arc<pyo3_async_runtimes::TaskLocals>) -> Result<(), String> {
    let coro = Python::attach(|py| -> PyResult<Option<Py<PyAny>>> {
        let bound = iterator.bind(py);
        let method = if bound.hasattr("__anext__")? { "aclose" } else { "close" };
        if !bound.hasattr(method)? {
            return Ok(None);
        }
        Ok(Some(bound.call_method0(method)?.unbind()))
    })
    .map_err(|e| e.to_string())?;
    let Some(coro) = coro else { return Ok(()) };
    let is_async = Python::attach(|py| coro.bind(py).hasattr("__await__")).unwrap_or(false);
    if !is_async {
        return Ok(());
    }
    let fut = pyo3_async_runtimes::tokio::scope((*locals).clone(), async move {
        Python::attach(|py| -> PyResult<_> { Ok(pyo3_async_runtimes::into_future_with_locals(locals.as_ref(), coro.into_bound(py))?) })
    })
    .await;
    match fut {
        Ok(fut) => fut.await.map(|_| ()).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 把 Python 的 bytes / str / memoryview 转为 Bytes。
fn to_bytes(value: &Bound<'_, PyAny>) -> PyResult<bytes::Bytes> {
    if let Ok(b) = value.cast::<pyo3::types::PyBytes>() {
        return Ok(bytes::Bytes::copy_from_slice(b.as_bytes()));
    }
    if let Ok(s) = value.cast::<pyo3::types::PyString>() {
        return Ok(bytes::Bytes::from(s.to_str()?.to_owned()));
    }
    if let Ok(mv) = value.cast::<pyo3::types::PyMemoryView>() {
        let data = mv.call_method0("tobytes")?;
        return Ok(bytes::Bytes::copy_from_slice(data.cast::<pyo3::types::PyBytes>()?.as_bytes()));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "stream must yield bytes, str or memoryview, got {}",
        value.get_type().name()?
    )))
}

/// 读取 ``Response.to_http()`` 返回的响应头：``dict[str, str]``，或保留重复键的 ``[(name, value), ...]``
/// （多条 ``Set-Cookie`` 时 Python 侧返回列表）。两种形式都按出现顺序转为 ``Vec<(String, String)>``。
fn response_headers(headers: &Bound<'_, PyAny>) -> PyResult<Vec<(String, String)>> {
    if let Ok(dict) = headers.cast::<PyDict>() {
        return dict.iter().map(|(k, v)| Ok((k.extract::<String>()?, v.extract::<String>()?))).collect();
    }
    if let Ok(list) = headers.cast::<PyList>() {
        return list.iter().map(|pair| pair.extract::<(String, String)>()).collect();
    }
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "to_http() 的响应头必须是 dict 或 (name, value) 对的列表，得到 {}",
        headers.get_type().name()?
    )))
}

/// 以字典的形式提供请求数据，兼容已有的 handler 写法。
/// 解析全部在 Rust 侧完成：查询串与表单体用 serde_urlencoded，JSON 用 serde_json。
fn dict_ctx(py: Python<'_>, parts: &hyper::http::request::Parts, path: &str, query: &str, bytes: &[u8], path_params: &HashMap<String, String>, state: &Py<PyDict>) -> PyResult<Py<PyAny>> {
    let ctx = PyDict::new(py);
    // 过滤器在各阶段写入的共享状态，handler 可读；是同一个字典对象。
    ctx.set_item("state", state.bind(py))?;
    ctx.set_item("method", parts.method.as_str())?;
    ctx.set_item("path", path)?;
    let q = PyDict::new(py);
    for (k, v) in crate::request::parse_query(query) {
        q.set_item(k, v)?;
    }
    ctx.set_item("query", q)?;
    // 保留重复键的查询参数：``ctx["query_list"]["tags"]`` -> ["a", "b"]。
    let ql = PyDict::new(py);
    for (k, values) in crate::request::parse_query_list(query) {
        ql.set_item(k, PyList::new(py, values)?)?;
    }
    ctx.set_item("query_list", ql)?;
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

    /// 每次请求取当前生效的路由器并交给它匹配：热更新后自动使用新路由，无需外层同步。
    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let svc = self.0.clone();
        Box::pin(async move {
            let router = svc.router();
            Ok(tower::ServiceExt::oneshot(router, req).await.unwrap_or_else(|_| plain(StatusCode::SERVICE_UNAVAILABLE, "error=no_service")))
        })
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

/// 提供静态文件：请求路径对应 ``dir`` 下的文件；以 ``/`` 结尾或命中目录时返回其中的 ``index.html``。
/// 路径中的 ``..`` 会被拒绝，防止访问目录之外的内容。
/// 挂载在前缀下时（``app.mount``）先去掉前缀：``/static/css/app.css`` -> ``directory/css/app.css``。
async fn serve_static(dir: &crate::topology::StaticDir, path: &str) -> Response<Body> {
    let decoded = percent_decode(path);
    if decoded.split('/').any(|seg| seg == "..") {
        return plain(StatusCode::FORBIDDEN, "error=forbidden");
    }
    let rel = static_relative_path(dir, &decoded);
    // 空路径对应目录下的 index.html；以 / 结尾或解析到目录时也取其中的 index.html。
    let mut file = if rel.is_empty() { dir.directory.join("index.html") } else { dir.directory.join(rel) };
    if file.is_dir() {
        file = file.join("index.html");
    }
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return plain(StatusCode::NOT_FOUND, "error=not_found");
    };
    let mime = file.extension().and_then(|e| e.to_str()).and_then(mime_for).unwrap_or("application/octet-stream");
    match Response::builder().header(header::CONTENT_TYPE, mime).body(Body::from(bytes)) {
        Ok(resp) => resp,
        Err(_) => plain(StatusCode::INTERNAL_SERVER_ERROR, "error=internal"),
    }
}

/// 请求路径（已百分号解码）对应 ``dir`` 下的相对路径：去掉挂载前缀与开头的 ``/``。
/// 没有挂载前缀时请求路径原样映射（目录就是站点根）；挂载点本身映射为空，对应目录的 ``index.html``。
fn static_relative_path<'a>(dir: &crate::topology::StaticDir, decoded: &'a str) -> &'a str {
    let prefix = dir.strip_path.as_deref();
    let stripped = match prefix {
        Some(prefix) => match decoded.strip_prefix(prefix) {
            Some("") => Some(""),
            Some(rest) if rest.starts_with('/') => Some(rest),
            _ => None, // 不属于这个挂载点（路由不会这样匹配）：退回原样映射。
        },
        None => Some(decoded),
    };
    stripped.unwrap_or(decoded).trim_start_matches('/')
}

fn mime_for(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// 百分号解码，保留 ``/``。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 把 Python 返回值转为 HTTP 响应。`obj` 是 `pyrox.Response` 时按其 `to_http()` 输出；
/// 否则按 JSON 处理（与 handler 返回字典的行为一致）。
fn response_from_py(obj: &Py<PyAny>) -> Response<Body> {
    let custom = Python::attach(|py| -> PyResult<Option<(i64, Vec<(String, String)>, Vec<u8>)>> {
        let bound = obj.bind(py);
        let is_response = bound.get_type().getattr("__name__")?.to_string().contains("Response");
        if !is_response {
            return Ok(None);
        }
        let triple = bound.call_method0("to_http")?;
        let status: i64 = triple.get_item(0)?.extract()?;
        let headers = response_headers(&triple.get_item(1)?)?;
        let body: Vec<u8> = triple.get_item(2)?.extract()?;
        Ok(Some((status, headers, body)))
    });
    match custom {
        Ok(Some((status, headers, body))) => {
            let mut builder = Response::builder().status(status as u16);
            for (k, v) in headers {
                if let (Ok(name), Ok(val)) = (header::HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
                    builder = builder.header(name, val);
                }
            }
            builder.body(Body::from(body)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "error=internal"))
        }
        _ => match Python::attach(|py| -> PyResult<String> {
            let dumps = py.import("pyrox._signature")?.getattr("dumps_json")?;
            let s: String = dumps.call1((obj.bind(py),))?.extract()?;
            Ok(s)
        }) {
            Ok(json) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(Body::from(json))
                .unwrap(),
            Err(e) => parameter_error_response(&e),
        },
    }
}

/// 过滤器写入的转发请求头修改：由 Rust 在转发到远程上游时应用。只影响转发，不影响本地请求。
#[derive(Clone, Default)]
struct HeaderOverrides {
    set: Vec<(String, String)>,
    delete: Vec<String>,
}

impl HeaderOverrides {
    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.delete.is_empty()
    }
}

/// 读取共享 ctx 上的 ``set_headers``（dict[str, str]）与 ``del_headers``（list[str]）。
fn read_header_overrides(py: Python<'_>, ctx_state: &Py<PyDict>) -> PyResult<HeaderOverrides> {
    let state = ctx_state.bind(py);
    let mut overrides = HeaderOverrides::default();
    if let Ok(Some(value)) = state.get_item("set_headers") {
        if let Ok(dict) = value.cast::<PyDict>() {
            for (k, v) in dict.iter() {
                overrides.set.push((k.extract::<String>()?, v.extract::<String>()?));
            }
        }
    }
    if let Ok(Some(value)) = state.get_item("del_headers") {
        if let Ok(list) = value.cast::<PyList>() {
            for item in list.iter() {
                overrides.delete.push(item.extract::<String>()?);
            }
        }
    }
    Ok(overrides)
}

/// 把 ``set_headers`` / ``del_headers`` 应用到转发请求：先删除再设置，``set_headers`` 可以覆盖
/// ``pass_host`` 设置的 ``Host``。
fn apply_header_overrides(headers: &mut hyper::http::HeaderMap, overrides: &HeaderOverrides) -> Result<(), String> {
    for name in &overrides.delete {
        let header_name = hyper::http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("无效的 del_headers 名称 {name:?}: {e}"))?;
        headers.remove(header_name);
    }
    for (name, value) in &overrides.set {
        let header_name = hyper::http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("无效的 set_headers 名称 {name:?}: {e}"))?;
        let header_value = HeaderValue::from_str(value).map_err(|e| format!("无效的 set_headers 值 {name:?}: {e}"))?;
        headers.insert(header_name, header_value);
    }
    Ok(())
}

/// 请求生命周期的阶段，与 APISIX 一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Rewrite,
    Access,
}

/// 执行一个过滤器在某个阶段的方法。返回 `Some(resp)` 表示请求短路。
async fn run_filter(
    f: &Filter,
    phase: Phase,
    ctx_state: &Py<PyDict>,
    req_info: (&str, &[(String, String)]),
    path: &str,
    query: &str,
    path_params: &HashMap<String, String>,
) -> Option<Response<Body>> {
    let hook = match phase {
        Phase::Rewrite => f.hooks.rewrite.as_ref(),
        Phase::Access => f.hooks.access.as_ref(),
    }?;
    let result = call_hook(hook, ctx_state, req_info, path, query, path_params).await;
    match result {
        // 返回 None 表示放行；返回其他值则作为响应短路。
        Ok(obj) => {
            if Python::attach(|py| obj.is_none(py)) {
                None
            } else {
                Some(response_from_py(&obj))
            }
        }
        Err(e) => Some(parameter_error_response(&e)),
    }
}

/// 构造传给过滤器的 ctx 字典：共享状态、请求信息。
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn filter_ctx(
    py: Python<'_>,
    ctx_state: &Py<PyDict>,
    req: Option<(&str, &[(String, String)])>,
    path: &str,
    query: &str,
    path_params: &HashMap<String, String>,
) -> PyResult<Py<PyAny>> {
    let ctx = PyDict::new(py);
    let state = ctx_state.bind(py);
    ctx.set_item("state", state)?;
    // 转发请求头的修改入口：所有过滤器与阶段共享同一份 dict / list（handle_in_span 初始化）。
    if let Ok(set_headers) = state.get_item("set_headers") {
        ctx.set_item("set_headers", set_headers)?;
    }
    if let Ok(del_headers) = state.get_item("del_headers") {
        ctx.set_item("del_headers", del_headers)?;
    }
    ctx.set_item("path", path)?;
    ctx.set_item("query", query)?;
    let pp = PyDict::new(py);
    for (k, v) in path_params {
        pp.set_item(k, v)?;
    }
    ctx.set_item("path_params", pp)?;
    if let Some((method, headers)) = req {
        ctx.set_item("method", method)?;
        let h = PyDict::new(py);
        for (k, v) in headers {
            h.set_item(k, v)?;
        }
        ctx.set_item("headers", h)?;
    }
    let list = PyList::new(py, vec![ctx.into_any()])?;
    Ok(list.into_any().unbind())
}

/// 调用过滤器的阶段方法：`hook(ctx)`。
async fn call_hook(
    hook: &pyrox_rt::PyCallable,
    ctx_state: &Py<PyDict>,
    req_info: (&str, &[(String, String)]),
    path: &str,
    query: &str,
    path_params: &HashMap<String, String>,
) -> Result<Py<PyAny>, PyErr> {
    let traceparent = crate::telemetry::current_traceparent().unwrap_or_default();
    let args = Python::attach(|py| filter_ctx(py, ctx_state, Some(req_info), path, query, path_params))?;
    hook.call_with_context_pyerr(args, vec![("traceparent".to_string(), traceparent)]).await
}

/// `header_filter(ctx, response)`：可修改响应头。
///
/// 过滤器在 `ctx["response_headers"]` 上修改；返回 `None` 或返回 ctx 都可以（返回的 ctx 优先）。
/// 多个过滤器依次执行，后一个看到的是前一个修改后的响应头。
async fn run_header_filters(filters: &[&Filter], ctx_state: &Py<PyDict>, mut resp: Response<Body>) -> Response<Body> {
    let hooks: Vec<&pyrox_rt::PyCallable> = filters.iter().filter_map(|f| f.hooks.header_filter.as_ref()).collect();
    if hooks.is_empty() {
        return resp;
    }
    let status = resp.status();
    let mut headers: Vec<(String, String)> = resp.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
    for hook in hooks {
        let args = Python::attach(|py| -> PyResult<Py<PyAny>> {
            let list = filter_ctx(py, ctx_state, None, "", "", &HashMap::new())?;
            let ctx = list.bind(py).get_item(0)?;
            let h = PyDict::new(py);
            for (k, v) in &headers {
                h.set_item(k, v)?;
            }
            ctx.set_item("response_status", status.as_u16())?;
            ctx.set_item("response_headers", h)?;
            Ok(list)
        });
        let Ok(args) = args else { continue };
        let ctx = Python::attach(|py| -> PyResult<Py<PyAny>> { Ok(args.bind(py).get_item(0)?.unbind()) });
        let Ok(ctx) = ctx else { continue };
        let Ok(obj) = hook.call_with_context_pyerr(args, vec![]).await else { continue };
        // 过滤器返回 ctx 时读它上面的 response_headers；返回 None 时读传入的 ctx（原地修改）。
        let source = Python::attach(|py| -> Py<PyAny> {
            if obj.is_none(py) { ctx.clone_ref(py).into_any() } else { obj.clone_ref(py) }
        });
        let new_headers = Python::attach(|py| -> PyResult<Option<Vec<(String, String)>>> {
            let h = source.bind(py).get_item("response_headers")?;
            if h.is_none() {
                return Ok(None);
            }
            Ok(Some(h.cast::<PyDict>()?.iter().map(|(k, v)| Ok((k.extract::<String>()?, v.extract::<String>()?))).collect::<PyResult<_>>()?))
        });
        if let Ok(Some(new_headers)) = new_headers {
            let headers_mut = resp.headers_mut();
            headers_mut.clear();
            for (k, v) in &new_headers {
                if let (Ok(name), Ok(val)) = (header::HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                    headers_mut.insert(name, val);
                }
            }
            headers = new_headers;
        }
    }
    resp
}

/// `log(ctx)`：响应确定后调用，用于审计与统计。异步执行，不阻塞响应。
fn run_log_filters(filters: &[&Filter], ctx_state: Py<PyDict>, resp: &Response<Body>) {
    let hooks: Vec<pyrox_rt::PyCallable> = filters.iter().filter_map(|f| f.hooks.log.clone()).collect();
    if hooks.is_empty() {
        return;
    }
    let status = resp.status().as_u16();
    tokio::spawn(async move {
        for hook in hooks {
            let args = Python::attach(|py| -> PyResult<Py<PyAny>> {
                let list = filter_ctx(py, &ctx_state, None, "", "", &HashMap::new())?;
                let ctx = list.bind(py).get_item(0)?;
                ctx.set_item("status", status)?;
                Ok(list)
            });
            if let Ok(args) = args {
                let _ = hook.call_with_context_pyerr(args, vec![]).await;
            }
        }
    });
}

/// 请求是否已经是 HTTPS：URI scheme 为 https，或反向代理设置了 ``X-Forwarded-Proto: https``。
fn request_is_https(req: &Request) -> bool {
    if req.uri().scheme_str().is_some_and(|s| s.eq_ignore_ascii_case("https")) {
        return true;
    }
    req.headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or("").trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

/// HTTP → HTTPS 重定向中间件：非 HTTPS 请求 301 到 ``https://{Host}{path_and_query}``。
async fn https_redirect_middleware(req: Request, next: axum::middleware::Next) -> Response<Body> {
    if request_is_https(&req) {
        return next.run(req).await;
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()))
        .unwrap_or_else(|| "localhost".to_string());
    let path_and_query = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let location = format!("https://{host}{path_and_query}");
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap()
}

/// Host 头规范化：去掉端口，转小写；IPv6 字面量保留方括号。
fn normalize_host(raw: &str) -> String {
    let raw = raw.trim();
    let host = if let Some(rest) = raw.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => &raw[..end + 2],
            None => raw,
        }
    } else if raw.matches(':').count() == 1 {
        match raw.rfind(':') {
            Some(idx) => &raw[..idx],
            None => raw,
        }
    } else {
        raw
    };
    host.trim().to_ascii_lowercase()
}

/// Host 是否被允许：``*`` 允许全部；精确匹配；``*.example.com`` 只匹配一级子域名。
fn host_allowed(raw_host: &str, allowed_hosts: &[String]) -> bool {
    let host = normalize_host(raw_host);
    for pattern in allowed_hosts {
        let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
        if pattern.is_empty() {
            continue;
        }
        if pattern == "*" {
            return true;
        }
        if let Some(suffix) = pattern.strip_prefix("*.") {
            if let Some(label) = host.strip_suffix(&format!(".{suffix}")) {
                if !label.is_empty() && !label.contains('.') {
                    return true;
                }
            }
        } else if host == pattern {
            return true;
        }
    }
    false
}

/// 把 Python 声明的路由逐条注册到 Axum 的 Router 上。
///
/// 每条路由的 handler 从 Axum 取路径参数，连同 [`RouteState`] 交给 PyroxService。
/// `GET` 自动补 `HEAD`（Axum 的 `get()` 如此，`MethodRouter::on` 不会）。
/// 路径不合法时 Axum 会 panic；调用方在热更新中用 catch_unwind 兜住，保留旧快照。
fn build_router(topo: &Arc<Topology>, svc: &Arc<PyroxService>) -> axum::Router {
    use axum::routing::MethodRouter;
    let mut router: axum::Router = axum::Router::new();
    for route in &topo.routes {
        let route = Arc::new(route.clone());
        for path in &route.paths {
            // Axum 0.8 的 {/*rest} 不匹配空路径：根通配 /* 需要同时注册 "/" 与 "/{*rest}"；
            // 同理 /static/* 需要额外注册 "/static/" 与 "/static"（Axum 不做尾斜杠重定向），
            // 两种形式都到达挂载点，返回目录的 index.html。
            let axum_paths: Vec<String> = match path.strip_suffix('*') {
                Some(prefix) if prefix.trim_end_matches('/').is_empty() => vec!["/".to_string(), "/{*rest}".to_string()],
                Some(prefix) => vec![Topology::axum_path(path), prefix.to_string(), prefix.trim_end_matches('/').to_string()],
                None => vec![path.to_string()],
            };
            let methods: Vec<axum::http::Method> = route.methods.iter().cloned().collect();
            // WebSocket 路由（``@app.websocket(path)``）：唯一的本地 upstream 标记为 websocket 时，用
            // WebSocketUpgrade 提取器升级连接，交给 handle_ws 驱动 Python handler，不走 dispatch 的过滤器与分发路径。
            if let Some(local) = websocket_handler(&route) {
                let local = local.clone();
                let state = RouteState { svc: svc.clone(), topo: topo.clone(), route: route.clone() };
                let upgrade = move |ws: axum::extract::ws::WebSocketUpgrade, raw: RawPathParams| {
                    let st = state.clone();
                    let local = local.clone();
                    async move { ws.on_upgrade(move |socket| handle_ws(st, local, socket, raw)) }
                };
                let get = axum::routing::get(upgrade);
                for axum_path in &axum_paths {
                    router = router.route(axum_path, get.clone());
                }
                continue;
            }
            // 每个端点：一个真正的 Axum handler，用提取器拿到路径参数后交给 PyroxService。
            let make = {
                let state = RouteState { svc: svc.clone(), topo: topo.clone(), route: route.clone() };
                move || {
                    let st = state.clone();
                    async move |raw: RawPathParams, req: Request| dispatch(st, raw, req).await
                }
            };
            let mut mr = MethodRouter::new();
            if methods.is_empty() {
                for f in [axum::routing::MethodFilter::GET, axum::routing::MethodFilter::HEAD, axum::routing::MethodFilter::POST, axum::routing::MethodFilter::PUT, axum::routing::MethodFilter::PATCH, axum::routing::MethodFilter::DELETE, axum::routing::MethodFilter::OPTIONS] {
                    mr = mr.on(f, make());
                }
            } else {
                let filter_for = |m: &axum::http::Method| match *m {
                    axum::http::Method::GET => Some(axum::routing::MethodFilter::GET),
                    axum::http::Method::HEAD => Some(axum::routing::MethodFilter::HEAD),
                    axum::http::Method::POST => Some(axum::routing::MethodFilter::POST),
                    axum::http::Method::PUT => Some(axum::routing::MethodFilter::PUT),
                    axum::http::Method::PATCH => Some(axum::routing::MethodFilter::PATCH),
                    axum::http::Method::DELETE => Some(axum::routing::MethodFilter::DELETE),
                    axum::http::Method::OPTIONS => Some(axum::routing::MethodFilter::OPTIONS),
                    _ => None,
                };
                for m in &methods {
                    if let Some(f) = filter_for(m) {
                        mr = mr.on(f, make());
                    }
                }
                if methods.iter().any(|m| *m == axum::http::Method::GET) && !methods.iter().any(|m| *m == axum::http::Method::HEAD) {
                    mr = mr.on(axum::routing::MethodFilter::HEAD, make());
                }
                // CORS 预检（OPTIONS + Access-Control-Request-Method）必须到达 access 阶段的过滤器：
                // 过滤链上有 access 钩子而路由未声明 OPTIONS 时补注册，否则 Axum 在过滤器之前就返回 405。
                let has_access = topo.global_filters.iter().chain(route.service.filters.iter()).chain(route.filters.iter()).any(|f| f.hooks.access.is_some());
                if has_access && !methods.iter().any(|m| *m == axum::http::Method::OPTIONS) {
                    mr = mr.on(axum::routing::MethodFilter::OPTIONS, make());
                }
            }
            for axum_path in &axum_paths {
                router = router.route(axum_path, mr.clone());
            }
        }
    }
    // 响应压缩：按 Accept-Encoding 协商（gzip），小于 minimum_size 的响应不动。挂在整棵路由器
    // 的最外层，与 handler 返回 dict、Response 还是流式响应无关；已经带有 Content-Encoding 的
    // 响应（handler 自己压缩过）不会被二次压缩。
    // 跨源资源共享：预检应答与 Access-Control-* 头由 tower-http 的 CorsLayer 注入。
    // 挂在压缩层之内：CORS 头在压缩前加上。
    if let Some(cors) = &topo.cors {
        use tower_http::cors::{AllowOrigin, Any, CorsLayer};
        let origins: Vec<HeaderValue> = cors.allow_origins.iter().filter_map(|o| o.parse::<HeaderValue>().ok()).collect();
        let wildcard = cors.allow_origins.iter().any(|o| o == "*");
        let layer = CorsLayer::new()
            .allow_methods(cors.allow_methods.iter().filter_map(|m| m.parse::<hyper::http::Method>().ok()).collect::<Vec<_>>())
            .allow_headers(cors.allow_headers.iter().filter_map(|h| h.parse::<hyper::http::HeaderName>().ok()).collect::<Vec<_>>())
            .expose_headers(cors.expose_headers.iter().filter_map(|h| h.parse::<hyper::http::HeaderName>().ok()).collect::<Vec<_>>());
        let layer = if wildcard && !cors.allow_credentials { layer.allow_origin(Any) } else { layer.allow_origin(AllowOrigin::list(origins)) };
        let layer = if cors.allow_credentials { layer.allow_credentials(true) } else { layer };
        let layer = match cors.max_age { Some(secs) => layer.max_age(std::time::Duration::from_secs(secs)), None => layer };
        router = router.layer(layer);
    }
    if let Some(compression) = topo.compress {
        use tower_http::compression::predicate::{DefaultPredicate, Predicate, SizeAbove};
        use tower_http::compression::CompressionLevel;
        let level = match compression.compresslevel {
            n if n <= 3 => CompressionLevel::Fastest,
            n if n >= 7 => CompressionLevel::Best,
            _ => CompressionLevel::Default,
        };
        let predicate = SizeAbove::new(compression.minimum_size).and(DefaultPredicate::new());
        let layer = tower_http::compression::CompressionLayer::new()
            .gzip(true)
            .no_deflate()
            .no_br()
            .no_zstd()
            .quality(level)
            .compress_when(predicate);
        router = router.layer(layer);
    }
    // Host 校验：只允许白名单中的 Host 头，不匹配返回 400。挂在 HTTPS 重定向之内（先重定向，再校验 Host）。
    if let Some(trusted) = &topo.trusted_hosts {
        let allowed = trusted.allowed_hosts.clone();
        let layer = tower_http::validate_request::ValidateRequestHeaderLayer::custom(
            move |req: &mut Request| -> Result<(), Response<Body>> {
                let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
                if host_allowed(host, &allowed) {
                    Ok(())
                } else {
                    Err(Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(Body::from("Invalid host header\n"))
                        .unwrap())
                }
            },
        );
        router = router.layer(layer);
    }
    // HTTP → HTTPS 重定向：挂在最外层（CORS、压缩与业务逻辑之外），重定向发生在任何业务逻辑之前。
    if topo.https_redirect {
        router = router.layer(axum::middleware::from_fn(https_redirect_middleware));
    }
    router
}


/// 端点的分发：把 Axum 提取的路径参数转成 HashMap 放进 extensions，再调用 PyroxService。
async fn dispatch(st: RouteState, raw: RawPathParams, req: Request) -> Response<Body> {
    let params: HashMap<String, String> = raw.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let (mut parts, body) = req.into_parts();
    parts.extensions.insert(params);
    let svc = st.svc.clone();
    svc.handle(st, Request::from_parts(parts, body)).await
}

/// 路由的唯一目标是 WebSocket handler（``Upstream.websocket``）时返回它。
fn websocket_handler(route: &Route) -> Option<&Arc<pyrox_rt::PyCallable>> {
    let targets = &route.service.targets;
    if targets.len() != 1 {
        return None;
    }
    match &*targets[0].upstream {
        Upstream::Local(local) if local.websocket => Some(&local.handler),
        _ => None,
    }
}

/// WebSocket 连接已经升级：构造 Python 的 ``WebSocket`` 对象，调用 handler 并等它结束。
///
/// handler 由 ``compile_handler`` 编译：声明 ``socket: WebSocket`` 参数时，包装函数从请求上下文的
/// ``__websocket__`` 键取到 socket；引擎把同一个对象既作为位置参数传入，也放进上下文字典。
/// handler 返回或抛 ``WebSocketDisconnect`` 时发送 Close 帧并结束连接；其他异常按 500 的方式
/// 记录日志（连接没有 HTTP 状态码可以返回）。心跳与超时不在本轮范围内。
async fn handle_ws(st: RouteState, local: Arc<pyrox_rt::PyCallable>, socket: axum::extract::ws::WebSocket, raw: RawPathParams) {
    let path_params: HashMap<String, String> = raw.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let span = tracing::info_span!(
        "pyrox.upstream.local",
        otel.kind = "client",
        otel.name = "pyrox.websocket",
        route = %st.route.id
    );
    handle_ws_inner(local, socket, path_params).instrument(span).await
}

async fn handle_ws_inner(local: Arc<pyrox_rt::PyCallable>, socket: axum::extract::ws::WebSocket, path_params: HashMap<String, String>) {
    let traceparent = crate::telemetry::current_traceparent().unwrap_or_default();
    // 同一连接内共享的上下文字典：与 HTTP 请求的 ctx_state 同形（traceparent、__dep_cleanup__ 等）。
    // ``__websocket__`` 是 ``_step_websocket`` 读取 socket 的键。
    let built = Python::attach(|py| -> PyResult<(Py<PyDict>, Py<PyAny>, Py<PyAny>, crate::websocket::WebSocketCloser)> {
        let socket_obj = crate::websocket::WebSocket::new(socket);
        let closer = socket_obj.closer();
        let ws = socket_obj.into_py(py)?;
        let ctx = PyDict::new(py);
        ctx.set_item("traceparent", traceparent)?;
        ctx.set_item("__websocket__", &ws)?;
        let pp = PyDict::new(py);
        for (k, v) in &path_params {
            pp.set_item(k, v)?;
        }
        ctx.set_item("path_params", pp)?;
        let args = PyList::new(py, vec![ws.clone_ref(py).into_any()])?.unbind().into_any();
        Ok((ctx.unbind(), ws.into_any(), args, closer))
    });
    let (ctx_state, ws_obj, args, closer) = match built {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "构造 WebSocket 对象失败");
            return;
        }
    };
    let result = local.call_with_context_dict(args, Python::attach(|py| ctx_state.clone_ref(py))).await;
    let mut close_code: u16 = 1000;
    let mut close_reason = String::new();
    if let Err(e) = result {
        let (is_disconnect, websocket_exception) = Python::attach(|py| classify_ws_error(py, &e, ws_obj.bind(py)));
        if let Some((code, reason)) = websocket_exception {
            close_code = code;
            close_reason = reason;
        } else if !is_disconnect {
            // WebSocketDisconnect 是正常的结束方式（对端关闭后 handler 的 receive_* 抛出），不是错误。
            tracing::error!(error = %e, "WebSocket handler 抛出异常");
        }
    }
    // handler 结束：发送 Close 帧并关闭连接（默认 1000；WebSocketException 按指定 code/reason）。
    // 直接在 Rust 侧关闭：handler 返回后当前是 Tokio 工作线程，没有运行中的 Python 事件循环。
    closer.close(close_code, &close_reason).await;
}

/// 判断 WebSocket handler 抛出的异常类型：
/// - ``(true, None)``：对端关闭（``WebSocketDisconnect``），是正常结束；
/// - ``(false, Some((code, reason)))``：``WebSocketException``；accept 之前抛出按 1002，否则用给定 code/reason；
/// - ``(false, None)``：其他异常。
fn classify_ws_error(py: Python<'_>, err: &PyErr, ws_obj: &Bound<'_, PyAny>) -> (bool, Option<(u16, String)>) {
    let sig = match py.import("pyrox._signature") {
        Ok(m) => m,
        Err(_) => return (false, None),
    };
    if let Ok(cls) = sig.getattr("WebSocketDisconnect") {
        if err.matches(py, &cls).unwrap_or(false) {
            return (true, None);
        }
    }
    let Ok(cls) = sig.getattr("WebSocketException") else { return (false, None); };
    if !err.matches(py, &cls).unwrap_or(false) {
        return (false, None);
    }
    let value = err.value(py);
    let code: u16 = value.getattr("code").ok().and_then(|v| v.extract().ok()).unwrap_or(1000);
    let reason: String = value
        .getattr("reason")
        .ok()
        .and_then(|v| v.extract::<Option<String>>().ok())
        .flatten()
        .unwrap_or_default();
    // pyrox 的握手在 handler 运行前已经完成，无法真正拒绝握手：accept() 之前抛出按 1002 关闭。
    let accepted = ws_obj.getattr("accepted").and_then(|v| v.extract::<bool>()).unwrap_or(false);
    if accepted { (false, Some((code, reason))) } else { (false, Some((1002, String::new()))) }
}

#[cfg(test)]
mod static_path_tests {
    use super::static_relative_path;
    use crate::topology::StaticDir;
    use std::path::PathBuf;

    fn dir(strip_path: Option<&str>) -> StaticDir {
        StaticDir { directory: PathBuf::from("/web"), strip_path: strip_path.map(str::to_string) }
    }

    /// ``Route(path="/*", upstream=Upstream.static(directory))``：目录就是站点根，请求路径原样映射。
    #[test]
    fn unmounted_directory_maps_path_as_is() {
        let d = dir(None);
        assert_eq!(static_relative_path(&d, "/assets/app.js"), "assets/app.js");
        assert_eq!(static_relative_path(&d, "/"), "");
        assert_eq!(static_relative_path(&d, "/a/b/"), "a/b/");
    }

    /// ``app.mount("/static", StaticFiles(...))``：挂载点本身对应目录根，其下的路径去掉前缀。
    #[test]
    fn mounted_directory_strips_prefix() {
        let d = dir(Some("/static"));
        assert_eq!(static_relative_path(&d, "/static/css/app.css"), "css/app.css");
        assert_eq!(static_relative_path(&d, "/static"), "");
        assert_eq!(static_relative_path(&d, "/static/"), "");
        assert_eq!(static_relative_path(&d, "/static/a/b.html"), "a/b.html");
    }

    /// 前缀只在路径边界上剥离：``/staticfoo`` 不会变成 ``foo``。
    #[test]
    fn prefix_only_stripped_at_segment_boundary() {
        let d = dir(Some("/static"));
        assert_eq!(static_relative_path(&d, "/staticfoo/x"), "staticfoo/x");
    }
}

#[cfg(test)]
mod layer_tests {
    use super::{apply_header_overrides, host_allowed, normalize_host, HeaderOverrides};
    use hyper::http::{header, HeaderMap, HeaderValue};

    #[test]
    fn trusted_host_matching_rules() {
        let allowed: Vec<String> = vec!["api.example.com".into(), "*.example.com".into()];
        assert!(host_allowed("api.example.com", &allowed));
        assert!(host_allowed("API.Example.COM:8080", &allowed));
        assert!(host_allowed("a.example.com", &allowed));
        assert!(host_allowed("a.example.com:443", &allowed));
        assert!(!host_allowed("example.com", &allowed));
        assert!(!host_allowed("a.b.example.com", &allowed));
        assert!(!host_allowed("evil.com", &allowed));
        assert!(host_allowed("anything.test", &["*".to_string()]));
        assert_eq!(normalize_host("[::1]:8080"), "[::1]");
        assert_eq!(normalize_host("[::1]"), "[::1]");
    }

    #[test]
    fn header_overrides_delete_then_set() {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_static("a=1"));
        headers.insert(header::HOST, HeaderValue::from_static("pass-host"));
        let overrides = HeaderOverrides {
            set: vec![("X-Request-Id".into(), "abc".into()), ("Host".into(), "rewritten".into())],
            delete: vec!["Cookie".into(), "X-Absent".into()],
        };
        apply_header_overrides(&mut headers, &overrides).unwrap();
        assert!(!headers.contains_key(header::COOKIE));
        assert_eq!(headers.get("x-request-id").and_then(|v| v.to_str().ok()), Some("abc"));
        assert_eq!(headers.get(header::HOST).and_then(|v| v.to_str().ok()), Some("rewritten"));
    }
}
