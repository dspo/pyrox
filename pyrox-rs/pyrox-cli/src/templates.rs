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


// ---------------------------------------------------------------------------
// 纯 Python 工程
// ---------------------------------------------------------------------------

pub fn gitignore() -> &'static str {
        include_str!("../templates/.gitignore")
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
        include_str!("../templates/gateway_config.py")
    }

pub fn handlers_init_py() -> &'static str {
        include_str!("../templates/__init__.py")
    }

pub fn handlers_py() -> &'static str {
        include_str!("../templates/views.py")
    }

pub fn test_app_py() -> &'static str {
        include_str!("../templates/test_app.py")
    }

// ---------------------------------------------------------------------------
// 混合工程：宿主 + SDK crate
// ---------------------------------------------------------------------------

/// 宿主的 `Cargo.toml`。
pub fn cargo_toml(name: &Names) -> String {
        fill(
            include_str!("../templates/Cargo.toml.tpl"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
        )
    }

    /// 宿主的 `src/main.rs`：声明 SDK，启动引擎。
    pub fn main_rs(name: &Names) -> String {
        fill(
            include_str!("../templates/src/main.rs"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
        )
    }

/// 宿主的 `src/lib.rs`：转交 SDK crate 的注册信息。
pub fn lib_rs(name: &Names) -> String {
        fill(
            include_str!("../templates/src/lib.rs"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
        )
    }

/// SDK crate 的 `Cargo.toml`。
pub fn sdk_cargo_toml(name: &Names) -> String {
        fill(
            include_str!("../templates/sdk/Cargo.toml.tpl"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
        )
    }

/// SDK crate 的 `pyproject.toml`，供 maturin 构建与 `cargo pyrox develop` 识别。
pub fn sdk_pyproject_toml(name: &Names) -> String {
        fill(
            include_str!("../templates/python-pyproject.toml"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
        )
    }

/// SDK crate 的 `src/lib.rs`：用宏把 Rust 方法变成 Python 模块。
pub fn sdk_lib_rs(name: &Names) -> String {
        fill(
            include_str!("../templates/sdk/src/lib.rs"),
            &[
                ("name", &name.name),
                ("ident", &name.ident),
                ("pyrox_core", &pyrox_core_dependency()),
                ("class", "Client"),
            ],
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

/// 用键值对替换模板中的 `{{key}}` 占位符。模板文件是纯内容，不经过 format!，
/// 因此 Cargo.toml 中的 `{}` 等字面量不需要转义。
fn fill(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (key, value) in replacements {
        out = out.replace(&format!("{{{{{key}}}}}"), value);
    }
    out
}
