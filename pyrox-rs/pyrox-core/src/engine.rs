//! 引擎的启动流程，bin 与 whl 两种入口共用。
//!
//! 顺序固定为：初始化解释器（bin 形态）→ 构建拓扑并加载 Python 模块 → 注册引擎的信号处理器 → 开始服务。
//! 信号处理器必须在业务模块加载之后注册，因为 `signal.signal` 只能在主线程调用，而业务依赖可能在导入时调用它。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{body::Body, http::Request, response::Response, Router};
use pyo3::prelude::*;
use pyrox_rt::{InterpreterPaths, Runtime, SdkRegistrar};

use crate::service::SharedPyroxService;
use crate::{PyroxService, Topology};

/// 构建拓扑的回调：在事件循环线程上执行，此时可以加载 Python 模块。
pub type TopologyBuilder = Box<dyn FnOnce(&Runtime, Python<'_>) -> PyResult<Topology> + Send>;

/// 引擎：持有一个 PyroxService，并提供两种入口共用的启动流程。
pub struct Engine {
    /// 包含 `.venv` 的目录，用于定位解释器。
    project_dir: PathBuf,
    /// 业务工程注册的原生 SDK：每个函数把一个模块加入 Python 的模块表。
    sdks: Vec<(String, SdkRegistrar)>,
    /// 配置来源；设置后由配置驱动拓扑并开启热更新。
    config: Option<crate::config::ConfigSource>,
    /// Python 业务模块所在的目录，会被加入 `sys.path`。
    app_dir: PathBuf,
    listen: String,
    static_routes: Router,
}

impl Engine {
    /// `project_dir` 需要包含 `.venv`；`listen` 形如 `127.0.0.1:8080`。
    pub fn new(project_dir: impl AsRef<Path>, listen: impl Into<String>) -> Self {
        Engine {
            project_dir: std::fs::canonicalize(project_dir.as_ref()).unwrap_or_else(|_| project_dir.as_ref().to_path_buf()),
            sdks: Vec::new(),
            config: None,
            app_dir: project_dir.as_ref().join("app"),
            listen: listen.into(),
            static_routes: Router::new(),
        }
    }

    /// 注册一个原生 SDK。`registrar` 通常就是 SDK 的 `#[pymodule]` 函数，
    /// 它把模块内容填充进一个新建的模块对象，引擎随后以 `module_name` 把这个对象
    /// 放入 `sys.modules`，业务代码即可 `import <module_name>`。须在 `serve` 之前调用。
    pub fn sdk(mut self, module_name: impl Into<String>, registrar: SdkRegistrar) -> Self {
        self.sdks.push((module_name.into(), registrar));
        self
    }

    /// 指定 Python 业务模块所在的目录。默认是项目目录下的 `app`。
    pub fn app_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.app_dir = dir.as_ref().to_path_buf();
        self
    }

    /// 加入不参与热更新的静态路由，它们不经过 Python 子框架。
    ///
    /// 这些路由优先于 Python 路由匹配。不要在其中设置 `fallback`：引擎会用 Python 服务
    /// 作为兜底，axum 的 `fallback_service` 是替换语义，自带的 fallback 会被静默覆盖。
    /// 需要提供静态文件时请用 [`Engine::static_dir`]。不要放入业务路由，它们不会随配置热更新。
    pub fn static_route(mut self, router: Router) -> Self {
        self.static_routes = self.static_routes.merge(router);
        self
    }

    /// 把一个目录作为前端静态资源提供服务：`index.html` 挂在 `prefix` 上，目录中的文件按相对路径提供。
    ///
    /// 用显式路由而不是 `ServeDir` 的 fallback，这样未命中的路径才会落到 Python 路由。
    /// `index.html` 不存在时什么也不做，只提供 API，便于先开发后端。
    pub fn static_dir(self, dir: impl AsRef<Path>, prefix: impl AsRef<str>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let prefix = prefix.as_ref().trim_end_matches('/');
        let prefix = if prefix == "/" { "" } else { prefix };
        if !dir.join("index.html").is_file() {
            return self;
        }
        let index = dir.join("index.html");
        // axum 要求路径以 "/" 开头；空前缀（如传入 "" 或 "/"）对应根路由。
        let index_route = if prefix.is_empty() { "/".to_string() } else { prefix.to_string() };
        let mut router = Router::new().route(&index_route, axum::routing::get_service(tower_http::services::ServeFile::new(&index)));
        // 目录下的其他文件：递归地按相对路径提供，排除 index.html 本身。
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            for path in files {
                if path.is_file() && path.file_name().map(|n| n != "index.html").unwrap_or(false) {
                    let rel = path.strip_prefix(&dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                    let route = format!("{prefix}/{rel}");
                    router = router.route(&route, axum::routing::get_service(tower_http::services::ServeFile::new(&path)));
                }
            }
        }
        // 子目录（例如 Vite 的 assets/）整体挂载。
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let route = format!("/{name}");
                    router = router.nest_service(&route, tower_http::services::ServeDir::new(&path));
                }
            }
        }
        self.static_route(router)
    }

    /// 用 Python 声明式配置驱动拓扑，并开启热更新。
    /// `config_dir` 是配置文件所在目录，`module` 是配置模块名，例如 `gateway_config`。
    pub fn config(mut self, config_dir: impl AsRef<Path>, module: impl Into<String>) -> Self {
        self.config = Some(crate::config::ConfigSource {
            config_dir: config_dir.as_ref().to_path_buf(),
            app_dir: self.app_dir.clone(),
            module: module.into(),
        });
        self
    }

    /// bin 形态：显式配置 PyConfig 初始化解释器。必须在任何 PyO3 调用之前执行。
    pub fn init_interpreter(&self) -> Result<(), String> {
        let paths = InterpreterPaths::from_venv(&self.project_dir.join(".venv"))?;
        pyrox_rt::interpreter::initialize(&paths)
    }

    /// 启动服务并阻塞直到收到停止信号、在途请求排空完毕。
    /// 必须作为 future 传给 `pyrox_rt::run` 或 `pyrox_rt::run_until_complete`，
    /// 也就是在事件循环线程上被驱动。
    pub async fn serve(self, build: TopologyBuilder) -> PyResult<()> {
        let (service, runtime) = Python::attach(|py| -> PyResult<(SharedPyroxService, Runtime)> {
            let rt = Runtime::new(py, &self.app_dir, &self.sdks)?;
            // 设置了配置来源时，初始拓扑来自 Python 配置；否则由调用方的构建器提供。
            let source = self.config.clone();
            let topology = match &source {
                Some(src) => src.load(py)?,
                None => build(&rt, py)?,
            };
            Ok((PyroxService::new(topology).shared(), rt))
        })?;
        self.run(service, runtime).await
    }

    /// 由 Python 声明式配置驱动拓扑并开启热更新。须先调用 [`Engine::config`]。
    pub async fn serve_config(self) -> PyResult<()> {
        if self.config.is_none() {
            return Err(pyo3::exceptions::PyRuntimeError::new_err("未设置配置来源，请先调用 Engine::config"));
        }
        self.serve(Box::new(|_, _| unreachable!("设置了配置来源时不会调用拓扑构建器"))).await
    }

    /// 用已构造好的服务启动监听，处理停止信号；有配置来源时同时开启热更新。
    async fn run(self, service: SharedPyroxService, runtime: Runtime) -> PyResult<()> {
        // 链路追踪：未设置导出器时 span 只存在于进程内，不影响服务。
        if let Err(e) = crate::telemetry::init("pyrox") {
            eprintln!("[telemetry] 初始化导出器失败，链路追踪未开启: {e}");
        }
        // 热更新只需要内部的句柄；service 本身随后被移入路由器。
        let svc_handle = service.0.clone();
        let app: Router = self
            .static_routes
            // Python 服务作为兜底：静态路由未命中的请求都交给它。
            // 注意 axum 的 fallback_service 是替换语义，静态路由自带的 fallback 会被覆盖；
            // 需要静态文件服务时请用 [`Engine::static_dir`]，它用显式路由而非 fallback。
            .fallback_service(service)
            // PyroxService 的错误类型是 Infallible，外层路由器不需要状态。
            .with_state(());

        let listener = tokio::net::TcpListener::bind(&self.listen).await?;
        eprintln!("pyrox 监听 http://{}", self.listen);
        // 信号在业务模块加载之后注册，保证后注册者生效。
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        eprintln!("引擎已接管 SIGTERM / SIGINT");
        // 热更新：监听配置目录与业务目录，变化后重新加载配置并原子替换拓扑。
        if let Some(source) = self.config.clone() {
            let svc = svc_handle.clone();
            let rt = Arc::new(runtime);
            let dirs = vec![source.config_dir.clone(), source.app_dir.clone()];
            let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(64);
            match crate::watch::watch_dirs(dirs, tx) {
                Ok(handle) => {
                    // 监听线程必须保持存活，把句柄交给一个永不结束的任务持有。
                    tokio::spawn(async move { std::future::pending::<()>().await; drop(handle) });
                }
                Err(e) => eprintln!("[watch] 无法监听目录，热更新未开启: {e}"),
            }
            tokio::spawn(async move {
                // 首次导入等启动期的文件写入不应触发重载，忽略监听开始后最初 500ms 内的事件。
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                while rx.try_recv().is_ok() {
                    let _ = ();
                }
                while let Some(()) = rx.recv().await {
                    // 200ms 防抖：合并编辑器保存时产生的连续事件。
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    while rx.try_recv().is_ok() {
                        let _ = ();
                    }
                    match reload_config(&rt, &svc, &source).await {
                        Ok(n) => eprintln!("[watch] 热更新成功，当前 {n} 条路由"),
                        Err(e) => eprintln!("[watch] 热更新失败，继续使用旧版本: {e}"),
                    }
                }
            });
        }

        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = sigterm.recv() => eprintln!("收到 SIGTERM，开始排空在途请求"),
                    _ = sigint.recv() => eprintln!("收到 SIGINT，开始排空在途请求"),
                }
            })
            .await?;
        eprintln!("在途请求已排空，服务器退出");
        Ok(())
    }
}

