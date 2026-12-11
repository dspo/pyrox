//! `pyrox add-rust [PATH]`：把纯 Python 工程升级为混合工程。
//!
//! 写入 `Cargo.toml`、`src/main.rs`、`src/lib.rs`、`python/<NAME>/`，并在 `pyproject.toml`
//! 末尾追加 maturin 构建配置。`config/`、`app/`、`tests/` 保持不动；已有 `Cargo.toml` 时拒绝。

use std::fs;
use std::path::Path;

use crate::commands::init;
use crate::templates::{self, Names};
use crate::util::{self, Result};

pub fn run(path: Option<&Path>) -> Result<()> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    let pyproject_path = project.join("pyproject.toml");
    let pyproject = fs::read_to_string(&pyproject_path).map_err(|_| {
        format!(
            "{} 不是 Pyrox 工程（缺少 pyproject.toml）。请先执行 pyrox init <NAME>",
            project.display()
        )
    })?;
    if project.join("Cargo.toml").exists() {
        return Err(format!(
            "{} 已经有 Cargo.toml，是一个混合工程，无需升级。若它尚未接入 Pyrox，请使用 pyrox adopt",
            project.display()
        ));
    }
    let name = util::toml_string_value(&pyproject, "project", "name").ok_or_else(|| {
        format!(
            "无法从 {} 的 [project] 中读取 name",
            pyproject_path.display()
        )
    })?;
    let names = Names::new(&name)?;

    // 混合工程的新文件；任何一个是已存在的都不覆盖，避免悄悄替换用户代码。
    let files = init::rust_files(&names);
    let existing: Vec<String> = files
        .iter()
        .filter(|(p, _)| project.join(p).exists())
        .map(|(p, _)| p.clone())
        .collect();
    if !existing.is_empty() {
        return Err(format!(
            "无法升级：工程中已存在 {} 等文件，为避免覆盖，请先移走它们",
            existing.join("、")
        ));
    }
    templates::write_files(
        &project,
        &files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect::<Vec<_>>(),
        false,
    )?;

    // maturin 配置：两节都已存在时跳过；只有一节时只追加缺失的那一节。
    let section = templates::pyproject_maturin_sections(&names);
    let (build_system, tool_maturin) = section
        .split_once("[tool.maturin]")
        .map(|(b, m)| (b.to_string(), format!("[tool.maturin]{m}")))
        .expect("模板中一定含有 [tool.maturin]");
    let headers: Vec<String> = pyproject.lines().filter_map(util::header_name).collect();
    let has = |h: &str| headers.iter().any(|x| x == h);
    match (has("build-system"), has("tool.maturin")) {
        (true, true) => println!("pyproject.toml 已有 [build-system] 与 [tool.maturin]，跳过。"),
        (true, false) => util::append_file(&pyproject_path, &format!("\n{tool_maturin}"))?,
        (false, true) => util::append_file(&pyproject_path, &build_system)?,
        (false, false) => util::append_file(&pyproject_path, &section)?,
    }

    println!("已把 {} 升级为混合工程。", project.display());
    println!("下一步：pyrox serve {}", project.display());
    Ok(())
}
