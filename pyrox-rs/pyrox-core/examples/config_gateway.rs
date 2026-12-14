//! 阶段 2 的端到端验证程序：拓扑由 Python 声明式配置驱动，并支持热更新。
//!
//! 127.0.0.1:8081 是模拟的远程上游；127.0.0.1:8080 是 Pyrox 网关。
//! 配置位于 examples/project/config，业务代码位于 examples/project/app。

use axum::{extract::State, http::{header, HeaderMap}, response::{IntoResponse, Response}, Router};

async fn upstream(State(port): State<u16>, headers: HeaderMap) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    let traceparent = headers.get("traceparent").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    let body = format!(r#"{{"kind":"remote","port":{port},"host":"{host}","traceparent":"{traceparent}"}}"#);
    (axum::http::StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn main() {
    // 业务代码目录由 ConfigSource 加入 sys.path；pyrox 包安装在 .venv 中。
    let project = "/Users/chenzhongrun/projects/dspo/pyrox/spike";
    let engine = pyrox_core::Engine::new(project, "127.0.0.1:8080")
        .app_dir("examples/project/app")
        .config("examples/project/config", "gateway_config")
        .static_route(Router::new().route("/health", axum::routing::get(|| async { "ok" })));

    // 上游运行在独立的线程与运行时上；主线程之后会被 Python 事件循环占用。
    std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let app = Router::new().fallback(move |h: HeaderMap| async move { upstream(State(8081), h).await });
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 8081)).await.unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });

    engine.init_interpreter().expect("初始化解释器失败");
    let result = pyo3::Python::attach(|py| {
        pyrox_rt::run(py, engine.serve_config())
    });
    if let Err(e) = result {
        eprintln!("引擎退出: {e}");
        std::process::exit(1);
    }
}
