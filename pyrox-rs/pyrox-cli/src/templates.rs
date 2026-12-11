//! 工程模板。所有生成文件的内容集中在这里，命令实现只负责落盘。
//!
//! 工程名同时出现在四种位置，按下述规则转换：
//! - Cargo 包名、二进制名、Python 发行包名（`pyproject.toml` 的 `name`）保留原样的 `<NAME>`，可含 `-`；
//! - Rust 标识符（`#[pymodule]` 所在的函数名）与 Python import 名（`python/` 下的包目录、
//!   `module-name`、`from ... import`）把 `-` 换成 `_`，否则不是合法的标识符。

use std::path::Path;

use crate::util::{self, ident, Result};

/// 一个工程的名称及其派生形式。
pub struct Names {
    /// 原样的工程名，可含 `-`，用于 Cargo 包名、二进制名、发行包名。
    pub name: String,
    /// `-` 换成 `_`，用于 Rust 标识符与 Python import 名。
    pub ident: String,
}

impl Names {
    pub fn new(name: &str) -> Result<Names> {
        util::validate_project_name(name)?;
        Ok(Names {
            name: name.to_string(),
            ident: ident(name),
        })
    }

    /// 混合工程里 Python 入口包的 import 名，也是 `python/` 下的目录名。
    fn python_package(&self) -> &str {
        &self.ident
    }

    /// maturin 生成的扩展模块名，形如 `demo_rs._demo_rs`。
    fn module_name(&self) -> String {
        format!("{}._{}", self.ident, self.ident)
    }
}

/// 解析 `PYROX_CORE_CRATE` 环境变量：本地开发时把 `pyrox-core` 依赖指向该目录。
fn pyrox_core_dependency() -> String {
    match std::env::var("PYROX_CORE_CRATE") {
        Ok(path) if !path.trim().is_empty() => {
            format!(
                "pyrox-core = {{ path = \"{path}\", default-features = false }}",
                path = path.trim()
            )
        }
        _ => r#"pyrox-core = { version = "0.1", default-features = false }"#.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 纯 Python 工程
// ---------------------------------------------------------------------------

pub fn gitignore() -> &'static str {
    ".venv/\n__pycache__/\n*.pyc\ndist/\ntarget/\n"
}

/// 纯 Python 工程的 `pyproject.toml`。
pub fn pyproject_python(name: &Names) -> String {
    format!(
        r#"[project]
name = "{name}"
version = "0.1.0"
requires-python = ">=3.12"
dependencies = ["pyrox>=0.1", "pyrox-core>=0.1"]

[tool.uv]
package = false
"#,
        name = name.name
    )
}

/// 混合工程在 `pyproject.toml` 末尾追加的两节。
pub fn pyproject_maturin_sections(name: &Names) -> String {
    format!(
        r#"
[build-system]
requires = ["maturin>=1.0,<2.0"]
build-backend = "maturin"

[tool.maturin]
bindings = "pyo3"
no-default-features = true
features = ["whl"]
module-name = "{module}"
python-source = "python"
"#,
        module = name.module_name()
    )
}

pub fn gateway_config_py() -> &'static str {
    r#""""声明式拓扑：修改本文件或 app/ 下的代码后，引擎会自动重新加载。"""
from pyrox import GatewayConfig, Route, Upstream

from app import handlers

CONFIG = GatewayConfig(routes=[
    Route(path="/api/hello", upstream=Upstream.local(handler=handlers.hello)),
])
"#
}

pub fn handlers_py() -> &'static str {
    r#""""业务 handler：接收 ctx 字典（含 method、path、query、headers），返回字典作为 JSON 响应。"""

VERSION = 1


async def hello(ctx: dict) -> dict:
    return {"message": "hello from pyrox", "version": VERSION, "path": ctx["path"]}
"#
}

pub fn test_app_py() -> &'static str {
    r#""""端到端测试：先 pyrox serve 启动服务，再运行 pytest。"""
import urllib.request


def test_hello():
    with urllib.request.urlopen("http://127.0.0.1:8080/api/hello", timeout=5) as resp:
        assert resp.status == 200
"#
}

// ---------------------------------------------------------------------------
// 混合工程
// ---------------------------------------------------------------------------

/// 混合工程的 `Cargo.toml`。
pub fn cargo_toml(name: &Names) -> String {
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[[bin]]
name = "{name}"
path = "src/main.rs"
required-features = ["bin"]

[features]
default = ["bin"]
bin = ["pyo3/auto-initialize"]
whl = ["pyo3/extension-module"]

[dependencies]
{pyrox_core}
pyo3 = {{ version = "0.30", default-features = false }}
pyo3-async-runtimes = {{ version = "0.30", features = ["tokio-runtime"] }}
"#,
        name = name.name,
        pyrox_core = pyrox_core_dependency()
    )
}

pub fn main_rs() -> &'static str {
    r#"fn main() {
    let args: Vec<String> = std::env::args().collect();
    let project_dir = std::fs::canonicalize(args.get(1).map(String::as_str).unwrap_or(".")).expect("项目目录不存在");
    let listen = std::env::var("PYROX_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let engine = pyrox_core::Engine::new(&project_dir, &listen)
        .app_dir(project_dir.join("app"))
        .config(project_dir.join("config"), "gateway_config");
    if let Err(e) = engine.init_interpreter() {
        eprintln!("初始化解释器失败: {e}");
        std::process::exit(1);
    }
    if let Err(e) = pyo3::Python::attach(|py| pyo3_async_runtimes::tokio::run(py, engine.serve_config())) {
        eprintln!("引擎退出: {e}");
        std::process::exit(1);
    }
}
"#
}

