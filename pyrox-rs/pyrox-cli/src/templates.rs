//! 工程模板。所有生成文件的内容集中在这里，命令实现只负责落盘。
//!
//! 工程名同时出现在多种位置，按下述规则转换：
//! - Cargo 包名、二进制名、Python 发行包名（`pyproject.toml` 的 `name`）保留原样的 `<NAME>`，可含 `-`；
//! - Rust 标识符与 Python import 名把 `-` 换成 `_`，否则不是合法的标识符。
//!
//! 目录约定（`Engine::from_env()` 据此定位）：
//! - `app/handlers/` 业务 handler（Python 包）
//! - `app/config/gateway_config.py` 声明式拓扑
//! - `crates/<name>_sdk/` 可选的 Rust SDK，用 `#[pyrox::sdk]` 暴露给 Python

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
}

/// 解析 `PYROX_CORE_CRATE` 环境变量：本地开发时把 `pyrox-core` 依赖指向该目录。
fn pyrox_core_dependency() -> String {
    match std::env::var("PYROX_CORE_CRATE") {
        Ok(path) if !path.trim().is_empty() => {
            format!("pyrox = {{ path = \"{}\", package = \"pyrox-core\", default-features = false }}", path.trim())
        }
        _ => r#"pyrox = { package = "pyrox-core", git = "https://github.com/dspo/pyrox", branch = "main", default-features = false }"#.to_string(),
    }
}

/// snake_case → CamelCase，用于生成 Rust 类型名。
fn to_camel(s: &str) -> String {
    s.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 纯 Python 工程
// ---------------------------------------------------------------------------

pub fn gitignore() -> &'static str {
    ".venv/\n__pycache__/\n*.pyc\ndist/\ntarget/\n.mt-token.json\n"
}

/// 纯 Python 工程的 `pyproject.toml`。
pub fn pyproject_python(name: &Names) -> String {
    format!(
        r#"[project]
name = "{name}"
version = "0.1.0"
requires-python = ">=3.14"
dependencies = ["pyrox>=0.1"]

[tool.uv]
package = false
"#,
        name = name.name
    )
}

/// 混合工程追加到 `pyproject.toml` 的部分。当前模板不再需要，保留空实现以兼容调用方。
pub fn pyproject_maturin_sections(_name: &Names) -> &'static str {
    ""
}

pub fn gateway_config_py() -> &'static str {
    r#""""声明式拓扑：修改本文件或 app/ 下的代码后，引擎会自动重新加载。

路由有两种等价的写法：在 app/handlers/views.py 里用 @get / @post 装饰器声明，
或者在这里显式定义 Route -> Upstream。两种可以混用。
"""
from pyrox import GatewayConfig, Route, Upstream, collect_routes

from handlers import views

CONFIG = GatewayConfig(routes=[
    *collect_routes(views),  # 装饰器声明的路由
])
"#
}

pub fn handlers_py() -> &'static str {
    r#""""业务 handler。修改本文件后引擎会自动重新加载，无需重启。"""
from pyrox import get


@get("/api/hello")
async def hello(name: str = "world") -> dict:
    """路径参数与查询参数按签名绑定：name 来自 ?name=...，类型由注解保证。"""
    return {"message": f"hello, {name}"}


@get("/api/echo/{tag}")
async def echo(tag: str, verbose: bool = False) -> dict:
    """{tag} 是路径参数；verbose 从查询字符串解析为布尔值。"""
    return {"tag": tag, "verbose": verbose}
"#
}

pub fn test_app_py() -> &'static str {
    r#""""端到端测试：先 pyrox serve 启动服务，再运行 pytest。"""
import json
import urllib.parse
import urllib.request

BASE = "http://127.0.0.1:8080"


def get(path: str, **params) -> dict:
    query = urllib.parse.urlencode(params)
    with urllib.request.urlopen(f"{BASE}{path}?{query}", timeout=5) as resp:
        return json.loads(resp.read())


def test_hello_default():
    assert get("/api/hello") == {"message": "hello, world"}


def test_hello_with_name():
    assert get("/api/hello", name="pyrox") == {"message": "hello, pyrox"}


def test_path_and_query_params():
    assert get("/api/echo/red", verbose="true") == {"tag": "red", "verbose": True}
"#
}

// ---------------------------------------------------------------------------
// 混合工程：宿主 + SDK crate
// ---------------------------------------------------------------------------

/// 宿主的 `Cargo.toml`。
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

[dependencies]
{pyrox_core}
pyrox-rt = {{ git = "https://github.com/dspo/pyrox", branch = "main", default-features = false }}
pyo3 = {{ version = "0.30", default-features = false, features = ["serde"] }}
thiserror = "2"
{ident}_sdk = {{ path = "crates/{ident}_sdk" }}
"#,
        name = name.name,
        ident = name.ident,
        pyrox_core = pyrox_core_dependency()
    )
}

    /// 宿主的 `src/main.rs`：声明 SDK，启动引擎。
    pub fn main_rs(name: &Names) -> String {
        format!(
            r#"//! 应用入口：声明 SDK，启动引擎。路由与业务代码在 app/ 下，由 Python 编写。

fn main() {{
    if let Err(e) = pyrox::Engine::from_env().sdk({ident}::SDK).run() {{
        eprintln!("{{e}}");
        std::process::exit(1);
    }}
}}
"#,
            ident = name.ident
        )
    }

