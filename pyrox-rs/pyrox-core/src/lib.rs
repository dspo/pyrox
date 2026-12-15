//! Pyrox 引擎。
//!
//! 两层结构：外层是调用方自己构建的 `axum::Router`（静态路由，不参与热更新）；
//! 内层是 [`service::PyroxService`]（Tower Service），通过 `fallback_service` 挂载，
//! 按 [`topology`] 中的 Route → Service → Upstream 分发请求。

pub mod client;
pub mod config;
pub mod engine;
pub mod python_entry;
pub mod request;
pub mod service;
pub mod telemetry;
pub mod topology;
pub mod watch;
pub mod websocket;

pub use config::{ConfigSource, CONFIG_VAR};
pub use engine::{Engine, TopologyBuilder};

pub use service::{PyroxService, SharedPyroxService};

pub use topology::{Node, PassHost, RemoteCluster, Route, Service, Topology, Upstream};

pub use watch::watch_dirs;

pub use request::Request;
pub use pyrox_rt::{InterpreterPaths, PyCallable, Runtime, SdkRegistrar};
pub use python_entry::serve as python_serve;


/// whl 形态：让 pyrox-core 自身可以作为 Python 扩展模块导入，
/// 供纯 Python 工程通过 `python -m pyrox` 使用预编译的引擎。
#[cfg(feature = "whl")]
use pyo3::prelude::*;

#[cfg(feature = "whl")]
#[pymodule(name = "pyrox_core")]
fn pyrox_core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    #[pyfunction]
    fn serve<'py>(
        event_loop: Bound<'py, PyAny>,
        project_dir: &str,
        config_dir: &str,
        module: &str,
        listen: &str,
    ) -> PyResult<()> {
        python_entry::serve_str(event_loop, project_dir, config_dir, module, listen)
    }
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    // 进程内测试客户端：一次加载拓扑、多次 dispatch；`dispatch` 是一次性入口。
    m.add_function(wrap_pyfunction!(crate::client::dispatch, m)?)?;
    m.add_class::<crate::client::EngineClient>()?;
    // multipart 上传的文件对象；Python 侧 `from pyrox_core import UploadFile` 用于类型注解。
    m.add_class::<crate::request::UploadFile>()?;
    Ok(())
}
