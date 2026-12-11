//! `pyrox serve [PATH] [--listen ADDR]`：同步 uv 环境后以前台方式启动引擎。
//!
//! - 没有 `Cargo.toml` 的纯 Python 工程：`.venv/bin/python -m pyrox <项目目录> --listen <ADDR>`。
//! - 有 `Cargo.toml` 的混合工程：`cargo run --features bin -- <项目目录>`。

use std::path::Path;
use std::process::ExitCode;

use crate::commands::env;
use crate::util::{self, Cmd, Result};

pub fn run(path: Option<&Path>, listen: &str) -> Result<ExitCode> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    if !project.join("pyproject.toml").exists() {
        return Err(format!(
            "{} 不是 Pyrox 工程（缺少 pyproject.toml）。请先执行 pyrox init <NAME>",
            project.display()
        ));
    }
    env::ensure_venv_and_sync(&project)?;

    let project_dir = project.display().to_string();
    let python = env::venv_python(&project);
    let python = python.display().to_string();
    let mixed = project.join("Cargo.toml").exists();
    let mut command = Cmd::new(if mixed { "cargo" } else { python.as_str() }, &project);
    if mixed {
        command.args(["run", "--features", "bin", "--", &project_dir]);
        // pyo3 构建时按 PYO3_PYTHON 链接 libpython；main.rs 从 PYROX_LISTEN 读取监听地址。
        command
            .env("PYO3_PYTHON", &python)
            .env("PYROX_LISTEN", listen);
    } else {
        command.args(["-m", "pyrox", &project_dir, "--listen", listen]);
    }
    command.run_foreground()
}
