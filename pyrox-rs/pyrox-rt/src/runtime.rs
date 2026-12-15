//! 事件循环的驱动与任务提交。
//!
//! 线程模型（已由阶段 0 的 spike 验证）：Python 事件循环独占调用 [`run`] 的线程，
//! 所有 Python 代码都在该线程上执行。其他线程调用 Python 时，通过 [`Runtime::submit`]
//! 把任务提交到事件循环线程，而不是直接执行。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyModule;
use pyo3_async_runtimes::tokio as py_async;
use pyo3_async_runtimes::TaskLocals;

/// SDK 的注册函数：接收一个空的模块对象，把 SDK 的内容填进去。
pub type SdkRegistrar = fn(&Bound<'_, PyModule>) -> PyResult<()>;

/// 一个 SDK 的注册信息：Python 侧的模块名与注册函数。由 `#[pyrox::sdk]` 宏生成，
/// 开发者把它交给 `Engine::sdk`，不需要接触注册函数的签名。
#[derive(Clone, Copy)]
pub struct SdkRegistration {
    pub module_name: &'static str,
    pub registrar: SdkRegistrar,
}

/// 运行时：在事件循环线程上构造，持有事件循环的引用。
pub struct Runtime {
    /// 事件循环的引用，工作线程调用 Python 时需要它。
    pub locals: Arc<TaskLocals>,
    /// 业务代码所在的目录。
    pub app_dir: PathBuf,
}

impl Runtime {
    /// 在事件循环线程上构造：把业务目录加入 `sys.path`，注入宿主模块，
    /// 并登记调用方提供的 SDK。必须在事件循环线程上调用，此时才能取得运行中的事件循环。
    pub fn new(py: Python<'_>, app_dir: &Path, sdks: &[(String, SdkRegistrar)]) -> PyResult<Self> {
        let sys = py.import("sys")?;
        sys.getattr("path")?.call_method1("insert", (0, app_dir.to_string_lossy().to_string()))?;
        let locals = py_async::get_current_locals(py)?;
        install_host_module(py)?;
        let modules = sys.getattr("modules")?;
        for (name, registrar) in sdks {
            let module = PyModule::new(py, name)?;
            registrar(&module)?;
            modules.set_item(name, &module)?;
        }
        Ok(Runtime { locals: Arc::new(locals), app_dir: app_dir.to_path_buf() })
    }

    /// 把一段需要在事件循环线程上执行的 Python 逻辑提交过去，并等待其结果。
    ///
    /// 业务模块的导入必须在事件循环线程上进行：`signal.signal` 等 API 只允许在主线程调用，
    /// 在工作线程上导入会调用它们的业务依赖会直接报错。
    /// 做法是调用 `pyrox_host.run(fn)` 得到一个真正的协程，再用 `into_future_with_locals`
    /// 直接向指定的事件循环提交，不依赖当前线程。
    pub async fn submit<R: Send + 'static>(
        &self,
        make: impl FnOnce(Python<'_>) -> PyResult<Py<PyAny>> + Send + 'static,
        extract: impl FnOnce(Python<'_>, Py<PyAny>) -> PyResult<R> + Send + 'static,
    ) -> PyResult<R> {
        let locals = self.locals.clone();
        let fut = py_async::scope((*locals).clone(), async move {
            Python::attach(|py| -> PyResult<_> {
                let host = py.import("pyrox_host")?;
                let run = host.getattr("run")?;
                // FnOnce 不能跨线程共享，放进 Mutex 后闭包满足 Sync；它在协程体内只被调用一次。
                let make = std::sync::Mutex::new(Some(make));
                let callable = pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| {
                    let py = args.py();
                    let f = make.lock().unwrap().take().expect("闭包只能调用一次");
                    f(py)
                })?;
                let coro = run.call1((callable.into_any(),))?;
                Ok(pyo3_async_runtimes::into_future_with_locals(&locals, coro)?)
            })
        })
        .await;
        let obj = fut?.await?;
        Python::attach(|py| extract(py, obj))
    }
}

/// 把一个 Rust future 转换为 Python 的 awaitable。供需要在 Python 对象上提供异步方法时使用，
/// 例如 `await req.body.json()`。
pub fn future_into_py<'py, F>(py: Python<'py>, fut: F) -> PyResult<Bound<'py, PyAny>>
where
    F: std::future::Future<Output = PyResult<Py<PyAny>>> + Send + 'static,
{
    Ok(pyo3_async_runtimes::tokio::future_into_py(py, fut)?)
}

