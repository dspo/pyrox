//! 进程内测试客户端：把一个 HTTP 请求直接分发给引擎，不绑定端口、不经过网络。
//!
//! 分发走与真实请求完全相同的路径：构造 `axum` 的 `Request` 后交给 `PyroxService` 的路由器
//! （`router.oneshot`），依次经过 Axum 路由匹配、过滤器、依赖注入、handler、`response_model`、
//! 异常处理器、CORS 与压缩层，再把 `Response<Body>` 读成 `(status, headers, body)`。
//!
//! 拓扑只在构造时加载一次，后续请求复用同一份 `PyroxService`；热重载不参与测试客户端。

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use hyper::http::Request;
use pyo3::exceptions::{PyNotImplementedError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;

use crate::config::{read_config, ConfigSource};
use crate::service::{build_service, PyroxService};
use crate::topology::{Topology, Upstream};

/// 请求来自进程内测试客户端。分发路径据此把不支持的能力（remote 上游）报告给测试侧，
/// 而不是真的发起网络连接。
#[derive(Clone)]
pub(crate) struct TestClientMarker {
    pub remote: Arc<AtomicBool>,
}

/// 分发失败的原因；转换成对应的 Python 异常。
enum RequestError {
    /// 请求本身不合法（URL、请求头）。
    BadRequest(String),
    /// 测试客户端第一版不支持的能力（remote 上游、WebSocket）。
    NotImplemented(String),
    /// 引擎内部错误。
    Runtime(String),
}

impl RequestError {
    fn into_pyerr(self) -> PyErr {
        match self {
            RequestError::BadRequest(msg) => PyValueError::new_err(msg),
            RequestError::NotImplemented(msg) => PyNotImplementedError::new_err(msg),
            RequestError::Runtime(msg) => PyRuntimeError::new_err(msg),
        }
    }
}

/// 进程内测试客户端（`pyrox_core.Client`）：缓存一份拓扑与路由器，`dispatch` 同步分发请求。
///
/// 由 `pyrox.testing.Client` 封装，业务测试不直接使用。`event_loop` 是运行在独立线程上的
/// asyncio 事件循环：handler 的协程在它上面执行；`dispatch` 在调用线程上阻塞等待结果。
#[pyclass(name = "Client")]
pub struct EngineClient {
    topology: Arc<Topology>,
    service: Arc<PyroxService>,
}

#[pymethods]
impl EngineClient {
    /// 加载拓扑并构造客户端。`config` 是 `GatewayConfig` 对象；`config_dir` 用于解析静态目录的
    /// 相对路径（缺省为进程当前目录）；`event_loop` 是 handler 协程运行的事件循环。
    #[new]
    #[pyo3(signature = (config, config_dir=None, event_loop=None))]
    fn new(
        py: Python<'_>,
        config: Py<PyAny>,
        config_dir: Option<String>,
        event_loop: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let dir = match config_dir {
            Some(d) => PathBuf::from(d),
            None => std::env::current_dir().map_err(|e| PyRuntimeError::new_err(format!("无法获取当前目录: {e}")))?,
        };
        // 拓扑加载需要知道 Python 事件循环（handler 的协程要投递到它上面），但导入业务模块
        // 应发生在调用方线程（通常是主线程）：`signal.signal` 等 API 只允许在主线程调用。
        // 把事件循环的 TaskLocals 放进 tokio task-local 作用域，再在调用线程上同步执行加载。
        let locals = match event_loop {
            Some(lo) => pyo3_async_runtimes::TaskLocals::new(lo).copy_context(py)?,
            None => pyo3_async_runtimes::tokio::get_current_locals(py)?,
        };
        let topology = pyo3_async_runtimes::tokio::get_runtime().block_on(pyo3_async_runtimes::tokio::scope(
            locals,
            async move {
                Python::attach(|py| {
                    // handler 运行期通过 pyrox_host 读写请求上下文与跨请求状态；测试进程里没有
                    // Engine::serve 的初始化流程，这里补上（幂等，多个 Client 共享同一个宿主模块）。
                    pyrox_rt::runtime::install_host_module(py)?;
                    read_config(py, config.bind(py), &dir)
                })
            },
        ))?;
        let service = build_service(topology.clone());
        Ok(Self { topology: Arc::new(topology), service })
    }

    /// 分发一个请求，返回 `(status_code, headers, body_bytes)`。
    ///
    /// `headers` 是 `[(name, value)]` 列表，两者都保留重复项（例如多条 `Set-Cookie`）。
    /// `url` 是完整 URL（含 scheme、host 与查询串）。同步调用，内部阻塞等待响应。
    #[pyo3(signature = (method, url, headers=None, body=None))]
    fn dispatch(
        &self,
        py: Python<'_>,
        method: &str,
        url: &str,
        headers: Option<Vec<(String, String)>>,
        body: Option<Vec<u8>>,
    ) -> PyResult<(u16, Vec<(String, String)>, Vec<u8>)> {
        let service = self.service.clone();
        let topology = self.topology.clone();
        let method = method.to_ascii_uppercase();
        let url = url.to_string();
        let headers = headers.unwrap_or_default();
        let body = body.unwrap_or_default();
        // 阻塞等待 Tokio 运行时完成整条分发链路：必须释放 GIL，事件循环线程上的 Python
        // handler 才能取到 GIL 执行。
        py.detach(move || {
            pyo3_async_runtimes::tokio::get_runtime()
                .block_on(execute(service, topology, method, url, headers, body))
                .map_err(RequestError::into_pyerr)
        })
    }
}

/// 一次性分发：按配置模块加载拓扑并执行一个请求，不缓存拓扑（多次请求请用 `Client`）。
///
/// 参数与 `serve` 同形：`event_loop` 是调用方创建的 asyncio 事件循环，`project_dir` 是项目根，
/// `config_dir`、`module` 相对项目根。返回 `(status_code, headers, body_bytes)`。
#[pyfunction]
#[pyo3(signature = (event_loop, project_dir, config_dir, module, method, path, headers, body))]
#[allow(clippy::too_many_arguments)]
pub fn dispatch(
    event_loop: Bound<'_, PyAny>,
    project_dir: &str,
    config_dir: &str,
    module: &str,
    method: &str,
    path: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> PyResult<(u16, Vec<(String, String)>, Vec<u8>)> {
    let project = PathBuf::from(project_dir);
    let source = ConfigSource {
        config_dir: project.join(config_dir),
        app_dir: project.join("app"),
        module: module.to_string(),
    };
    let method = method.to_ascii_uppercase();
    // 路径参数是 URL 路径（可带查询串）；也接受完整 URL。
    let url = if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if path.starts_with('/') {
        format!("http://localhost{path}")
    } else {
        format!("http://localhost/{path}")
    };

    // Topology 是 Rust 类型，不经过 Python 对象传递：用共享槽位把结果带出事件循环线程。
    type Outcome = PyResult<(u16, Vec<(String, String)>, Vec<u8>)>;
    let slot: Arc<std::sync::Mutex<Option<Outcome>>> = Arc::new(std::sync::Mutex::new(None));
    let slot_in = slot.clone();
    let fut = async move {
        let outcome = match Python::attach(|py| {
            pyrox_rt::runtime::install_host_module(py)?;
            source.load(py)
        }) {
            Ok(topology) => {
                let topology = Arc::new(topology);
                let service = build_service((*topology).clone());
                execute(service, topology, method, url, headers, body)
                    .await
                    .map_err(RequestError::into_pyerr)
            }
            Err(e) => Err(e),
        };
        *slot_in.lock().unwrap() = Some(outcome);
        Ok(())
    };
    pyrox_rt::run_until_complete(event_loop, fut)?;
    let outcome = slot.lock().unwrap().take().expect("dispatch 结果未写入");
    outcome
}

/// 把请求送进引擎并读回响应。与 `PyroxService::handle` 共用同一套分发路径。
async fn execute(
    service: Arc<PyroxService>,
    topology: Arc<Topology>,
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), RequestError> {
    let uri: hyper::Uri = url.parse().map_err(|e| RequestError::BadRequest(format!("无效的 URL {url}: {e}")))?;
    if websocket_route_matches(&topology, &method, uri.path()) {
        return Err(RequestError::NotImplemented("测试客户端第一版不支持 WebSocket 路由".to_string()));
    }
    let mut header_pairs = headers;
    // Host 头缺失时用 URL 的 authority 补上：Request 代理对象依赖它得到 host / base_url。
    if !header_pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        if let Some(authority) = uri.authority() {
            header_pairs.push(("host".to_string(), authority.as_str().to_string()));
        }
    }
    let mut builder = Request::builder().method(method.as_str()).uri(uri);
    for (name, value) in header_pairs {
        let header_name = hyper::http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| RequestError::BadRequest(format!("无效的请求头名称 {name:?}: {e}")))?;
        let header_value = hyper::http::HeaderValue::from_str(&value)
            .map_err(|e| RequestError::BadRequest(format!("无效的请求头值 {name:?}: {e}")))?;
        builder = builder.header(header_name, header_value);
    }
    let remote = Arc::new(AtomicBool::new(false));
    let mut req = builder
        .body(Body::from(body))
        .map_err(|e| RequestError::BadRequest(format!("构造请求失败: {e}")))?;
    req.extensions_mut().insert(TestClientMarker { remote: remote.clone() });

    // 与真实请求相同的入口：Axum Router 匹配 + Layer（CORS/压缩）→ PyroxService::handle。
    let router = service.router();
    let resp = tower::ServiceExt::oneshot(router, req)
        .await
        .unwrap_or_else(|infallible: Infallible| match infallible {});
    if remote.load(Ordering::SeqCst) {
        return Err(RequestError::NotImplemented(format!("测试客户端第一版不支持远程上游（remote upstream）：{method} {url}")));
    }
    let status = resp.status().as_u16();
    // 保留重复的响应头（例如多条 Set-Cookie）：逐对输出，不合并进字典。
    let response_headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("").to_string()))
        .collect();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .map_err(|e| RequestError::Runtime(format!("读取响应体失败: {e}")))?;
    Ok((status, response_headers, body.to_vec()))
}

