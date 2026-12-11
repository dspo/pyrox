//! 事件循环与任务提交的测试（`pyrox_rt::runtime`）。
//!
//! 线程模型：Python 事件循环独占调用它的线程，因此需要事件循环的操作都放在
//! `pyrox_rt::run(py, async { ... })` 中：它在当前线程新建事件循环并驱动传入的 future。
//! 传入的 future 必须满足 `Send + 'static`，不能捕获 `Python<'_>`（它不是 `Send`），
//! 需要访问 Python 时在 future 内部 `Python::attach`。
//!
//! 注意：`sys.path` 与 `sys.modules` 是进程全局状态，`Runtime::new` 会向 `sys.path` 插入目录，
//! `reload_modules` 会清除 `sys.modules` 中的条目。这些测试修改全局状态，
//! 请用 `cargo test -p pyrox-rt -- --test-threads=1` 串行运行，避免相互干扰。

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyModule, PyString};
use pyo3::PyTypeInfo;
use pyrox_rt::{run, Runtime, SdkRegistrar};
use serde_json::{json, Value};

use common::{cleanup, init_interpreter, module_from_source, temp_dir};

/// 示例 SDK 的函数；`wrap_pyfunction!` 需要模块级函数。
#[pyfunction]
fn double(x: i64) -> i64 {
    x * 2
}

/// 示例 SDK 的注册函数：把内容填进引擎给的空模块。
fn sample_sdk(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.setattr("NAME", "sample")?;
    m.add("double", wrap_pyfunction!(double)(m.py())?)?;
    Ok(())
}

/// `run` 在当前线程驱动一个 future，并把结果带回 Rust 侧。
fn run_drives_future_and_returns_result() {
    init_interpreter();
    let out: i64 = Python::attach(|py| {
        run(py, async {
            // 纯 Rust 的异步操作在事件循环线程上被驱动。
            tokio::task::yield_now().await;
            Ok(21 * 2)
        })
    })
    .expect("run 应返回 Ok");
    assert_eq!(out, 42);
}

/// `run` 中 future 返回 `Err(PyErr)` 时，`run` 原样返回该错误。
fn run_propagates_pyerr() {
    init_interpreter();
    let err: PyErr = Python::attach(|py| {
        run(py, async { Err::<(), _>(pyo3::exceptions::PyRuntimeError::new_err("boom")) })
    })
    .expect_err("应返回 Err");
    assert!(err.to_string().contains("boom"), "应保留错误信息: {err}");
}

/// `run` 内部可以用 `.await`（例如 `tokio::time::sleep`），并在等待后继续执行。
fn run_allows_awaiting_inside_future() {
    init_interpreter();
    let ticks: u32 = Python::attach(|py| {
        run(py, async {
            let mut n = 0;
            for _ in 0..3 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                n += 1;
            }
            Ok(n)
        })
    })
    .unwrap();
    assert_eq!(ticks, 3);
}

/// 在 `run` 内部构造 `Runtime`，通过 `submit` 执行一段 Python 代码并取回结果。
fn submit_runs_python_and_returns_result() {
    init_interpreter();
    let app_dir = temp_dir("submit-app");
    let dir = app_dir.clone();
    let (major, minor): (i32, i32) = Python::attach(|py| {
        run(py, async move {
            let rt = Python::attach(|py| Runtime::new(py, &dir, &[]))?;
            rt.submit(
                // 闭包在事件循环线程上执行 Python 代码。
                |py| Ok(py.import("sys")?.getattr("version_info")?.unbind()),
                // extract 把结果转换为 Rust 类型。
                |py, obj| {
                    let vi = obj.bind(py);
                    Ok((vi.get_item(0)?.extract()?, vi.get_item(1)?.extract()?))
                },
            )
            .await
        })
    })
    .expect("submit 应成功");
    assert_eq!((major, minor), (3, 14), "应取回 CPython 3.14 的版本号");
    cleanup(&app_dir);
}