/// 宿主的 `src/lib.rs`：转交 SDK crate 的注册信息。
pub fn lib_rs(name: &Names) -> String {
    format!(
        r#"//! 宿主的库：把 SDK crate 的注册信息转交给 main.rs。
//! SDK 本身在 crates/{ident}_sdk/ 中，用 #[pyrox::sdk] 暴露给 Python。

pub use {ident}_sdk::SDK;
"#,
        ident = name.ident
    )
}

/// SDK crate 的 `Cargo.toml`。
pub fn sdk_cargo_toml(name: &Names) -> String {
    format!(
        r#"[package]
name = "{ident}_sdk"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
pyrox = {{ git = "https://github.com/dspo/pyrox", branch = "main" }}
pyrox-rt = {{ git = "https://github.com/dspo/pyrox", branch = "main", default-features = false }}
pyo3 = {{ version = "0.30", default-features = false, features = ["serde"] }}
thiserror = "2"
"#,
        ident = name.ident
    )
}

/// SDK crate 的 `pyproject.toml`，供 maturin 构建与 `cargo pyrox develop` 识别。
pub fn sdk_pyproject_toml(name: &Names) -> String {
    format!(
        r#"[build-system]
requires = ["maturin>=1.0,<2.0"]
build-backend = "maturin"

[project]
name = "{ident}-sdk"
version = "0.1.0"
requires-python = ">=3.14"

[tool.maturin]
module-name = "{ident}_sdk._native"
python-source = "python"
"#,
        ident = name.ident
    )
}

/// SDK crate 的 `src/lib.rs`：用宏把 Rust 方法变成 Python 模块。
pub fn sdk_lib_rs(name: &Names) -> String {
    format!(
        r#"//! 暴露给 Python 的 SDK：Python 侧 `import {ident}_sdk` 即可调用。
//! 存根由宏生成，IDE 可补全；运行时方法体在编译的 _native 模块中。

use pyo3::prelude::*;

/// SDK 的错误类型。实现 Into<PyErr> 后，宏会把它转成 Python 异常。
#[derive(Debug, thiserror::Error)]
pub enum SdkError {{
#[error("sdk error: {{0}}")]
Other(String),
}}

impl From<SdkError> for PyErr {{
fn from(e: SdkError) -> Self {{
    pyo3::exceptions::PyRuntimeError::new_err(e.to_string())
}}
}}

#[pyrox::class]
#[derive(Clone)]
pub struct {class} {{
factor: i64,
}}

#[pyrox::sdk(name = "{ident}_sdk")]
impl {class} {{
#[new]
#[pyo3(signature = (factor=None))]
fn new(factor: Option<i64>) -> PyResult<Self> {{
    Ok({class} {{ factor: factor.unwrap_or(1) }})
}}

/// 示例：Python 侧 `await sdk.multiply(3, 4)`。
async fn multiply(&self, a: i64, b: i64) -> Result<i64, SdkError> {{
    Ok(a * b * self.factor)
}}
}}
"#,
        ident = name.ident,
        class = to_camel(&name.ident)
    )
}

    /// SDK crate 的 `Cargo.toml`。
pub fn adopt_readme() -> String {
    r#"# 接入 Pyrox

本项目已接入 [Pyrox](https://github.com/dspo/pyrox)：Rust 负责宿主与 SDK，Python 负责路由与业务逻辑。

## 启动

在 `src/main.rs` 中启动引擎：

```rust
fn main() {
    if let Err(e) = pyrox::Engine::from_env().sdk(crate::SDK).run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
```

`Engine::from_env()` 按目录约定定位：`app/handlers/` 是业务 handler，`app/config/gateway_config.py` 是路由声明。

## 开发 SDK

修改 `crates/<name>_sdk/src/lib.rs` 后，运行 `cargo pyrox develop` 把 SDK 安装到 `.venv`：
Python 代码可以直接 `import`，IDE 也能补全。

## 路由

在 `app/handlers/views.py` 中用 `@get` / `@post` 装饰器声明路由，参数按签名绑定。
修改后引擎自动重新加载。
"#.to_string()
}

/// 纯 Python 工程 `build --target bin` 目录包的启动脚本。
pub fn start_sh(_main_program: &str) -> String {
    format!(
        r#"#!/bin/sh
# 启动预编译的 Pyrox 引擎。目录包内含 .venv 与配置，不依赖外部 Python。
set -e
cd "$(dirname "$0")"
exec ./.venv/bin/python -m pyrox . --listen "${{PYROX_LISTEN:-127.0.0.1:8080}}" "$@"
"#
    )
}

/// 把一组文件写到 `root` 下；`skip_existing` 时不覆盖已有文件，返回被跳过的路径。
pub fn write_files(root: &Path, files: &[(&str, &str)], skip_existing: bool) -> Result<Vec<String>> {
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
