//! 把 Axum 请求桥接到 async Python handler，并支持热重载。
//!
//! 线程模型（已由 spike 验证）：
//! - Python 事件循环独占调用 `tokio::run` 的线程，所有 Python 代码都在该线程上执行。
//! - Axum 的请求任务运行在 Tokio 的工作线程上；调用 Python 时先用 `scope` 绑定事件循环，再 `into_future`。
//! - 热重载必须提交到事件循环线程执行：`signal.signal` 等 API 只允许在主线程调用。

use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat, PyInt, PyList, PyModule, PyString, PyTuple};
use pyo3_async_runtimes::tokio;
use pyo3_async_runtimes::TaskLocals;

type PyObject = Py<PyAny>;

/// 一个已加载的 Python 模块，可在多个 Tokio 工作线程上并发调用。
pub struct PyHandler {
    module: Py<PyModule>,
    locals: Arc<TaskLocals>,
}

impl PyHandler {
    /// 导入模块。必须在事件循环线程上调用，此时才能取得运行中的事件循环。
    pub fn load(py: Python<'_>, module: &str) -> PyResult<Self> {
        let module = PyModule::import(py, module)?.unbind();
        let locals = tokio::get_current_locals(py)?;
        Ok(Self { module, locals: Arc::new(locals) })
    }

    fn from_module(module: Py<PyModule>, locals: Arc<TaskLocals>) -> Self {
        Self { module, locals }
    }

    /// 调用模块中的 async 函数并等待结果，返回 JSON 字符串。
    pub async fn call(&self, func: &str, args: PyObject) -> Result<String, String> {
        // scope 要求 future 拥有 'static 生命周期：先在工作线程上取得引用副本，再移入。
        let func = func.to_string();
        let module = Python::attach(|py| self.module.clone_ref(py));
        let locals = self.locals.clone();
        tokio::scope((*locals).clone(), async move {
            Python::attach(|py| {
                // 位置参数列表须先转为元组，pyo3 才会把它展开为多个位置参数。
                let tuple: Bound<PyTuple> = args.bind(py).cast::<PyList>()?.to_tuple();
                let coro = module.bind(py).getattr(&func)?.call(tuple, None)?;
                Ok::<_, PyErr>(tokio::into_future(coro)?)
            })
        })
        .await
        .map_err(|e| format!("创建协程失败: {e}"))?
        .await
        .map_err(|e| format!("handler 执行失败: {e}"))
        .and_then(|obj| {
            Python::attach(|py| {
                let json = py.import("json")?;
                let s: String = json.call_method1("dumps", (obj.bind(py),))?.extract()?;
                PyResult::Ok(s)
            })
            .map_err(|e| format!("序列化结果失败: {e}"))
        })
    }
}

/// 创建随 future 移动的位置参数列表。须在持有 GIL 时调用。
pub enum Arg<'a> {
    None,
    Int(i64),
    Str(&'a str),
    PyFloat(f64),
    StrFloat(&'a str, f64),
    StrStr(&'a str, &'a str),
}

impl<'a> Arg<'a> {
    pub fn into_py(self, py: Python<'_>) -> PyObject {
        let list = PyList::empty(py);
        match self {
            Arg::None => {}
            Arg::Int(n) => { list.append(PyInt::new(py, n)).unwrap(); }
            Arg::Str(s) => { list.append(PyString::new(py, s)).unwrap(); }
            Arg::PyFloat(f) => { list.append(PyFloat::new(py, f)).unwrap(); }
            Arg::StrFloat(s, f) => {
                list.append(PyString::new(py, s)).unwrap();
                list.append(PyFloat::new(py, f)).unwrap();
            }
            Arg::StrStr(a, b) => {
                list.append(PyString::new(py, a)).unwrap();
                list.append(PyString::new(py, b)).unwrap();
            }
        }
        list.unbind().into_any()
    }
}

/// Pyrox 动态子框架：一个 Tower Service，内部用 ArcSwap 保存当前版本的 handler。
/// 外层的 axum::Router 通过 fallback_service 引用它；热更新只替换这里的快照。
pub struct PyroxService {
    current: ArcSwap<PyHandler>,
    locals: Arc<TaskLocals>,
    host: Py<PyModule>,
    module_name: String,
}

impl PyroxService {
    /// 启动时加载。必须在事件循环线程上调用。
    pub fn new(py: Python<'_>, runtime_dir: &Path, module_name: &str) -> PyResult<Self> {
        let sys = py.import("sys")?;
        let path = sys.getattr("path")?;
        // 业务模块位于 app 目录，宿主模块位于 runtime 目录，两者都加入搜索路径。
        let app_dir = runtime_dir.parent().unwrap().join("app");
        path.call_method1("insert", (0, app_dir.to_string_lossy().to_string()))?;
        path.call_method1("insert", (0, runtime_dir.to_string_lossy().to_string()))?;
        let handler = PyHandler::load(py, module_name)?;
        let locals = handler.locals.clone();
        let host = PyModule::import(py, "pyrox_host")?.unbind();
        Ok(Self { current: ArcSwap::from_pointee(handler), locals, host, module_name: module_name.to_string() })
    }

    /// 取得当前版本的 handler。返回的 Arc 保证在请求期间该版本不会被释放。
    pub fn handler(&self) -> Arc<PyHandler> {
        self.current.load_full()
    }

    /// 热重载：把重新导入提交到事件循环线程执行，成功后原子替换快照。
    /// 失败时不替换，线上继续使用旧版本。
    pub async fn reload(&self) -> String {
        let name = self.module_name.clone();
        let name_for_log = name.clone();
        let host = Python::attach(|py| self.host.clone_ref(py));
        let locals = self.locals.clone();
        // 在工作线程上创建协程并提交给事件循环，再等待其结果。
        let fut = tokio::scope((*locals).clone(), async move {
            let locals = locals;
            Python::attach(|py| -> PyResult<_> {
                let coro = host.bind(py).call_method1("reload", (&name,))?;
                // 直接把协程提交到 locals 指定的事件循环，不依赖当前线程。
                Ok(pyo3_async_runtimes::into_future_with_locals(&locals, coro)?)
            })
        })
        .await;
        let obj = match fut {
            Ok(f) => f.await,
            Err(e) => return format!("热重载失败（提交任务时出错）: {e}"),
        };
        match obj {
            Ok(obj) => match Python::attach(|py| -> PyResult<PyHandler> {
                let module: Bound<PyModule> = obj.bind(py).cast()?.clone();
                Ok(PyHandler::from_module(module.unbind(), self.locals.clone()))
            }) {
                Ok(new) => {
                    self.current.store(Arc::new(new));
                    format!("热重载成功：模块 {name_for_log} 已重新导入并替换")
                }
                Err(e) => format!("热重载失败（返回的不是模块）: {e}"),
            },
            Err(e) => format!("热重载失败（新版本加载出错，继续使用旧版本）: {e}"),
        }
    }
}

/// 读取 persistent_state 的条目数。
pub fn state_len(py: Python<'_>) -> PyResult<usize> {
    let host = py.import("pyrox_host")?;
    let d: Bound<PyDict> = host.call_method0("get_state")?.cast()?.clone();
    Ok(d.len())
}