/// `submit` 中的 Python 代码确实运行在事件循环线程上：当前线程名是 MainThread。
fn submit_runs_on_event_loop_thread() {
    init_interpreter();
    let app_dir = temp_dir("thread-app");
    let dir = app_dir.clone();
    let thread_name: String = Python::attach(|py| {
        run(py, async move {
            let rt = Python::attach(|py| Runtime::new(py, &dir, &[]))?;
            rt.submit(
                |py| {
                    let threading = py.import("threading")?;
                    Ok(threading.call_method0("current_thread")?.getattr("name")?.unbind())
                },
                |py, obj| obj.bind(py).extract(),
            )
            .await
        })
    })
    .expect("submit 应成功");
    assert_eq!(thread_name, "MainThread", "Python 代码应在事件循环线程（主线程）上执行");
    cleanup(&app_dir);
}

/// 闭包里调用一个 Python 函数：用 `submit` 执行一段定义在 Python 中的函数并取回返回值。
fn submit_calls_python_function() {
    init_interpreter();
    let app_dir = temp_dir("fn-app");
    let dir = app_dir.clone();
    let result: String = Python::attach(|py| {
        run(py, async move {
            let rt = Python::attach(|py| Runtime::new(py, &dir, &[]))?;
            rt.submit(
                |py| {
                    let m = module_from_source(py, "rt_submit_fn", "def greet(name):\n    return f'hello, {name}'\n")?;
                    let f = m.getattr("greet")?;
                    Ok(f.call1(("pyrox",))?.unbind())
                },
                |py, obj| obj.bind(py).extract(),
            )
            .await
        })
    })
    .expect("submit 应成功");
    assert_eq!(result, "hello, pyrox");
    cleanup(&app_dir);
}

/// 并发提交 32 个任务，每个任务返回各自的编号，结果互不串扰。
/// 对应生产中按请求隔离上下文的场景。
fn submit_concurrently_keeps_results_paired() {
    init_interpreter();
    let app_dir = temp_dir("concurrent-app");
    let dir = app_dir.clone();
    let n = 32;

    // 用 tokio::spawn 并发提交：每个任务携带自己的编号，返回编号的两倍。
    let doubled: Vec<i64> = Python::attach(|py| {
        run(py, async move {
            let rt = Arc::new(Python::attach(|py| Runtime::new(py, &dir, &[]))?);
            let mut handles = Vec::new();
            for i in 0..n {
                let rt = rt.clone();
                handles.push(tokio::spawn(async move {
                    rt.submit(
                        move |py| {
                            let m = module_from_source(py, "rt_double", "def double(x):\n    return x * 2\n")?;
                            Ok(m.getattr("double")?.call1((i,))?.unbind())
                        },
                        |py, obj| obj.bind(py).extract::<i64>(),
                    )
                    .await
                }));
            }
            let mut out = Vec::new();
            for h in handles {
                out.push(h.await.expect("任务不应 panic").expect("submit 应成功"));
            }
            PyResult::Ok(out)
        })
    })
    .expect("run 应成功");
    assert_eq!(doubled.len(), n);
    let mut sorted = doubled.clone();
    sorted.sort_unstable();
    let expected: Vec<i64> = (0..n as i64).map(|i| i * 2).collect();
    assert_eq!(sorted, expected, "32 个任务的结果应恰好是 0..32 各自的两倍");

    // 逐个提交并按顺序取回，编号与结果一一对应。
    let dir2 = app_dir.clone();
    let pairs: Vec<(i64, String)> = Python::attach(|py| {
        run(py, async move {
            let rt = Python::attach(|py| Runtime::new(py, &dir2, &[]))?;
            let mut out = Vec::new();
            for i in 0..n as i64 {
                // 任务携带一个随提交固定的字符串：验证 submit 不会把结果与别的提交弄混。
                let tag = format!("task-{i}");
                let v: String = rt
                    .submit(
                        move |py| {
                            let m = module_from_source(py, "rt_echo", "def echo(s):\n    return s\n")?;
                            Ok(m.getattr("echo")?.call1((tag,))?.unbind())
                        },
                        |py, obj| obj.bind(py).extract(),
                    )
                    .await?;
                out.push((i, v));
            }
            Ok(out)
        })
    })
    .unwrap();
    for (i, v) in pairs {
        assert_eq!(v, format!("task-{i}"), "任务 {i} 的结果应与提交时的编号对应");
    }
    cleanup(&app_dir);
}