/// 路由的唯一目标（或任一目标）是 WebSocket handler，且方法、路径与请求吻合。
fn websocket_route_matches(topology: &Topology, method: &str, path: &str) -> bool {
    topology.routes.iter().any(|route| {
        let method_ok = route.methods.is_empty() || route.methods.iter().any(|m| m.as_str().eq_ignore_ascii_case(method));
        if !method_ok || !route.paths.iter().any(|pattern| path_matches(pattern, path)) {
            return false;
        }
        route.service.targets.iter().any(|target| matches!(&*target.upstream, Upstream::Local(local) if local.websocket))
    })
}

/// 判断请求路径是否匹配 Python 声明的路径模式：支持 `{name}` 段参数与末尾 `*` 通配。
/// 只用于在分发前拦截 WebSocket 路由，不参与正常请求的路由匹配（那是 Axum 的职责）。
fn path_matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i < pat.len() {
        let p = pat[i];
        if p == "*" || (p.starts_with("{*") && p.ends_with('}')) {
            return true;
        }
        if i >= segs.len() {
            return false;
        }
        let is_param = p.starts_with('{') && p.ends_with('}');
        if !is_param && p != segs[i] {
            return false;
        }
        i += 1;
    }
    i == segs.len()
}

#[cfg(test)]
mod tests {
    use super::path_matches;

    #[test]
    fn exact_param_and_wildcard_paths() {
        assert!(path_matches("/ws", "/ws"));
        assert!(path_matches("/ws/{room}", "/ws/abc"));
        assert!(!path_matches("/ws/{room}", "/ws/abc/def"));
        assert!(path_matches("/ws/*", "/ws/a/b"));
        assert!(path_matches("/ws/*", "/ws"));
        assert!(!path_matches("/ws", "/wsx"));
    }
}