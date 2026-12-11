//! bin 形态下显式初始化 CPython。
//!
//! PyO3 默认的自动初始化使用编译期推导的路径，在 uv 管理的 Python 下
//! 会因找不到标准库而崩溃（Failed to import encodings module）。
//! 这里在任何 PyO3 调用之前，用底层 PyConfig 完成初始化。

use std::ffi::CString;
use std::path::{Path, PathBuf};

use pyo3::ffi::PyStatus;

/// 解释器初始化所需的路径，全部来自项目的 `.venv`。
#[derive(Debug, Clone)]
pub struct InterpreterPaths {
    /// 基础解释器的 bin 目录，来自 `pyvenv.cfg` 的 `home`。
    pub home: PathBuf,
    /// `.venv` 的 site-packages 目录。
    pub site_packages: PathBuf,
    /// `.venv/bin/python`，作为 `sys.executable`。
    pub python: PathBuf,
}

impl InterpreterPaths {
    pub fn from_venv(venv: &Path) -> Result<Self, String> {
        let cfg = std::fs::read_to_string(venv.join("pyvenv.cfg"))
            .map_err(|e| format!("读取 {} 失败: {e}", venv.join("pyvenv.cfg").display()))?;
        // pyvenv.cfg 的 home 指向基础解释器的 bin 目录；
        // PyConfig.home 需要的是解释器的根目录，CPython 据此推导 lib/python3.x 的位置。
        let bin_dir = cfg
            .lines()
            .find_map(|l| l.strip_prefix("home = ").map(str::to_string))
            .ok_or("pyvenv.cfg 中没有 home 行")?;
        let home = PathBuf::from(bin_dir)
            .parent()
            .ok_or("pyvenv.cfg 的 home 没有上级目录")?
            .to_path_buf();

        let python = venv.join("bin").join("python");
        let ver = std::fs::read_dir(venv.join("lib"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .find(|n| n.starts_with("python3."))
            .ok_or(".venv/lib 下没有 python3.* 目录")?;
        let site_packages = venv.join("lib").join(ver).join("site-packages");

        Ok(Self {
            home: PathBuf::from(home),
            site_packages,
            python,
        })
    }
}

fn set_wide(cfg: *mut pyo3::ffi::PyConfig, field: &str, value: &Path) -> Result<(), String> {
    let c = CString::new(value.to_string_lossy().as_bytes())
        .map_err(|_| format!("{field} 路径含非法字符"))?;
    // SAFETY: cfg 由 PyConfig_InitPythonConfig 初始化；field 是 cfg 中真实存在的 wchar_t* 字段。
    let status = unsafe {
        let slot = match field {
            "home" => &raw mut (*cfg).home,
            "program_name" => &raw mut (*cfg).program_name,
            _ => unreachable!(),
        };
        pyo3::ffi::PyConfig_SetBytesString(cfg, slot, c.as_ptr())
    };
    check(status, field)
}

fn check(status: PyStatus, what: &str) -> Result<(), String> {
    if unsafe { pyo3::ffi::PyStatus_Exception(status) } != 0 {
        // PyStatus 带有 CPython 给出的错误信息，取出来便于定位问题。
        let msg = unsafe {
            if status.err_msg.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(status.err_msg).to_string_lossy().into_owned()
            }
        };
        return Err(format!("PyConfig {what} 失败: {msg}"));
    }
    Ok(())
}

/// 初始化解释器。必须在任何 PyO3 调用之前执行，且每个进程只执行一次。
pub fn initialize(paths: &InterpreterPaths) -> Result<(), String> {
    if unsafe { pyo3::ffi::Py_IsInitialized() } != 0 {
        return Ok(());
    }
    // 热更新会反复导入项目模块，字节码缓存没有收益，它的写入还会触发文件监听。
    std::env::set_var("PYTHONDONTWRITEBYTECODE", "1");
    let site = CString::new(paths.site_packages.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: cfg 经 PyConfig_InitPythonConfig 初始化后按文档填写，再交给 Py_InitializeFromConfig。
    let status = unsafe {
        let mut cfg: std::mem::MaybeUninit<pyo3::ffi::PyConfig> = std::mem::MaybeUninit::zeroed();
        pyo3::ffi::PyConfig_InitPythonConfig(cfg.as_mut_ptr());
        let cfg = cfg.as_mut_ptr();
        // 基础解释器目录：CPython 据此推导标准库与 lib-dynload 的位置。
        if let Err(e) = set_wide(cfg, "home", &paths.home) {
            pyo3::ffi::PyConfig_Clear(cfg);
            return Err(e);
        }
        // sys.executable 指向 venv 的 python，而不是宿主二进制。
        if let Err(e) = set_wide(cfg, "program_name", &paths.python) {
            pyo3::ffi::PyConfig_Clear(cfg);
            return Err(e);
        }
        // 在默认路径的基础上追加 site-packages，不覆盖标准库。
        if let Err(e) = check(
            pyo3::ffi::PyConfig_SetBytesString(cfg, &raw mut (*cfg).pythonpath_env, site.as_ptr()),
            "pythonpath_env",
        ) {
            pyo3::ffi::PyConfig_Clear(cfg);
            return Err(e);
        }
        let st = pyo3::ffi::Py_InitializeFromConfig(cfg);
        pyo3::ffi::PyConfig_Clear(cfg);
        st
    };
    check(status, "Py_InitializeFromConfig")
}

/// 返回可直接传给日志的路径摘要。
pub fn describe(paths: &InterpreterPaths) -> String {
    format!(
        "home={} site-packages={}",
        paths.home.display(),
        paths.site_packages.display()
    )
}