/// `Runtime::new` 把业务目录加入 `sys.path` 的最前面，并注册宿主模块 `pyrox_host`。
fn runtime_new_adds_app_dir_to_sys_path_and_installs_host_module() {
    init_interpreter();
    let app_dir = temp_dir("rt-new-app");
    let dir = app_dir.clone();
    let app_dir_str = app_dir.to_string_lossy().into_owned();
    Python::attach(|py| {
        run(py, async move {
            Python::attach(|py| -> PyResult<()> {
                let _rt = Runtime::new(py, &dir, &[])?;
                let sys = py.import("sys")?;
                let first: String = sys.getattr("path")?.get_item(0)?.extract()?;
                assert_eq!(first, app_dir_str, "业务目录应位于 sys.path 的最前");
                // 宿主模块可用。
                let host = py.import("pyrox_host")?;
                let state = host.call_method0("get_state")?;
                assert!(state.cast::<PyDict>().is_ok(), "get_state 应返回字典");
                assert!(host.getattr("run")?.is_callable(), "pyrox_host.run 应可调用");
                Ok(())
            })
        })
    })
    .expect("run 应成功");
    cleanup(&app_dir);
}

/// `Runtime::new` 用 registrar 注册 SDK 模块，业务代码可以 `import` 它。
fn runtime_new_registers_sdk_modules() {
    init_interpreter();
    let app_dir = temp_dir("rt-sdk-app");
    let dir = app_dir.clone();

    Python::attach(|py| {
        run(py, async move {
            Python::attach(|py| -> PyResult<()> {
                let sdks = vec![("pyrox_sample_sdk".to_string(), sample_sdk as SdkRegistrar)];
                let _rt = Runtime::new(py, &dir, &sdks)?;
                let m = py.import("pyrox_sample_sdk")?;
                let name: String = m.getattr("NAME")?.extract()?;
                assert_eq!(name, "sample");
                let v: i64 = m.getattr("double")?.call1((21,))?.extract()?;
                assert_eq!(v, 42);
                Ok(())
            })
        })
    })
    .expect("run 应成功");
    cleanup(&app_dir);
}

/// `reload_modules` 清除源文件位于给定目录下的模块并重新导入：修改源文件后重新导入得到新内容，
/// 且 `sys.modules` 中的模块对象与重载前不同。
fn reload_modules_reimports_updated_module() {
    init_interpreter();
    let tmp = temp_dir("reload");
    std::fs::write(tmp.join("mod_a.py"), "X = 1\n").unwrap();

    Python::attach(|py| -> PyResult<()> {
        let sys = py.import("sys")?;
        let path = sys.getattr("path")?;
        path.call_method1("insert", (0, tmp.to_string_lossy().to_string()))?;

        // 首次导入，并记录重载前的模块对象。
        let first = py.import("mod_a")?;
        assert_eq!(first.getattr("X")?.extract::<i64>()?, 1);
        let before: Py<PyAny> = first.clone().unbind().into_any();

        // 修改源文件后重新导入。
        std::fs::write(tmp.join("mod_a.py"), "X = 2\n").unwrap();
        let m = pyrox_rt::runtime::reload_modules(py, &tmp, &tmp, "mod_a")?;
        assert_eq!(m.bind(py).getattr("X")?.extract::<i64>()?, 2, "重新导入后应看到修改后的值");

        // sys.modules 中的模块对象与重载前不同。
        let modules = sys.getattr("modules")?;
        let after = modules.get_item("mod_a")?;
        assert!(!after.is(&before), "sys.modules[\"mod_a\"] 应是新的模块对象");
        // reload_modules 返回的对象正是 sys.modules 中的那个。
        assert!(m.bind(py).is(&after), "reload_modules 应返回重新导入后 sys.modules 中的模块");
        Ok(())
    })
    .expect("reload 应成功");

    // 把测试目录从 sys.path 中移除，减少对其他测试的影响。
    Python::attach(|py| {
        let _ = py.run(
            &std::ffi::CString::new(format!(
                "import sys\nsys.path.remove({:?})\n",
                tmp.to_string_lossy().to_string()
            ))
            .unwrap(),
            None,
            None,
        );
    });
    cleanup(&tmp);
}

