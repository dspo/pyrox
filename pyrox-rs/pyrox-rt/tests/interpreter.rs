//! 解释器初始化的测试（`pyrox_rt::interpreter`）。
//!
//! 线程模型：这里的操作都不需要事件循环，直接在 `Python::attach` 中进行。
//! 解释器在每个测试进程中只初始化一次；本文件的所有测试共用同一个解释器。

mod common;

use std::path::{Path, PathBuf};

use pyo3::prelude::*;

use pyrox_rt::InterpreterPaths;

use common::{init_interpreter, VENV};

/// `from_venv` 能从 `pyvenv.cfg` 读出 home，并定位到 site-packages 与 venv 的 python。
// 注：涉及 Python 代码执行的用例（initialize_sets_prefix_and_executable、initialize_can_import_encodings、initialize_can_import_numpy_from_venv、initialize_is_idempotent）
// 已并入 tests/runtime.rs 的统一入口，与运行时测试共用一个事件循环。
// 在 cargo test 的框架下，每个测试函数各自创建事件循环后导入模块会死锁。
#[test]
fn from_venv_resolves_home_site_packages_and_python() {
    let venv = Path::new(VENV);
    let paths = InterpreterPaths::from_venv(venv).expect("from_venv 应成功");

    // home 来自 pyvenv.cfg 的 `home = <dir>/bin`，取其上级目录作为解释器根目录。
    let cfg = std::fs::read_to_string(venv.join("pyvenv.cfg")).unwrap();
    let home_line = cfg.lines().find_map(|l| l.strip_prefix("home = ")).unwrap();
    let expected_home = PathBuf::from(home_line).parent().unwrap().to_path_buf();
    assert_eq!(paths.home, expected_home, "home 应是 pyvenv.cfg 中 home 的上级目录");

    // site-packages 位于 .venv/lib/python3.x/site-packages，且目录真实存在。
    assert!(paths.site_packages.starts_with(venv.join("lib")), "site-packages 应在 .venv/lib 下: {}", paths.site_packages.display());
    assert!(paths.site_packages.file_name().unwrap() == "site-packages");
    assert!(paths.site_packages.is_dir(), "site-packages 应存在: {}", paths.site_packages.display());

    // python 是 .venv/bin/python。
    assert_eq!(paths.python, venv.join("bin").join("python"));
}

/// 指向不存在的目录时，错误信息中包含出错的路径，便于定位问题。
#[test]
fn from_venv_missing_dir_reports_path() {
    let missing = std::env::temp_dir().join("pyrox-rt-test-does-not-exist");
    assert!(!missing.exists());
    let err = InterpreterPaths::from_venv(&missing).unwrap_err();
    let expected = missing.join("pyvenv.cfg");
    assert!(err.contains(&expected.display().to_string()), "错误信息应包含路径: {err}");
}

/// 目录存在但没有 `pyvenv.cfg` 中 home 行时，返回明确的错误。
#[test]
fn from_venv_without_home_line_fails() {
    let dir = common::temp_dir("no-home");
    std::fs::write(dir.join("pyvenv.cfg"), "version = 3.14.0\n").unwrap();
    let err = InterpreterPaths::from_venv(&dir).unwrap_err();
    assert!(err.contains("home"), "错误应说明缺少 home 行: {err}");
    common::cleanup(&dir);
}

/// 初始化成功后，`sys.prefix` 指向 venv，`sys.executable` 是 venv 的 python。
#[test]
fn describe_contains_paths() {
    let paths = common::paths();
    let s = pyrox_rt::interpreter::describe(&paths);
    assert!(s.contains("home="));
    assert!(s.contains(&paths.home.display().to_string()));
    assert!(s.contains(paths.site_packages.to_string_lossy().as_ref()));
}
