//! 读取 Python 声明式配置并转换为 [`Topology`]。
//!
//! 业务配置是一个 Python 模块，导出名为 `CONFIG` 的 `GatewayConfig` 对象。
//! 属性名与 `pyrox` 包中 `pyrox.config` 的 Pydantic 模型一一对应，校验由 Pydantic 在构造时完成。

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyList, PyModule};

use pyrox_rt::PyCallable;
use crate::topology::{Node, PassHost, Route, Service, Topology, Upstream};

/// 配置模块必须导出的变量名。
pub const CONFIG_VAR: &str = "CONFIG";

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

use std::path::PathBuf;

impl ConfigSource {
    /// 重新导入：由底座清理配置模块与业务模块的缓存并重新导入，第三方库不受影响。
    /// 必须在事件循环线程上调用。
    pub fn reload(&self, py: Python<'_>) -> PyResult<Topology> {
        let module = pyrox_rt::runtime::reload_modules(py, &self.app_dir, &self.config_dir, &self.module)?;
        let cfg = module.bind(py).getattr(CONFIG_VAR)?;
        self.read_config(py, &cfg)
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
        let cfg = module.getattr(CONFIG_VAR)?;
        self.read_config(py, &cfg)
    }

    /// 从配置对象中读出路由列表并转换为拓扑。
    fn read_config(&self, py: Python<'_>, cfg: &Bound<'_, PyAny>) -> PyResult<Topology> {
        let routes = cfg.getattr("routes")?;
        let mut out = Vec::new();
        for route in routes.cast::<PyList>()? {
            out.push(read_route(py, &route)?);
        }
        Ok(Topology::new(out))
    }
}

fn read_route(py: Python<'_>, route: &Bound<'_, PyAny>) -> PyResult<Route> {
    let mut paths: Vec<String> = route.getattr("paths")?.extract()?;
    let single: Option<String> = route.getattr("path")?.extract()?;
    if let Some(p) = single {
        paths.push(p);
    }
    let methods: Vec<String> = route.getattr("methods")?.extract()?;
    let methods: Vec<http::Method> = methods.iter().filter_map(|m| m.parse().ok()).collect();
    let priority: i32 = route.getattr("priority")?.extract()?;
    let service = read_service(py, &route.getattr("service")?)?;
    Ok(Route { id: format!("{}#{}", paths.first().cloned().unwrap_or_default(), priority), paths, methods, priority, service: Arc::new(service) })
}

fn read_service(py: Python<'_>, service: &Bound<'_, PyAny>) -> PyResult<Service> {
    let targets = service.getattr("targets")?;
    let mut builder = crate::topology::Service::new("from-config");
    for target in targets.cast::<PyList>()? {
        let weight: u32 = target.getattr("weight")?.extract()?;
        let upstream = read_upstream(py, &target.getattr("upstream")?)?;
        builder = builder.target(upstream, weight);
    }
    Ok(builder.build())
}

fn read_upstream(py: Python<'_>, upstream: &Bound<'_, PyAny>) -> PyResult<Upstream> {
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
        "local" => {
            let handler = upstream.getattr("handler")?;
            Ok(Upstream::local(PyCallable::new(py, handler)?))
        }
        other => Err(pyo3::exceptions::PyValueError::new_err(format!("未知的 Upstream kind: {other}"))),
    }
}
