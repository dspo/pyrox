//! Python 可调用对象的测试（`pyrox_rt::python::PyCallable`）。
//!
//! 线程模型：`PyCallable::new` 需要当前线程上有正在运行的事件循环，
//! 因此在 `pyrox_rt::run(py, async { ... })` 内部构造；`call_with_context*` 是 async 方法，也在其中 `.await`。
//! `param_is_request` 只需持有 GIL，可直接在 `Python::attach` 中调用。
//!
//! 这些测试不修改 `sys.path` / `sys.modules`（模块用 `PyModule::from_code` 定义，不经导入系统），
//! 可以并行运行。

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::PyTypeInfo;
use pyrox_rt::{run, PyCallable, Runtime};

use common::{cleanup, empty_args, init_interpreter, module_from_source, one_none_arg, temp_dir};

/// 在事件循环上构造 `PyCallable` 的辅助函数：`module` 是模块名，`src` 是模块源码，`name` 是其中的函数名。
fn callable(py: Python<'_>, module: &str, src: &str, name: &str) -> PyResult<PyCallable> {
    let m = module_from_source(py, module, src)?;
    PyCallable::new(py, m.getattr(name)?)
}

/// 构造一个包含单个字符串参数的参数列表。
fn str_args(py: Python<'_>, s: &str) -> Py<PyAny> {
    let list = pyo3::types::PyList::new(py, vec![s]).expect("构造参数列表失败");
    list.unbind().into_any()
}

/// handler 源码：返回上下文中的指定键，或抛出 ValueError。
const HANDLERS: &str = r#"
import asyncio
from pyrox_host import REQUEST_CONTEXT

async def echo(req):
    await asyncio.sleep(0)
    return req

async def ctx_value(key):
    await asyncio.sleep(0)
    return REQUEST_CONTEXT.get().get(key)

async def ctx_all():
    return dict(REQUEST_CONTEXT.get())

async def boom(req):
    raise ValueError("boom")
"#;

/// 不同参数命名的 handler，用于 `param_is_request`。
const PARAMS: &str = r#"
async def with_req(req):
    return 1

async def with_ctx(ctx):
    return 1

def sync_fn(req):
    return 1
"#;

/// `PyCallable::new` 对不可调用对象（如一个整数）返回错误。
fn new_rejects_non_callable() {
    init_interpreter();
    Python::attach(|py| {
        run(py, async {
            Python::attach(|py| -> PyResult<()> {
                let n = pyo3::types::PyInt::new(py, 42).into_any();
                let err = match PyCallable::new(py, n) {
                    Ok(_) => panic!("整数不可调用，PyCallable::new 应返回错误"),
                    Err(e) => e,
                };
                assert!(err.matches(py, pyo3::exceptions::PyTypeError::type_object(py))?, "应是 TypeError: {err}");
                assert!(err.to_string().contains("可调用"), "错误信息应说明原因: {err}");
                // None 同样不可调用。
                let none = py.None().into_bound(py);
                assert!(PyCallable::new(py, none).is_err());
                Ok(())
            })
        })
    })
    .expect("run 应成功");
}

/// `PyCallable::new` 接受 async 函数、普通函数与 lambda。
fn new_accepts_callables() {
    init_interpreter();
    Python::attach(|py| {
        run(py, async {
            Python::attach(|py| -> PyResult<()> {
                for name in ["with_req", "with_ctx", "sync_fn"] {
                    let _ = callable(py, "py_accept", PARAMS, name)?;
                }
                let l = py.eval(c"(lambda req: req)", None, None)?;
                let _ = PyCallable::new(py, l)?;
                Ok(())
            })
        })
    })
    .expect("run 应成功");
}

/// `param_is_request` 对第一个参数名为 `req` 的函数返回 true，对其他名称返回 false。
fn param_is_request_detects_req_parameter() {
    init_interpreter();
    Python::attach(|py| {
        run(py, async {
            Python::attach(|py| -> PyResult<()> {
                let cases = [("with_req", true), ("with_ctx", false), ("sync_fn", true)];
                for (name, expected) in cases {
                    let c = callable(py, "py_params", PARAMS, name)?;
                    let got = c.param_is_request(py)?;
                    assert_eq!(got, expected, "{name} 的第一个参数判定错误");
                }
                // lambda 的第一个参数也叫 req。
                let l = py.eval(c"(lambda req: req)", None, None)?;
                assert!(PyCallable::new(py, l)?.param_is_request(py)?);
                // 第一个参数不叫 req 的 lambda。
                let l2 = py.eval(c"(lambda x: x)", None, None)?;
                assert!(!PyCallable::new(py, l2)?.param_is_request(py)?);
                Ok(())
            })
        })
    })
    .expect("run 应成功");
}