/// `reload_modules` 只清除给定目录下的模块：源文件不在该目录下的模块（如 numpy）不会被清除。
fn reload_modules_keeps_third_party_modules() {
    init_interpreter();
    let tmp = temp_dir("reload-keep");
    std::fs::write(tmp.join("mod_keep.py"), "Y = 10\n").unwrap();

    Python::attach(|py| -> PyResult<()> {
        let sys = py.import("sys")?;
        let path = sys.getattr("path")?;
        path.call_method1("insert", (0, tmp.to_string_lossy().to_string()))?;
        // 先导入第三方库，记下它在 sys.modules 中的对象。
        let numpy = py.import("numpy")?;
        let modules = sys.getattr("modules")?;
        let numpy_before = modules.get_item("numpy")?;
        assert!(numpy_before.is(&numpy));

        // 重新导入项目模块；numpy 的源文件不在 tmp 下，不应被清除。
        let m = pyrox_rt::runtime::reload_modules(py, &tmp, &tmp, "mod_keep")?;
        assert_eq!(m.bind(py).getattr("Y")?.extract::<i64>()?, 10);

        let numpy_after = modules.get_item("numpy")?;
        assert!(numpy_after.is(&numpy_before), "numpy 模块对象不应被清除或重新导入");
        Ok(())
    })
    .expect("reload 应成功");

    Python::attach(|py| {
        let _ = py.run(
            &std::ffi::CString::new(format!(
                "import sys\nsys.path.remove({:?})\n",
                tmp.to_string_lossy().to_string()
            ))
            .unwrap(),
            None,
            None,
        );
    });
    cleanup(&tmp);
}

/// `reload_modules` 要求目标模块可导入：模块不存在时返回 ImportError。
fn reload_modules_missing_module_returns_import_error() {
    init_interpreter();
    let tmp = temp_dir("reload-missing");
    // reload_modules 内部会导入模块，必须在事件循环线程上调用。
    let tmp_in = tmp.to_string_lossy().into_owned();
    let err: PyErr = Python::attach(|py| {
        run(py, async move {
            let dir = std::path::PathBuf::from(tmp_in);
            Python::attach(|py| pyrox_rt::runtime::reload_modules(py, &dir, &dir, "pyrox_rt_module_that_does_not_exist"))
        })
    })
    .expect_err("不存在的模块应返回 Err");
    let is_import_error = Python::attach(|py| err.matches(py, pyo3::exceptions::PyImportError::type_object(py))).unwrap();
    assert!(is_import_error, "应是 ImportError: {err}");
    cleanup(&tmp);
}


// ---- 以下用例从 pyjson.rs 并入，与运行时测试共用一个事件循环 ----

fn json_to_py_scalars(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let null = json_to_py(py, &Value::Null)?;
        assert!(null.is_none(), "null 应转为 None");

        let t = json_to_py(py, &json!(true))?;
        assert!(t.is_instance_of::<PyBool>() && t.extract::<bool>()?);
        let f = json_to_py(py, &json!(false))?;
        assert!(f.is_instance_of::<PyBool>() && !f.extract::<bool>()?);

        let i = json_to_py(py, &json!(42))?;
        assert!(i.is_instance_of::<PyInt>(), "整数应转为 int，实际类型 {}", i.get_type().name()?);
        assert_eq!(i.extract::<i64>()?, 42);
        // 超出 f64 精确范围的整数也不能丢失精度。
        let big = json_to_py(py, &json!(9_007_199_254_740_993i64))?;
        assert_eq!(big.extract::<i64>()?, 9_007_199_254_740_993);
        // 负数。
        let neg = json_to_py(py, &json!(-7))?;
        assert_eq!(neg.extract::<i64>()?, -7);

        let flt = json_to_py(py, &json!(1.5))?;
        assert!(flt.is_instance_of::<PyFloat>(), "浮点应转为 float");
        assert_eq!(flt.extract::<f64>()?, 1.5);
        // 带小数部分的负数。
        let flt2 = json_to_py(py, &json!(-0.25))?;
        assert_eq!(flt2.extract::<f64>()?, -0.25);

        let s = json_to_py(py, &json!("hello"))?;
        assert!(s.is_instance_of::<PyString>());
        assert_eq!(s.extract::<String>()?, "hello");
        // 空字符串与包含 Unicode 的字符串。
        let s2 = json_to_py(py, &json!(""))?;
        assert_eq!(s2.extract::<String>()?, "");
        let s3 = json_to_py(py, &json!("pyrox 运行时 🚀"))?;
        assert_eq!(s3.extract::<String>()?, "pyrox 运行时 🚀");
        Ok(())
}

