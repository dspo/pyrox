//! 读取 Python 声明式配置并转换为 [`Topology`]。
//!
//! 业务配置是一个 Python 模块，导出名为 `CONFIG` 的 `GatewayConfig` 对象。
//! 属性名与 `pyrox` 包中 `pyrox.config` 的 Pydantic 模型一一对应，校验由 Pydantic 在构造时完成。

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyList, PyModule};

use crate::topology::{Node, PassHost, Route, Service, Topology, Upstream};
use pyo3::types::PyDict;
use pyrox_rt::PyCallable;

/// 配置模块必须导出的变量名。
pub const CONFIG_VAR: &str = "CONFIG";
/// 约定的应用变量名：`app = App()`，引擎据此发现路由。
pub const APP_VAR: &str = "app";

/// 配置加载所需的路径与模块名。
#[derive(Clone)]
pub struct ConfigSource {
    /// 配置文件所在目录，会被加入 `sys.path`。
    pub config_dir: PathBuf,
    /// 业务代码所在目录，会被加入 `sys.path`。
    pub app_dir: PathBuf,
    /// 配置模块名，例如 `gateway_config`。
    pub module: String,
}

use std::path::{Path, PathBuf};

impl ConfigSource {
    /// 重新导入：由底座清理配置模块与业务模块的缓存并重新导入，第三方库不受影响。
    /// 必须在事件循环线程上调用。
    pub fn reload(&self, py: Python<'_>) -> PyResult<Topology> {
        let module = pyrox_rt::runtime::reload_modules(py, &self.app_dir, &self.config_dir, &self.module)?;
        let cfg = module.bind(py).getattr(CONFIG_VAR)?;
        read_config(py, &cfg, &self.config_dir)
    }

    /// 首次导入：把目录加入 `sys.path` 后导入配置模块。
    pub fn load(&self, py: Python<'_>) -> PyResult<Topology> {
        let sys = py.import("sys")?;
        let path = sys.getattr("path")?;
        // 业务代码以包的形式导入（例如 `from app import handlers`），
        // 因此加入搜索路径的是业务目录的上级目录。
        let project_root = self.app_dir.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| self.app_dir.clone());
        path.call_method1("insert", (0, project_root.to_string_lossy().to_string()))?;
        path.call_method1("insert", (0, self.config_dir.to_string_lossy().to_string()))?;
        let module = PyModule::import(py, &self.module)?;
        // 优先读 CONFIG；没有时找 app（pyrox.http.App 实例），用它的路由构造配置。
        // 只写 handler 的工程不需要 gateway_config.py：app/handlers/__init__.py 中的 app 即可。
        let cfg = match module.getattr(CONFIG_VAR) {
            Ok(cfg) => cfg,
            Err(_) => {
                let app = module.getattr(APP_VAR).map_err(|_| {
                    pyo3::exceptions::PyValueError::new_err(format!(
                        "{} 中既没有 {} 也没有 {}：请定义 app = App() 或 CONFIG = GatewayConfig(...)",
                        self.module, CONFIG_VAR, APP_VAR
                    ))
                })?;
                let gateway = py.import("pyrox.http")?;
                let kwargs = PyDict::new(py);
                kwargs.set_item("routes", app.getattr("routes")?)?;
                // ``App(compress=True)`` 或 ``filters=[CompressionLayer(...)]``：把压缩配置一并交给 GatewayConfig。
                if let Ok(compress) = app.getattr("compress") {
                    kwargs.set_item("compress", compress)?;
                }
                if let Ok(cors) = app.getattr("cors") {
                    kwargs.set_item("cors", cors)?;
                }
                if let Ok(https_redirect) = app.getattr("https_redirect") {
                    kwargs.set_item("https_redirect", https_redirect)?;
                }
                if let Ok(trusted_hosts) = app.getattr("trusted_hosts") {
                    kwargs.set_item("trusted_hosts", trusted_hosts)?;
                }
                gateway.getattr("GatewayConfig")?.call((), Some(&kwargs))?
            }
        };
        read_config(py, &cfg, &self.config_dir)
    }
}

/// 从配置对象（``GatewayConfig``）中读出路由列表并转换为拓扑。
///
/// 静态目录的相对路径相对于 ``config_dir`` 解析；测试客户端直接传入内存中的配置对象时，
/// 由调用方给出这个目录（默认是进程当前目录）。
///
/// 须在持有一个可用 `TaskLocals`（事件循环）的上下文中调用：读取 handler 时会把它们绑定到
/// 该事件循环上。`ConfigSource::load` 与测试客户端的构造都满足这一点。
pub fn read_config(py: Python<'_>, cfg: &Bound<'_, PyAny>, config_dir: &Path) -> PyResult<Topology> {
    let routes = cfg.getattr("routes")?;
    let mut out = Vec::new();
    for route in routes.cast::<PyList>()? {
        out.push(read_route(py, &route, config_dir)?);
    }
    let global_filters = read_filters(py, &cfg.getattr("filters")?)?;
    let compress = read_compression(py, cfg)?;
    let cors = read_cors(py, cfg)?;
    let https_redirect = read_https_redirect(cfg)?;
    let trusted_hosts = read_trusted_hosts(cfg)?;
    Ok(Topology::new(out)
        .with_global_filters(global_filters)
        .with_compression(compress)
        .with_cors(cors)
        .with_https_redirect(https_redirect)
        .with_trusted_hosts(trusted_hosts))
}