/// 通过 `call_with_context` 调用一个 async 函数并取得返回值。
fn call_with_context_returns_value() {
    init_interpreter();
    let echoed: String = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_echo", HANDLERS, "echo"))?;
            let args = Python::attach(|py| str_args(py, "ping"));
            let obj = c.call_with_context(args, vec![]).await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            Python::attach(|py| obj.bind(py).extract())
        })
    })
    .expect("调用应成功");
    assert_eq!(echoed, "ping");
}

/// `call_with_context_pyerr` 在 Python 抛出异常时返回原始的 PyErr，
/// 且 `err.matches(py, ValueError)` 为 true。
fn call_with_context_pyerr_preserves_exception() {
    init_interpreter();
    let err: PyErr = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_boom", HANDLERS, "boom"))?;
            // boom(req) 需要一个位置参数；handler 抛出的 ValueError 应原样返回。
            let args = Python::attach(one_none_arg);
            match c.call_with_context_pyerr(args, vec![]).await {
                Ok(_) => Err(pyo3::exceptions::PyAssertionError::new_err("handler 抛出异常，应返回 Err")),
                Err(e) => Ok(e),
            }
        })
    })
    .expect("run 应返回 Ok");
    Python::attach(|py| -> PyResult<()> {
        assert!(err.matches(py, pyo3::exceptions::PyValueError::type_object(py))?, "应是 ValueError: {err}");
        assert!(!err.matches(py, pyo3::exceptions::PyTypeError::type_object(py))?, "不应是 TypeError: {err}");
        // 原始异常的消息被保留。
        let msg: String = err.value(py).getattr("args")?.get_item(0)?.extract()?;
        assert_eq!(msg, "boom");
        Ok(())
    })
    .unwrap();
}

/// `call_with_context` 在 Python 抛出异常时返回字符串错误，其中包含异常信息。
fn call_with_context_reports_error_as_string() {
    init_interpreter();
    let err: String = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_boom_str", HANDLERS, "boom"))?;
            match c.call_with_context(Python::attach(one_none_arg), vec![]).await {
                Ok(_) => panic!("handler 抛出异常，应返回 Err"),
                Err(e) => Ok(e),
            }
        })
    })
    .unwrap();
    assert!(err.contains("ValueError") && err.contains("boom"), "错误字符串应包含异常类型与消息: {err}");
}

/// 上下文隔离：`call_with_context` 的第二个参数写入本次调用的上下文，
/// Python 侧通过 `pyrox_host.REQUEST_CONTEXT.get()` 读到；不同调用之间互不影响。
fn call_with_context_passes_values_to_python() {
    init_interpreter();
    let (a, b, c_none): (String, String, String) = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_ctx", HANDLERS, "ctx_value"))?;
            // 第一次调用：traceparent = tp-1。
            let a = c
                .call_with_context(Python::attach(|py| str_args(py, "traceparent")), vec![("traceparent".to_string(), "tp-1".to_string())])
                .await
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            // 第二次调用：traceparent = tp-2，同一个 PyCallable，上下文互不影响。
            let b = c
                .call_with_context(Python::attach(|py| str_args(py, "traceparent")), vec![("traceparent".to_string(), "tp-2".to_string())])
                .await
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            // 第三次调用：不传任何值，读到的是默认值（None，因为键不存在）。
            let n = c.call_with_context(Python::attach(|py| str_args(py, "traceparent")), vec![]).await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            Python::attach(|py| -> PyResult<(String, String, String)> {
                // 第三次调用的结果是 None：键不存在。
                assert!(n.bind(py).is_none(), "不传上下文时键不应存在");
                let a: String = a.bind(py).extract()?;
                let b: String = b.bind(py).extract()?;
                Ok((a, b, String::new()))
            })
        })
    })
    .expect("run 应成功");
    assert_eq!(a, "tp-1");
    assert_eq!(b, "tp-2");
    let _ = c_none;
}