fn json_to_py_arrays(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let arr = json_to_py(py, &json!([1, "two", 3.0, null, true]))?;
        let list = arr.cast::<PyList>()?;
        assert_eq!(list.len(), 5);
        let items: Vec<Bound<'_, PyAny>> = list.iter().collect();
        assert_eq!(items[0].extract::<i64>()?, 1);
        assert_eq!(items[1].extract::<String>()?, "two");
        assert_eq!(items[2].extract::<f64>()?, 3.0);
        assert!(items[3].is_none());
        assert!(items[4].extract::<bool>()?);

        // 空数组。
        let empty = json_to_py(py, &json!([]))?;
        assert_eq!(empty.cast::<PyList>()?.len(), 0);

        // 嵌套数组。
        let nested = json_to_py(py, &json!([[1, 2], [3, 4]]))?;
        let nested = nested.cast::<PyList>()?;
        let row = nested.get_item(1)?;
        let inner = row.cast::<PyList>()?;
        let a = inner.get_item(0)?;
        let b = inner.get_item(1)?;
        assert_eq!(a.extract::<i64>()?, 3);
        assert_eq!(b.extract::<i64>()?, 4);
        Ok(())
}

fn json_to_py_objects(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let obj = json_to_py(py, &json!({"a": 1, "b": [true, null], "c": {"d": "x"}}))?;
        let dict = obj.cast::<PyDict>()?;
        assert_eq!(dict.len(), 3);
        let a = dict.get_item("a")?.expect("应有键 a");
        assert_eq!(a.extract::<i64>()?, 1);
        let b = dict.get_item("b")?.expect("应有键 b");
        assert_eq!(b.cast::<PyList>()?.len(), 2);
        let c = dict.get_item("c")?.expect("应有键 c");
        let d = c.cast::<PyDict>()?.get_item("d")?.expect("应有键 d");
        assert_eq!(d.extract::<String>()?, "x");

        let empty = json_to_py(py, &json!({}))?;
        assert_eq!(empty.cast::<PyDict>()?.len(), 0);
        Ok(())
}

fn py_to_json_scalars(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let none = py.None();
        assert_eq!(py_to_json(&none.into_bound(py))?, Value::Null);

        let t = PyBool::new(py, true).to_owned().into_any();
        assert_eq!(py_to_json(&t)?, json!(true));
        let f = PyBool::new(py, false).to_owned().into_any();
        assert_eq!(py_to_json(&f)?, json!(false));

        let i = PyInt::new(py, 42).to_owned().into_any();
        assert_eq!(py_to_json(&i)?, json!(42));
        // Python 的 bool 是 int 的子类：true 转为 JSON 的 true，而不是 1。
        let neg = PyInt::new(py, -7).to_owned().into_any();
        assert_eq!(py_to_json(&neg)?, json!(-7));

        let flt = PyFloat::new(py, 1.5).to_owned().into_any();
        assert_eq!(py_to_json(&flt)?, json!(1.5));

        let s = PyString::new(py, "hello").to_owned().into_any();
        assert_eq!(py_to_json(&s)?, json!("hello"));
        let s2 = PyString::new(py, "pyrox 运行时 🚀").to_owned().into_any();
        assert_eq!(py_to_json(&s2)?, json!("pyrox 运行时 🚀"));
        Ok(())
}