/// 便于在测试中构造发往 PyroxService 的请求。
#[allow(dead_code)]
fn _request(method: &str, uri: &str) -> Request<Body> {
    Request::builder().method(method).uri(uri).body(Body::empty()).unwrap()
}

/// 便于在测试中检查响应状态。
#[allow(dead_code)]
fn _status(resp: &Response<Body>) -> hyper::http::StatusCode {
    resp.status()
}

/// 重新加载配置并原子替换拓扑。成功后重新注册引擎的信号处理器：
/// 业务代码可能在加载期间调用 `signal.signal` 覆盖它们，后注册者生效。
async fn reload_config(
    rt: &Runtime,
    svc: &Arc<PyroxService>,
    source: &crate::config::ConfigSource,
) -> PyResult<usize> {
    // Topology 是 Rust 类型，不经过 Python 对象传递：用共享的槽位把结果带出事件循环线程。
    let slot: Arc<std::sync::Mutex<Option<PyResult<Topology>>>> = Arc::new(std::sync::Mutex::new(None));
    let slot_in = slot.clone();
    let source = source.clone();
    rt.submit(
        move |py| {
            let result = source.reload(py);
            *slot_in.lock().unwrap() = Some(result);
            Ok(py.None())
        },
        |py, obj| Ok(obj.is_none(py)),
    )
    .await?;
    let topology = slot.lock().unwrap().take().expect("重载结果未写入")?;
    let n = topology.routes.len();
    svc.replace(topology);
    // 保持新的 Signal 实例存活，否则它们被释放时处理器会被移除。
    std::mem::forget(tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?);
    std::mem::forget(tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?);
    Ok(n)
}
