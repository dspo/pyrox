//! `pyrox init <NAME> [--rust]`：生成工程骨架。

use std::fs;
use std::path::Path;

use crate::templates::{self, Names};
use crate::util::{self, Result};

pub fn run(name: &Path, rust: bool) -> Result<()> {
    let names = Names::new(&util::project_name_from_path(name)?)?;

    // 目录已存在且非空时拒绝，避免覆盖已有的文件。
    if util::dir_is_non_empty(name) {
        return Err(format!(
            "目录 {} 已存在且非空，拒绝覆盖。请换一个目录名，或先清空该目录",
            name.display()
        ));
    }
    fs::create_dir_all(name).map_err(|e| format!("创建目录 {} 失败: {e}", name.display()))?;

    let pyproject = if rust {
        format!(
            "{}{}",
            templates::pyproject_python(&names),
            templates::pyproject_maturin_sections(&names)
        )
    } else {
        templates::pyproject_python(&names)
    };
    let mut files: Vec<(String, String)> = python_files(pyproject);
    if rust {
        files.extend(rust_files(&names));
    }
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    templates::write_files(name, &borrowed, false)?;

    let mode = if rust {
        "混合工程"
    } else {
        "纯 Python 工程"
    };
    println!("已在 {} 生成{mode} \"{}\"。", name.display(), names.name);
    println!("下一步：cd {} && pyrox serve", name.display());
    Ok(())
}

/// 两种形态共有的文件；`pyproject` 已按形态拼好。
fn python_files(pyproject: String) -> Vec<(String, String)> {
    vec![
        ("pyproject.toml".to_string(), pyproject),
        (".gitignore".to_string(), templates::gitignore().to_string()),
        (
            "app/config/gateway_config.py".to_string(),
            templates::gateway_config_py().to_string(),
        ),
        ("app/handlers/__init__.py".to_string(), String::new()),
        (
            "app/handlers/views.py".to_string(),
            templates::handlers_py().to_string(),
        ),
        (
            "tests/test_app.py".to_string(),
            templates::test_app_py().to_string(),
        ),
    ]
}

/// 混合工程相对纯 Python 工程额外生成的文件。
pub fn rust_files(names: &Names) -> Vec<(String, String)> {
    let sdk = format!("crates/{}_sdk", names.ident);
    vec![
        ("Cargo.toml".to_string(), templates::cargo_toml(names)),
        ("src/main.rs".to_string(), templates::main_rs().to_string()),
        ("src/lib.rs".to_string(), templates::lib_rs(names)),
        (format!("{sdk}/Cargo.toml"), templates::sdk_cargo_toml(names)),
        (format!("{sdk}/pyproject.toml"), templates::sdk_pyproject_toml(names)),
        (format!("{sdk}/src/lib.rs"), templates::sdk_lib_rs(names)),
    ]
}
