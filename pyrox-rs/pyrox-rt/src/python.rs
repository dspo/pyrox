//! Python 桥接：从 Tokio 工作线程调用事件循环线程上的 async Python handler。
//!
//! 线程模型（已由 spike 验证）：
//! - Python 事件循环独占调用 `tokio::run` 的线程，所有 Python 代码都在该线程上执行。
//! - Axum 的请求任务运行在 Tokio 的工作线程上；调用 Python 时先用 `scope` 绑定事件循环，再 `into_future`。

use std::sync::Arc;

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

    /// 由已导入的模块对象构造，供热重载替换时使用。
    pub fn from_module(module: Py<PyModule>, locals: Arc<TaskLocals>) -> Self {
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

/// 任意 Python 可调用对象，可在多个 Tokio 工作线程上并发调用。
/// 配置中的 `Upstream.local(handler=fn)` 直接给出函数对象，用这个类型包装。
pub struct PyCallable {
    func: Py<PyAny>,
    locals: Arc<TaskLocals>,
}

impl Clone for PyCallable {
    fn clone(&self) -> Self {
        Python::attach(|py| PyCallable { func: self.func.clone_ref(py), locals: self.locals.clone() })
    }
}

impl PyCallable {
    /// 须在持有 GIL 时调用，且当前线程上有正在运行的事件循环。
    pub fn new(py: Python<'_>, func: Bound<'_, PyAny>) -> PyResult<Self> {
        if !func.is_callable() {
            return Err(pyo3::exceptions::PyTypeError::new_err("handler 不是可调用对象"));
        }
        let locals = tokio::get_current_locals(py)?;
        Ok(PyCallable { func: func.unbind(), locals: Arc::new(locals) })
    }

    /// 调用并等待结果，返回 Python 对象。
    pub async fn call(&self, args: PyObject) -> Result<Py<PyAny>, String> {
        let func = Python::attach(|py| self.func.clone_ref(py));
        let locals = self.locals.clone();
        let fut = tokio::scope((*locals).clone(), async move {
            Python::attach(|py| -> PyResult<_> {
                let tuple: Bound<PyTuple> = args.bind(py).cast::<PyList>()?.to_tuple();
                let coro = func.bind(py).call(tuple, None)?;
                Ok(pyo3_async_runtimes::into_future_with_locals(&locals, coro)?)
            })
        })
        .await;
        match fut {
            Ok(f) => f.await.map_err(|e| format!("handler 执行失败: {e}")),
            Err(e) => Err(format!("创建协程失败: {e}")),
        }
    }
}

impl PyCallable {
    /// 同步调用：用于校验函数之类不涉及 await 的 Python 函数。须在持有 GIL 时调用。
    pub fn call_sync<'py>(&self, py: Python<'py>, arg: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.func.bind(py).call1((arg,))
    }

    /// handler 的第一个参数是否命名为 `req`，此时传入 Request 代理对象。
    pub fn param_is_request(&self, py: Python<'_>) -> PyResult<bool> {
        let func = self.func.bind(py);
        let code = func.getattr("__code__")?;
        let names = code.getattr("co_varnames")?;
        let first: String = names.get_item(0)?.extract()?;
        Ok(first == "req")
    }

    /// 带请求上下文调用：`context_values` 中的键值对会写入一份新的 contextvars 上下文，
    /// 只对本次调用生效。handler 在事件循环线程上运行时可以从中读到这些值。
    /// 这是把 trace 上下文等按请求变化的信息传给 Python 的通道。
    pub async fn call_with_context(
        &self,
        args: PyObject,
        context_values: Vec<(String, String)>,
    ) -> Result<Py<PyAny>, String> {
        let func = Python::attach(|py| self.func.clone_ref(py));
        let locals = self.locals.clone();
        let fut = tokio::scope((*locals).clone(), async move {
            Python::attach(|py| -> PyResult<_> {
                let tuple: Bound<PyTuple> = args.bind(py).cast::<PyList>()?.to_tuple();
                let coro = func.bind(py).call(tuple, None)?;
                let per_call = locals_with_values(py, &locals, &context_values)?;
                Ok(pyo3_async_runtimes::into_future_with_locals(&per_call, coro)?)
            })
        })
        .await;
        match fut {
            Ok(f) => f.await.map_err(|e| format!("handler 执行失败: {e}")),
            Err(e) => Err(format!("创建协程失败: {e}")),
        }
    }

    /// 与 call_with_context 相同，但保留原始的 PyErr，供上层按异常类型生成响应。
    pub async fn call_with_context_pyerr(
        &self,
        args: PyObject,
        context_values: Vec<(String, String)>,
    ) -> Result<Py<PyAny>, PyErr> {
        let func = Python::attach(|py| self.func.clone_ref(py));
        let locals = self.locals.clone();
        let fut = tokio::scope((*locals).clone(), async move {
            Python::attach(|py| -> PyResult<_> {
                let tuple: Bound<PyTuple> = args.bind(py).cast::<PyList>()?.to_tuple();
                let coro = func.bind(py).call(tuple, None)?;
                let per_call = locals_with_values(py, &locals, &context_values)?;
                Ok(pyo3_async_runtimes::into_future_with_locals(&per_call, coro)?)
            })
        })
        .await;
        match fut {
            Ok(f) => f.await,
            Err(e) => Err(e),
        }
    }

    /// 以一个现成的字典作为请求上下文调用：`context` 直接成为 REQUEST_CONTEXT 的值，
    /// 可以携带任意 Python 对象（过滤器写入的状态、依赖提取的结果），而不只是字符串。
    pub async fn call_with_context_dict(&self, args: PyObject, context: Py<PyDict>) -> Result<Py<PyAny>, PyErr> {
        let coro = Python::attach(|py| -> PyResult<Py<PyAny>> {
            let tuple: Bound<PyTuple> = args.bind(py).cast::<PyList>()?.to_tuple();
            Ok(self.func.bind(py).call(tuple, None)?.unbind())
        })?;
        self.await_with_context_dict(coro, context).await
    }

    /// 构造本次调用专用的任务上下文（含请求上下文字典），供调用方在其中多次执行 Python 协程，
    /// 例如流式响应逐块拉取迭代器。
    pub fn locals_with_context_dict<'py>(&self, py: Python<'py>, context: &Bound<'py, PyDict>) -> PyResult<TaskLocals> {
        locals_with_dict(py, &self.locals, context)
    }

    /// 等待一个已经创建的协程对象，使用与 handler 相同的任务上下文与请求上下文字典。
    /// 用于 handler 返回之后引擎还需要再执行一段 Python 协程的场景，例如消费流式响应的迭代器。
    pub async fn await_with_context_dict(&self, coro: Py<PyAny>, context: Py<PyDict>) -> Result<Py<PyAny>, PyErr> {
        let locals = self.locals.clone();
        let fut = tokio::scope((*locals).clone(), async move {
            Python::attach(|py| -> PyResult<_> {
                let per_call = locals_with_dict(py, &locals, context.bind(py))?;
                Ok(pyo3_async_runtimes::into_future_with_locals(&per_call, coro.into_bound(py))?)
            })
        })
        .await;
        match fut {
            Ok(f) => f.await,
            Err(e) => Err(e),
        }
    }
}

