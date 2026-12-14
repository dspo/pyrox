//! 集成测试共用的辅助函数。
//!
//! 解释器在整个测试进程中只能初始化一次；`interpreter::initialize` 内部有 `Py_IsInitialized`
//! 检查，因此每个测试都可以调用 [`init_interpreter`]。各测试二进制是独立的进程，
//! 所以每个文件开头调用一次即可，重复调用也没有副作用。
//!
//! 每个测试文件只用到其中一部分辅助函数，因此整体允许 dead_code。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pyo3::prelude::*;
use pyo3::types::{PyList, PyModule};
use pyrox_rt::InterpreterPaths;

/// 虚拟环境目录：由 `PYO3_PYTHON`（指向 `<venv>/bin/python`）推导，CI 与本地共用同一逻辑。
pub fn venv() -> PathBuf {
    let python = std::env::var("PYO3_PYTHON").expect("未设置 PYO3_PYTHON");
    Path::new(&python)
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .expect("PYO3_PYTHON 应指向 <venv>/bin/python")
}

/// 解释器路径：从 venv 的 `pyvenv.cfg` 推导。
pub fn paths() -> InterpreterPaths {
    InterpreterPaths::from_venv(&venv()).expect("解析 .venv 失败")
}

/// 初始化解释器（幂等），并返回路径。
pub fn init_interpreter() -> InterpreterPaths {
    let paths = paths();
    pyrox_rt::interpreter::initialize(&paths).expect("初始化解释器失败");
    paths
}

/// 创建一个唯一的临时目录，供调用方写入文件。返回的路径已存在。
pub fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("pyrox-rt-test-{tag}-{pid}-{n}"));
    std::fs::create_dir_all(&dir).expect("创建临时目录失败");
    dir
}

/// 递归删除临时目录；删除失败不影响测试结果。
pub fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// 在 Rust 侧定义一个 Python 模块并执行，返回模块对象。
/// `py` 用来编译代码，`name` 是模块名，`src` 是模块源码。
pub fn module_from_source<'py>(py: Python<'py>, name: &str, src: &str) -> PyResult<Bound<'py, PyModule>> {
    let file = format!("{name}.py");
    PyModule::from_code(py, &std::ffi::CString::new(src)?, &std::ffi::CString::new(file)?, &std::ffi::CString::new(name)?)
}

/// 构造一个只含 None 的位置参数列表，供需要一个参数的 handler 使用。
pub fn one_none_arg(py: Python<'_>) -> Py<PyAny> {
    let list = PyList::empty(py);
    list.append(py.None()).expect("append None");
    list.unbind().into_any()
}

/// 构造一个空的 Python 列表，作为 handler 的位置参数（`PyCallable::call*` 要求参数是列表）。
pub fn empty_args(py: Python<'_>) -> Py<PyAny> {
    PyList::empty(py).unbind().into_any()
}