/// 混合工程的 `src/lib.rs`：whl 形态的入口。
pub fn lib_rs(name: &Names) -> String {
    format!(
        r#"use pyo3::prelude::*;

#[pymodule(name = "_{ident}")]
fn {ident}(m: &Bound<'_, PyModule>) -> PyResult<()> {{
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    Ok(())
}}

/// whl 形态的入口：由 python -m {package} 调用，在主线程上驱动事件循环。
#[pyfunction]
fn serve<'py>(event_loop: Bound<'py, PyAny>, project_dir: &str, listen: &str) -> PyResult<()> {{
    pyrox_core::python_entry::serve(event_loop, project_dir, "config", "gateway_config", listen)
}}
"#,
        ident = name.ident,
        package = name.python_package()
    )
}

pub fn python_init_py() -> &'static str {
    ""
}

pub fn python_main_py(name: &Names) -> String {
    format!(
        r#""""python -m {package} <项目目录> [--listen 地址]：whl 形态的入口。"""
import asyncio
import sys

from {package} import _{ident} as native


def main() -> None:
    project_dir = sys.argv[1] if len(sys.argv) > 1 else "."
    listen = sys.argv[sys.argv.index("--listen") + 1] if "--listen" in sys.argv else "127.0.0.1:8080"
    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    native.serve(loop, project_dir, listen)


if __name__ == "__main__":
    main()
"#,
        package = name.python_package(),
        ident = name.ident
    )
}

/// 纯 Python 工程 bin 目录包里的启动脚本。`main_program` 是目录包里宿主二进制的文件名，
/// 目录包自身作为项目目录（其中需要有 `config/` 与 `app/`）。
pub fn start_sh(main_program: &str) -> String {
    format!(
        r#"#!/bin/sh
exec "$(dirname "$0")/{main_program}" "$(dirname "$0")" --listen "${{PYROX_LISTEN:-127.0.0.1:8080}}"
"#,
        main_program = main_program
    )
}

// ---------------------------------------------------------------------------
// adopt
// ---------------------------------------------------------------------------

/// `pyrox adopt` 生成的接入说明，列出需要手工加入 `src/main.rs` 的代码片段。
pub fn adopt_readme() -> String {
    r#"# 接入 Pyrox

本文件由 `pyrox adopt` 生成。以下不需要改动已有代码的事情已经完成：

- 备份 `Cargo.toml` 为 `Cargo.toml.bak`，并在 `Cargo.toml` 中补上 `[lib]` 的 `crate-type`、`bin` / `whl` 特性，
  以及 `pyrox-core`、`pyo3`、`pyo3-async-runtimes` 三项依赖。
- 创建 `src/lib.rs`（whl 形态的入口 `python -m <NAME>`）、`python/<NAME>/`、`config/gateway_config.py` 与 `app/`。
- 在 `pyproject.toml` 中加入 maturin 构建配置。

**已有的 Rust 源文件都没有被修改。** 引擎不会自动改已有的 `main.rs`，下面的步骤需要手工完成。

## 1. 在 `src/main.rs` 中启动引擎

在任何 pyo3 调用之前初始化解释器，然后把现有的 axum `Router` 用 `fallback_service` 挂上 Pyrox 子框架。
原有路由保持不变，只有它们都不匹配的请求才会进入 Pyrox：

```rust
// 1. 在任何 pyo3 调用之前：
let engine = pyrox_core::Engine::new(".", "127.0.0.1:8080")
    .app_dir("app")
    .config("config", "gateway_config");
engine.init_interpreter()?;
// 2. 把现有的 axum::Router 用 fallback_service 挂上 Pyrox 子框架，原有路由保持不变：
let app = existing_router.fallback_service(engine.pyrox_service()?);
// 3. 服务结束时（可选）：
engine.shutdown().await?;
```

> 注意：上面的 `engine.pyrox_service()` 与 `engine.shutdown()` 这两个接口目前还不存在，
> 将由 pyrox-core 的后续版本提供。在它们可用之前，这段代码无法编译，请先不要合入。

## 2. 声明路由

编辑 `config/gateway_config.py`，用 `Route` / `Upstream` 描述拓扑；业务 handler 放在 `app/` 下。
修改这两个位置后引擎会自动重新加载。

## 3. 运行与构建

- `pyrox serve`：同步 uv 环境后以 `cargo run --features bin -- <项目目录>` 启动。
- `pyrox build --target whl`：经 maturin 编译出 wheel，安装后以 `python -m <NAME> <项目目录>` 启动。
- `pyrox build --target bin`：编译出原生可执行文件。

如果想撤销接入，用 `Cargo.toml.bak` 覆盖 `Cargo.toml`，并删除 `src/lib.rs`、`python/`、`config/`、`app/`。
"#
    .to_string()
}

/// 把一组文件写入 `root` 下：`相对路径 -> 内容`。`skip_existing` 为真时跳过已有文件，
/// 并返回被跳过的相对路径。
pub fn write_files(
    root: &Path,
    files: &[(&str, &str)],
    skip_existing: bool,
) -> Result<Vec<String>> {
    let mut skipped = Vec::new();
    for (relative, content) in files {
        let path = root.join(relative);
        if skip_existing && path.exists() {
            skipped.push(relative.to_string());
            continue;
        }
        util::write_file(&path, content)?;
    }
    Ok(skipped)
}