/// 读取 ``GatewayConfig.https_redirect``：``HTTPSRedirectLayer()`` 或 ``True`` 为开启；None / False 关闭。
fn read_https_redirect(cfg: &Bound<'_, PyAny>) -> PyResult<bool> {
    let value = match cfg.getattr("https_redirect") {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if value.is_none() {
        return Ok(false);
    }
    if value.is_instance_of::<pyo3::types::PyBool>() {
        return value.extract::<bool>();
    }
    Ok(true)
}

/// 读取 ``GatewayConfig.trusted_hosts``（``TrustedHostLayer(allowed_hosts=[...])``）；None 时不开。
fn read_trusted_hosts(cfg: &Bound<'_, PyAny>) -> PyResult<Option<crate::topology::TrustedHosts>> {
    let value = match cfg.getattr("trusted_hosts") {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if value.is_none() {
        return Ok(None);
    }
    let mut allowed_hosts = Vec::new();
    for item in value.getattr("allowed_hosts")?.try_iter()? {
        allowed_hosts.push(item?.extract::<String>()?);
    }
    Ok(Some(crate::topology::TrustedHosts { allowed_hosts }))
}

/// 读取 ``GatewayConfig.compress``：``CompressionLayer(minimum_size=500, compresslevel=9)`` 或 ``True``。
/// 没有设置（None / False）时不开压缩。
fn read_compression(_py: Python<'_>, cfg: &Bound<'_, PyAny>) -> PyResult<Option<crate::topology::Compression>> {
    let compress = cfg.getattr("compress")?;
    if compress.is_none() {
        return Ok(None);
    }
    if compress.is_instance_of::<pyo3::types::PyBool>() {
        return Ok(if compress.extract::<bool>()? { Some(crate::topology::Compression { minimum_size: 500, compresslevel: 9 }) } else { None });
    }
    let minimum_size: u16 = compress.getattr("minimum_size")?.extract()?;
    let compresslevel: i32 = compress.getattr("compresslevel")?.extract()?;
    Ok(Some(crate::topology::Compression { minimum_size, compresslevel }))
}

fn read_route(py: Python<'_>, route: &Bound<'_, PyAny>, config_dir: &Path) -> PyResult<Route> {
    let mut paths: Vec<String> = route.getattr("paths")?.extract()?;
    let single: Option<String> = route.getattr("path")?.extract()?;
    if let Some(p) = single {
        paths.push(p);
    }
    let methods: Vec<String> = route.getattr("methods")?.extract()?;
    let methods: Vec<http::Method> = methods.iter().filter_map(|m| m.parse().ok()).collect();
    let priority: i32 = route.getattr("priority")?.extract()?;
    let status_code: u16 = route.getattr("status_code")?.extract()?;
    let response_validator = read_response_validator(py, route)?;
    let filters = read_filters(py, &route.getattr("filters")?)?;
    let service = read_service(py, &route.getattr("service")?, config_dir)?;
    Ok(Route { id: format!("{}#{}", paths.first().cloned().unwrap_or_default(), priority), paths, methods, priority, filters, service: Arc::new(service), status_code, response_validator })
}

fn read_service(py: Python<'_>, service: &Bound<'_, PyAny>, config_dir: &Path) -> PyResult<Service> {
    let targets = service.getattr("targets")?;
    let mut builder = crate::topology::Service::new("from-config");
    for target in targets.cast::<PyList>()? {
        let weight: u32 = target.getattr("weight")?.extract()?;
        let upstream = read_upstream(py, &target.getattr("upstream")?, config_dir)?;
        builder = builder.target(upstream, weight);
    }
    for f in read_filters(py, &service.getattr("filters")?)? {
        builder = builder.filter(f);
    }
    Ok(builder.build())
}

fn read_upstream(py: Python<'_>, upstream: &Bound<'_, PyAny>, config_dir: &Path) -> PyResult<Upstream> {
    let kind: String = upstream.getattr("kind")?.extract()?;
    match kind.as_str() {
        "remote" => {
            let mut nodes = Vec::new();
            for node in upstream.getattr("nodes")?.cast::<PyList>()? {
                let addr: String = node.getattr("addr")?.extract()?;
                let weight: u32 = node.getattr("weight")?.extract()?;
                let priority: i32 = node.getattr("priority")?.extract()?;
                nodes.push(Node { addr, weight, priority });
            }
            let pass_host: String = upstream.getattr("pass_host")?.extract()?;
            let upstream_host: Option<String> = upstream.getattr("upstream_host")?.extract()?;
            let pass_host = match pass_host.as_str() {
                "node" => PassHost::Node,
                "rewrite" => PassHost::Rewrite,
                _ => PassHost::Pass,
            };
            Ok(Upstream::remote_with(nodes, pass_host, upstream_host))
        }
        "static" => {
            let dir: String = upstream.getattr("directory")?.extract()?;
            // 相对路径相对于配置目录解析，让配置文件可以写 `Upstream.static("../web/dist")`。
            let directory = Path::new(&dir);
            let directory = if directory.is_absolute() { directory.to_path_buf() } else { config_dir.join(directory) };
            if !directory.is_dir() {
                return Err(pyo3::exceptions::PyValueError::new_err(format!("静态目录不存在: {}", directory.display())));
            }
            // 挂载前缀（`app.mount` 生成的路由）：请求路径先去掉它再映射到目录。
            let strip_path: Option<String> = upstream.getattr("strip_path")?.extract()?;
            match strip_path.filter(|p| !p.is_empty()) {
                Some(prefix) => Ok(Upstream::static_mounted(directory, prefix)),
                None => Ok(Upstream::static_dir(directory)),
            }
        }
        "local" => {
            let handler = upstream.getattr("handler")?;
            let websocket: bool = upstream.getattr("is_websocket")?.extract()?;
            let callable = PyCallable::new(py, handler)?;
            if websocket { Ok(Upstream::websocket(callable)) } else { Ok(Upstream::local(callable)) }
        }
        other => Err(pyo3::exceptions::PyValueError::new_err(format!("未知的 Upstream kind: {other}"))),
    }
}

/// 读取 Python 侧的过滤器列表：每个是 `pyrox.Filter(obj=..., priority=...)`。
/// 按阶段读取 obj 上的方法，绑定成 PyCallable；没有的方法为 None。
fn read_filters(py: Python<'_>, filters: &Bound<'_, PyAny>) -> PyResult<Vec<crate::topology::Filter>> {
    let mut out = Vec::new();
    for f in filters.cast::<PyList>()? {
        let obj: Bound<'_, PyAny> = f.getattr("obj")?;
        let name: String = f.getattr("name")?.extract()?;
        let priority: i32 = f.getattr("priority")?.extract()?;
        let mut hooks = crate::topology::PyHooks::default();
        for (phase, slot) in [
            ("rewrite", &mut hooks.rewrite as *mut Option<PyCallable>),
            ("access", &mut hooks.access as *mut Option<PyCallable>),
            ("balancer", &mut hooks.balancer as *mut Option<PyCallable>),
            ("header_filter", &mut hooks.header_filter as *mut Option<PyCallable>),
            ("body_filter", &mut hooks.body_filter as *mut Option<PyCallable>),
            ("log", &mut hooks.log as *mut Option<PyCallable>),
        ] {
            if let Ok(method) = obj.getattr(phase) {
                if method.is_callable() {
                    // SAFETY: 每个 slot 指向 hooks 中不同的字段，互不重叠。
                    unsafe { *slot = Some(PyCallable::new(py, method)?) };
                }
            }
        }
        out.push(crate::topology::Filter { name, priority, hooks });
    }
    Ok(out)
}


/// 读取 `route.response_validator()`：有 `response_model` 时是校验函数，否则为 None。
fn read_response_validator(py: Python<'_>, route: &Bound<'_, PyAny>) -> PyResult<Option<PyCallable>> {
    let validator = route.call_method0("response_validator")?;
    if validator.is_none() {
        return Ok(None);
    }
    Ok(Some(PyCallable::new(py, validator)?))
}


/// 读取 ``GatewayConfig.cors``（``CorsLayer`` 配置描述符）；None 时不开。
fn read_cors(_py: Python<'_>, cfg: &Bound<'_, PyAny>) -> PyResult<Option<crate::topology::Cors>> {
    let cors = cfg.getattr("cors")?;
    if cors.is_none() {
        return Ok(None);
    }
    let list = |attr: &str| -> PyResult<Vec<String>> {
        let mut out = Vec::new();
        for item in cors.getattr(attr)?.try_iter()? {
            out.push(item?.extract::<String>()?);
        }
        Ok(out)
    };
    Ok(Some(crate::topology::Cors {
        allow_origins: list("allow_origins")?,
        allow_methods: list("allow_methods")?,
        allow_headers: list("allow_headers")?,
        allow_credentials: cors.getattr("allow_credentials")?.extract()?,
        expose_headers: list("expose_headers")?,
        max_age: cors.getattr("max_age")?.extract()?,
    }))
}