/// 基于基础上下文构造一份新的 TaskLocals，其中写入了指定的键值对。
/// 键值对以字典的形式存放在宿主模块的 REQUEST_CONTEXT 变量中，handler 通过它读取。
fn locals_with_values(
    py: Python<'_>,
    base: &TaskLocals,
    values: &[(String, String)],
) -> PyResult<TaskLocals> {
    use pyo3::types::PyDict;
    let dict = PyDict::new(py);
    for (k, v) in values {
        dict.set_item(k, v)?;
    }
    // 闭包必须能跨线程共享：先解除 Python 标记，在闭包内部再绑定回当前线程。
    let dict: Py<PyDict> = dict.unbind();
    let var: Py<PyAny> = py.import("pyrox_host")?.getattr("REQUEST_CONTEXT")?.unbind();
    let contextvars = py.import("contextvars")?;
    let ctx = contextvars.call_method0("copy_context")?;
    let setter = pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| {
        let py = args.py();
        var.bind(py).call_method1("set", (dict.bind(py),))?;
        Ok::<_, PyErr>(py.None())
    })?;
    ctx.call_method1("run", (setter,))?;
    Ok(base.clone().with_context(ctx))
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


/// 与 [`locals_with_values`] 相同，但直接使用给定的字典作为 REQUEST_CONTEXT 的值。
/// 字典可以携带任意 Python 对象（过滤器写入的状态、依赖提取的结果），而不只是字符串。
fn locals_with_dict(py: Python<'_>, base: &TaskLocals, context: &Bound<'_, PyDict>) -> PyResult<TaskLocals> {
    let dict: Py<PyDict> = context.clone().unbind();
    let var: Py<PyAny> = py.import("pyrox_host")?.getattr("REQUEST_CONTEXT")?.unbind();
    let contextvars = py.import("contextvars")?;
    let ctx = contextvars.call_method0("copy_context")?;
    let setter = pyo3::types::PyCFunction::new_closure(py, None, None, move |args, _| {
        let py = args.py();
        var.bind(py).call_method1("set", (dict.bind(py),))?;
        Ok::<_, PyErr>(py.None())
    })?;
    ctx.call_method1("run", (setter,))?;
    Ok(base.clone().with_context(ctx))
}
