//! Pyrox spike 引擎核心：bin 与 whl 两种形态共用。
//!
//! 两层结构：
//! - 外层是普通的 axum::Router，启动时构建一次，不参与热更新。
//! - 内层是 PyroxService（Tower Service），通过 fallback_service 挂载，拓扑由 ArcSwap 保存。

pub mod engine;
pub mod interpreter;

use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::{body::Body, extract::State, http::Request, response::Response, routing::{get, post}, Router};
use pyo3::prelude::*;

use engine::{Arg, PyHandler, PyroxService};

pub fn resolve_paths(project_dir: &Path) -> Result<interpreter::InterpreterPaths, String> {
    interpreter::InterpreterPaths::from_venv(&project_dir.join(".venv"))
}

/// 在工作线程上构造参数后调用 Python handler。
fn call_json(handler: Arc<PyHandler>, func: &str, arg: Arg<'_>) -> impl std::future::Future<Output = Response> + Send {
    let args = Python::attach(|py| arg.into_py(py));
    let func = func.to_string();
    async move {
        match handler.call(&func, args).await {
            Ok(s) => axum::response::Response::builder().header("content-type", "application/json").body(Body::from(s)).unwrap(),
            Err(e) => axum::response::Response::builder().status(502).body(Body::from(e)).unwrap(),
        }
    }
}

#[derive(Clone)]
struct AppState {
    service: Arc<ArcSwap<PyroxService>>,
}

/// 进入动态子框架的请求：按“函数名/参数”分发到同名 Python handler。
/// 真实实现中这一步由 Python 声明的拓扑决定；spike 中用固定映射简化。
async fn pyrox_dispatch(State(state): State<AppState>, req: Request<Body>) -> Response {
    let path = req.uri().path().trim_start_matches('/');
    let (func, rest) = match path.split_once('/') {
        Some((f, r)) => (f, Some(r)),
        None => (path, None),
    };
    let handler = state.service.load_full().handler();
    let arg = match (func, rest) {
        ("cpu_bound", Some(n)) => Arg::Int(n.parse().unwrap_or(1_000_000)),
        ("slow", Some(s)) | ("slow_version", Some(s)) => Arg::PyFloat(s.parse().unwrap_or(1.0)),
        ("io_bound", _) => Arg::Str("req"),
        ("state_put", Some(spec)) => match spec.split_once(':') {
            Some((k, kind)) => Arg::StrStr(k, kind),
            None => Arg::StrStr(spec, "dict"),
        },
        ("state_read", Some(k)) => Arg::Str(k),
        _ => Arg::None,
    };
    call_json(handler, func, arg).await
}

async fn rust() -> &'static str {
    "{\"kind\":\"rust\"}"
}

async fn health() -> &'static str {
    "ok"
}

/// 手动触发热重载的端点，便于测试。
async fn reload(State(state): State<AppState>) -> String {
    state.service.load_full().reload().await
}

/// 监听 app 目录，文件变化后 200ms 防抖触发热重载。
async fn watch_app_dir(service: Arc<ArcSwap<PyroxService>>) {
    use notify::Watcher;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(64);
    // 监听器在自己的线程上存活；它只负责发信号，重载由异步侧提交到事件循环线程执行。
    let _watcher_thread = std::thread::spawn(move || {
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if ev.kind.is_modify() || ev.kind.is_create() {
                    let _ = tx.try_send(());
                }
            }
        })
        .expect("创建文件监听器失败");
        watcher.watch(Path::new("app"), notify::RecursiveMode::NonRecursive).expect("监听 app 目录失败");
        // 让线程阻塞，保持监听器存活。
        loop {
            std::thread::park();
        }
    });
    let _ = _watcher_thread;
    while let Some(()) = rx.recv().await {
        // 200ms 防抖：合并编辑器保存时产生的连续事件。
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        while rx.try_recv().is_ok() {}
        let msg = service.load_full().reload().await;
        eprintln!("[watch] {msg}");
    }
}

/// 启动引擎。必须作为 future 传给 `pyo3_async_runtimes::tokio::run`。
pub async fn run(project_dir: &str) -> PyResult<()> {
    let project = Path::new(project_dir);
    let service = Python::attach(|py| -> PyResult<Arc<ArcSwap<PyroxService>>> {
        let svc = PyroxService::new(py, &project.join("runtime"), "handlers")?;
        eprintln!("persistent_state 初始条目数: {}", engine::state_len(py)?);
        Ok(Arc::new(ArcSwap::from_pointee(svc)))
    })?;

    let state = AppState { service: service.clone() };
    let state_for_fallback = state.clone();

    // 外层：静态路由，启动时构建一次；未命中的请求进入 fallback_service。
    let router: Router<()> = Router::new()
        .route("/rust", get(rust))
        .route("/health", get(health))
        .route("/_pyrox/reload", post(reload))
        .fallback_service(tower::service_fn(move |req: Request<Body>| {
            let state = state_for_fallback.clone();
            async move { Ok::<_, std::convert::Infallible>(pyrox_dispatch(State(state), req).await) }
        }))
        .with_state(state);

    tokio::spawn(watch_app_dir(service.clone()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    eprintln!("pyrox-spike 监听 http://127.0.0.1:8080");
    eprintln!("  静态：/rust /health  POST /_pyrox/reload");
    eprintln!("  动态：/io_bound /cpu_bound/2000000 /who_runs_me /version /state_put/k:dict|numpy|token /state_read/k /slow_version/2");
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            // 信号顺序：解释器已初始化、业务模块已加载，此刻才注册引擎的处理器。
            let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
            eprintln!("引擎已接管 SIGTERM / SIGINT");
            tokio::select! {
                _ = sigterm.recv() => eprintln!("收到 SIGTERM，开始排空在途请求"),
                _ = sigint.recv() => eprintln!("收到 SIGINT，开始排空在途请求"),
            }
        })
        .await?;
    eprintln!("在途请求已排空，服务器退出");
    Ok(())
}

/// whl 形态的入口：由 `python -m pyrox_spike` 调用。
///
/// 此时解释器已由 python 启动，`serve()` 在主线程上被调用。这里在当前线程上驱动
/// 传入的事件循环，直到引擎完成优雅排空；与 bin 形态运行的是同一个 `run`。
#[cfg(feature = "whl")]
#[pyfunction]
fn serve<'py>(_py: Python<'py>, event_loop: Bound<'py, PyAny>, project_dir: &str) -> PyResult<()> {
    let project_dir = std::path::Path::new(project_dir);
    let project_dir = std::fs::canonicalize(project_dir).map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    let project_dir = project_dir.to_string_lossy().into_owned();
    // 路径与信号规则同 bin 形态：解释器已初始化，这里只需要加载业务模块并注册处理器。
    pyo3_async_runtimes::tokio::run_until_complete(event_loop, async move { run(&project_dir).await })
}

#[cfg(feature = "whl")]
#[pymodule(name = "_native")]
fn pyrox_spike(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    Ok(())
}