/// 新建事件循环并在当前线程上驱动它，直到 `fut` 完成。bin 形态的入口使用它。
/// 这是同步函数，会占用当前线程；调用它的线程成为事件循环线程。
pub fn run<F, T>(py: Python<'_>, fut: F) -> PyResult<T>
where
    F: std::future::Future<Output = PyResult<T>> + Send + 'static,
    T: Send + Sync + 'static,
{
    py_async::run(py, fut)
}

/// 在当前线程上驱动调用方传入的事件循环，直到 `fut` 完成。whl 形态的入口使用它。
pub fn run_until_complete<F>(event_loop: Bound<'_, PyAny>, fut: F) -> PyResult<()>
where
    F: std::future::Future<Output = PyResult<()>> + Send + 'static,
{
    py_async::run_until_complete(event_loop, fut)
}

/// 把宿主模块 `pyrox_host` 注册到 `sys.modules`。它提供 `persistent_state` 与 `run`。
/// 源码在编译期内嵌，业务代码通过 `from pyrox_host import get_state` 使用。
///
/// 已经注册过时不重复创建：同一进程里的多个测试客户端需要共享同一个宿主模块
/// （`get_state` 的持久状态与 `REQUEST_CONTEXT` 变量都挂在模块上）。
pub fn install_host_module(py: Python<'_>) -> PyResult<()> {
    use std::ffi::CString;
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?;
    let modules_dict = modules.cast::<pyo3::types::PyDict>()?;
    // 只看键是否存在不够：``pyrox_host`` 的类型存根目录在 site-packages 里是一个可导入的
    // 空命名空间包，纯 Python 单测可能已经把它导入并缓存到了 sys.modules。这种空模块没有
    // REQUEST_CONTEXT，需要替换成引擎的真正实现。
    if let Some(existing) = modules_dict.get_item("pyrox_host")? {
        if existing.hasattr("REQUEST_CONTEXT")? {
            return Ok(());
        }
        // 已有的同名空模块（类型存根的命名空间包）先移除：PyModule::from_code 在 sys.modules
        // 已有同名模块时会复用那个对象（PyImport_ExecCodeModule 语义），把它污染成宿主模块。
        modules_dict.del_item("pyrox_host")?;
    }
    let src = CString::new(include_str!("host_module.py")).unwrap();
    let name = CString::new("pyrox_host").unwrap();
    let m = pyo3::types::PyModule::from_code(py, &src, &name, &name)?;
    modules_dict.set_item("pyrox_host", m)?;
    Ok(())
}

/// 清理项目模块的缓存并重新导入配置模块。这是热更新中与 Python 有关的部分；
/// 导入完成后，新的配置对象交给上层，由上层构造路由拓扑并替换快照。
///
/// 只清除源文件位于 `app_dir` 或 `config_dir` 下的模块，第三方库保持在缓存中。
///
/// 内部会导入模块，因此必须在事件循环线程上调用（例如在 [`run`] 或 [`Runtime::submit`] 的闭包内）；
/// 在其他线程上直接调用会与 Python 的导入机制死锁。
pub fn reload_modules(py: Python<'_>, app_dir: &Path, config_dir: &Path, module: &str) -> PyResult<Py<PyAny>> {
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?;
    let app_dir = std::fs::canonicalize(app_dir).unwrap_or_else(|_| app_dir.to_path_buf()).to_string_lossy().to_string();
    let config_dir = std::fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf()).to_string_lossy().to_string();
    let mut stale: Vec<String> = Vec::new();
    let app_dir_canon = std::fs::canonicalize(&app_dir).unwrap_or_else(|_| PathBuf::from(&app_dir));
    let config_dir_canon = std::fs::canonicalize(&config_dir).unwrap_or_else(|_| PathBuf::from(&config_dir));
    for (name, mod_obj) in modules.cast::<pyo3::types::PyDict>()?.iter() {
        let Ok(file) = mod_obj.getattr("__file__") else { continue };
        if file.is_none() {
            continue;
        }
        let file: String = file.extract()?;
        // macOS 等平台上 /tmp 等目录是符号链接，__file__ 可能是规范化后的路径，
        // 与配置目录的字面值不一致；两边都规范化后再比较。
        let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        let file_canon = canon(&file);
        if file_canon.starts_with(&app_dir_canon) || file_canon.starts_with(&config_dir_canon) {
            stale.push(name.extract()?);
        }
    }
    let count = stale.len();
    for name in &stale {
        modules.del_item(name)?;
    }
    // 让 importlib 的缓存失效，否则重新导入可能仍读到旧内容；仅删除 sys.modules 条目不够。
    // FileFinder 按目录 mtime 判断是否变化，同一秒内修改文件时 mtime 不变，必须清除 importer cache。
    py.import("importlib")?.call_method0("invalidate_caches")?;
    let cache: &Bound<'_, PyAny> = &sys.getattr("path_importer_cache")?;
    cache.call_method0("clear")?;
    eprintln!("[config] 已清除 {count} 个项目模块的缓存，重新导入 {module}");
    let m = PyModule::import(py, module)?;
    Ok(m.unbind().into_any())
}

/// SDK 开发者面对的辅助类型：由 `pyrox_sdk` 宏使用，业务代码一般不直接调用。
pub mod sdk {
    use pyo3::prelude::*;

    /// 方法返回值如何变成 Python 对象。SDK crate 为自己的类型实现它。
    pub trait IntoPyValue: Send + 'static {
        fn into_py<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>>;
    }

    impl IntoPyValue for serde_json::Value {
        fn into_py<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            crate::pyjson::json_to_py(py, &self)
        }
    }

    impl IntoPyValue for () {
        fn into_py<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            Ok(py.None().into_bound(py))
        }
    }

    /// 基础类型直接转换。结构体用 #[derive(PyTypedDict)]，经 serde_json 中转。
    macro_rules! into_py_value {
        ($($t:ty),* $(,)?) => {
            $(impl IntoPyValue for $t {
                fn into_py<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
                    Ok(self.into_pyobject(py)?.into_any())
                }
            })*
        };
    }
    into_py_value!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, f32, f64, String);

    impl IntoPyValue for bool {
        fn into_py<'py>(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            Ok(self.into_pyobject(py)?.to_owned().into_any())
        }
    }

    /// 把 async 方法的返回值转成 Python 对象：`Ok(v)` 经 `IntoPyValue`，`Err(e)` 经 `Into<PyErr>`。
    /// 必须在 GIL 下调用；宏生成的代码在事件循环上 `attach` 后调用它。
    pub fn finish<T: IntoPyValue, E: Into<PyErr>>(result: Result<T, E>) -> PyResult<Py<PyAny>> {
        Python::attach(|py| {
            let obj = match result {
                Ok(v) => v.into_py(py)?,
                Err(e) => return Err(e.into()),
            };
            Ok(obj.unbind())
        })
    }
}