/// 传入多个键值对时，Python 侧能读到完整的字典。
fn call_with_context_passes_multiple_values() {
    init_interpreter();
    let got: std::collections::BTreeMap<String, String> = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_ctx_multi", HANDLERS, "ctx_all"))?;
            let values = vec![
                ("traceparent".to_string(), "00-abc-def-01".to_string()),
                ("request_id".to_string(), "r-42".to_string()),
            ];
            let obj = c.call_with_context(Python::attach(empty_args), values).await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            Python::attach(|py| obj.bind(py).extract())
        })
    })
    .unwrap();
    assert_eq!(got.get("traceparent").map(String::as_str), Some("00-abc-def-01"));
    assert_eq!(got.get("request_id").map(String::as_str), Some("r-42"));
    assert_eq!(got.len(), 2);
}

/// 上下文在并发调用之间隔离：每个调用读到自己的值，互不串扰。
fn call_with_context_is_isolated_between_calls() {
    init_interpreter();
    let out: Vec<(usize, String)> = Python::attach(|py| {
        run(py, async {
            let c = Arc::new(Python::attach(|py| callable(py, "py_ctx_iso", HANDLERS, "ctx_value"))?);
            let mut handles = Vec::new();
            for i in 0..16 {
                let c = c.clone();
                handles.push(tokio::spawn(async move {
                    // 每个任务使用不同的键与值，键名也各不相同，验证值不会串到其他调用。
                    let obj = c
                        .call_with_context(
                            Python::attach(|py| str_args(py, &format!("k{i}"))),
                            vec![(format!("k{i}"), format!("v{i}"))],
                        )
                        .await
                        .expect("调用应成功");
                    let got: String = Python::attach(|py| obj.bind(py).extract()).expect("结果应为字符串");
                    (i, got)
                }));
            }
            let mut out = Vec::new();
            for h in handles {
                out.push(h.await.unwrap());
            }
            PyResult::Ok(out)
        })
    })
    .unwrap();
    assert_eq!(out.len(), 16);
    for (i, got) in out {
        assert_eq!(got, format!("v{i}"), "调用 {i} 读到的应是自己的上下文值");
    }
}

/// `call_with_context_pyerr` 与 `call_with_context` 行为一致：成功时返回结果，并传入上下文。
fn call_with_context_pyerr_passes_context_on_success() {
    init_interpreter();
    let got: Option<String> = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_ctx_ok", HANDLERS, "ctx_value"))?;
            let args = Python::attach(|py| str_args(py, "k"));
            let obj = c.call_with_context_pyerr(args, vec![("k".to_string(), "v".to_string())]).await?;
            Python::attach(|py| obj.bind(py).extract())
        })
    })
    .unwrap();
    assert_eq!(got.as_deref(), Some("v"));
}

/// `call`（不带上上下文）也能调用 async 函数并取回结果。
fn call_returns_value_without_context() {
    init_interpreter();
    let echoed: i64 = Python::attach(|py| {
        run(py, async {
            let c = Python::attach(|py| callable(py, "py_call", HANDLERS, "echo"))?;
            let args = Python::attach(|py| pyo3::types::PyList::new(py, vec![7i64]).expect("构造参数列表失败").unbind().into_any());
            let obj = c.call(args).await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))?;
            Python::attach(|py| obj.bind(py).extract())
        })
    })
    .unwrap();
    assert_eq!(echoed, 7);
}

/// 所有断言在一个事件循环内顺序执行。
/// 实测在 `cargo test` 的测试框架下，反复创建事件循环后导入模块会死锁；
/// 同样的代码在独立进程中运行正常，因此测试按生产环境的路径组织：一个进程、一个事件循环。
/// 所有断言在一个进程内顺序执行；每个子函数在自己的 run 内执行 Python 代码。
fn main() -> Result<(), pyo3::PyErr> {
    init_interpreter();
    // PyCallable 的上下文通道依赖宿主模块 pyrox_host，它由 Runtime::new 注入。
    let app_dir = temp_dir("python-all");
    let dir = app_dir.clone();
    Python::attach(|py| run(py, async move {
        Python::attach(|py| -> PyResult<()> { Runtime::new(py, &dir, &[])?; Ok(()) })
    })).expect("注入宿主模块应成功");
    cleanup(&app_dir);
    new_rejects_non_callable();
    new_accepts_callables();
    param_is_request_detects_req_parameter();
    call_with_context_returns_value();
    call_with_context_pyerr_preserves_exception();
    call_with_context_reports_error_as_string();
    call_with_context_passes_values_to_python();
    call_with_context_passes_multiple_values();
    call_with_context_is_isolated_between_calls();
    call_with_context_pyerr_passes_context_on_success();
    call_returns_value_without_context();
    Ok(())
}