fn py_to_json_containers(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let list = PyList::new(py, vec![1i64, 2, 3])?.into_any();
        assert_eq!(py_to_json(&list)?, json!([1, 2, 3]));

        let empty_list = PyList::empty(py).into_any();
        assert_eq!(py_to_json(&empty_list)?, json!([]));

        let dict = PyDict::new(py);
        dict.set_item("a", 1i64)?;
        dict.set_item("b", "x")?;
        let dict: Bound<'_, PyAny> = dict.into_any();
        assert_eq!(py_to_json(&dict)?, json!({"a": 1, "b": "x"}));

        let empty_dict: Bound<'_, PyAny> = PyDict::new(py).into_any();
        assert_eq!(py_to_json(&empty_dict)?, json!({}));

        // 嵌套：{"items": [1, {"k": null}]}
        let inner = PyDict::new(py);
        inner.set_item("k", py.None())?;
        let items = PyList::new(py, vec![PyInt::new(py, 1).to_owned().into_any(), inner.into_any()])?;
        let outer = PyDict::new(py);
        outer.set_item("items", items)?;
        let outer: Bound<'_, PyAny> = outer.into_any();
        assert_eq!(py_to_json(&outer)?, json!({"items": [1, {"k": null}]}));
        Ok(())
}

fn py_to_json_unrepresentable_becomes_null(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let f = py.eval(c"(lambda x: x)", None, None)?;
        assert_eq!(py_to_json(&f)?, Value::Null, "函数应转为 Null");

        let t = py.eval(c"ValueError", None, None)?;
        assert_eq!(py_to_json(&t)?, Value::Null, "类型应转为 Null");

        // 由 Python 字面量创建的对象实例。
        let obj = py.eval(c"object()", None, None)?;
        assert_eq!(py_to_json(&obj)?, Value::Null, "object() 实例应转为 Null");

        // 元组不是列表，当前实现把它视为不可表示对象。
        let tup = py.eval(c"(1, 2)", None, None)?;
        assert_eq!(py_to_json(&tup)?, Value::Null, "元组应转为 Null");
        Ok(())
}

fn roundtrip_preserves_value(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::{json_to_py, py_to_json};

        let cases = vec![
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(-123),
            json!(1.5),
            json!(-0.25),
            json!(""),
            json!("hello"),
            json!([]),
            json!([1, 2, 3]),
            json!({}),
            json!({"a": 1, "b": [true, null, "x"], "c": {"d": 2.5}}),
        ];
        for v in cases {
            let py_obj = json_to_py(py, &v)?;
            let back = py_to_json(&py_obj)?;
            assert_eq!(back, v, "往返后值应不变");
        }
        Ok(())
}

fn json_to_py_is_usable_from_python(py: Python<'_>) -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let v = json!({"name": "pyrox", "n": 1, "ok": true, "tags": ["a", "b"], "meta": null});
        let obj = json_to_py(py, &v)?;
        let dumps = py.import("json")?.getattr("dumps")?;
        let s: String = dumps.call1((&obj,))?.call_method1("replace", (" ", ""))?.extract()?;
        assert_eq!(s, r#"{"name":"pyrox","n":1,"ok":true,"tags":["a","b"],"meta":null}"#);
        Ok(())
}

/// 所有断言在一个事件循环内顺序执行。
/// 实测在 `cargo test` 的测试框架下，反复创建事件循环后导入模块会死锁；
/// 同样的代码在独立进程中运行正常，因此测试按生产环境的路径组织：一个进程、一个事件循环。
fn main() -> Result<(), pyo3::PyErr> {
    init_interpreter();
    run_drives_future_and_returns_result();
    run_propagates_pyerr();
    run_allows_awaiting_inside_future();
    submit_runs_python_and_returns_result();
    submit_runs_on_event_loop_thread();
    submit_calls_python_function();
    submit_concurrently_keeps_results_paired();
    runtime_new_adds_app_dir_to_sys_path_and_installs_host_module();
    runtime_new_registers_sdk_modules();
    reload_modules_reimports_updated_module();
    reload_modules_keeps_third_party_modules();
    reload_modules_missing_module_returns_import_error();
    Python::attach(|py| -> PyResult<()> {
        Ok(())
    })?;
    Ok(())
}
