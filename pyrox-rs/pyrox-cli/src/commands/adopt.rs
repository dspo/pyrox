//! `pyrox adopt [PATH]`：把已有的纯 Axum 项目接入 Pyrox。
//!
//! 做法保守，**不修改已有的 Rust 源文件**：
//! 1. 备份 `Cargo.toml` 为 `Cargo.toml.bak`；
//! 2. 在 `Cargo.toml` 中增量补上 `[lib]` 的 `crate-type`、`[[bin]]`、`bin` / `whl` 特性与三项依赖，
//!    已存在的小节或字段不重复添加；
//! 3. 创建 `src/lib.rs`（已存在时改写 `src/pyrox_entry.rs` 并提示）、`config/`、`app/`、`python/<NAME>/`；
//! 4. 追加 maturin 构建配置；
//! 5. 生成 `PYROX_ADOPT.md`，说明需要手工加入 `src/main.rs` 的代码片段。

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::templates::{self, Names};
use crate::util::{self, Result};

/// 需要手工接入的说明文档。
const README: &str = "PYROX_ADOPT.md";

pub fn run(path: Option<&Path>) -> Result<()> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    let cargo_path = project.join("Cargo.toml");
    let cargo = fs::read_to_string(&cargo_path).map_err(|_| {
        format!(
            "{} 没有 Cargo.toml，不是一个 Rust 项目。纯 Python 工程请用 pyrox add-rust",
            project.display()
        )
    })?;
    if !project.join("src").is_dir() {
        return Err(format!(
            "{} 没有 src/ 目录，无法判断项目结构",
            project.display()
        ));
    }
    if util::toml_has_key(&cargo, "dependencies", "pyrox-core") {
        return Err(format!(
            "{} 已经接入了 Pyrox（Cargo.toml 中已有 pyrox-core 依赖）",
            project.display()
        ));
    }
    let name = util::toml_string_value(&cargo, "package", "name")
        .ok_or_else(|| format!("无法从 {} 的 [package] 中读取 name", cargo_path.display()))?;
    let names = Names::new(&name)?;

    // 1. 备份；已有的备份是更早的原始版本，不覆盖。
    let backup = project.join("Cargo.toml.bak");
    if backup.exists() {
        println!("{} 已存在，保留它作为原始版本的备份。", backup.display());
    } else {
        util::copy_file(&cargo_path, &backup)?;
    }

    // 2. 增量修改 Cargo.toml。
    let (edited, notes) = edit_cargo_toml(&cargo, &names, &project);
    util::write_file(&cargo_path, &edited)?;
    for note in notes {
        println!("Cargo.toml: {note}");
    }

    // 3. 新文件：已有的都不覆盖。
    let lib_root: PathBuf = util::toml_string_value(&cargo, "lib", "path")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("src/lib.rs"));
    let lib_target = if project.join(&lib_root).exists() {
        println!(
            "{} 已存在，未覆盖。已改为写入 src/pyrox_entry.rs，请在该 crate 的 lib 根模块（{}）中加入 `mod pyrox_entry;`",
            project.join(&lib_root).display(),
            lib_root.display()
        );
        project.join("src/pyrox_entry.rs")
    } else {
        project.join(&lib_root)
    };
    util::write_file(&lib_target, &templates::lib_rs(&names))?;

    let package = format!("python/{}", names.ident);
    let init_py = format!("{package}/__init__.py");
    let main_py = format!("{package}/__main__.py");
    let main_py_content = templates::python_main_py(&names);
    let files = [
        ("config/gateway_config.py", templates::gateway_config_py()),
        ("app/__init__.py", ""),
        ("app/handlers.py", templates::handlers_py()),
        (init_py.as_str(), templates::python_init_py()),
        (main_py.as_str(), main_py_content.as_str()),
    ];
    for path in templates::write_files(&project, &files, true)? {
        println!("{path} 已存在，未覆盖。");
    }

    // 4. maturin 构建配置。
    let pyproject_path = project.join("pyproject.toml");
    let maturin = templates::pyproject_maturin_sections(&names);
    match fs::read_to_string(&pyproject_path) {
        Ok(existing) => {
            match missing_maturin_sections(&existing, &maturin) {
                None => println!("pyproject.toml 已有 [build-system] 与 [tool.maturin]，跳过。"),
                Some((addition, missing)) => {
                    util::append_file(&pyproject_path, &addition)?;
                    println!("pyproject.toml 中加入 {missing}。");
                }
            }
            if !existing.contains("package = false") {
                println!(
                    "提示：pyproject.toml 没有 `[tool.uv] package = false`。pyrox serve 执行 uv sync 时会尝试用 maturin \
                     把本项目构建成 wheel；如果只想安装依赖，请加上这一节。"
                );
            }
        }
        Err(_) => {
            let minimal = format!(
                "[project]\nname = \"{}\"\nversion = \"0.1.0\"\nrequires-python = \">=3.12\"\n\
                 dependencies = [\"pyrox>=0.1\", \"pyrox-core>=0.1\"]\n\n[tool.uv]\npackage = false\n{}",
                names.name, maturin
            );
            util::write_file(&pyproject_path, &minimal)?;
        }
    }

    // 5. 说明文档。
    let readme = project.join(README);
    if readme.exists() {
        println!("{README} 已存在，未覆盖。");
    } else {
        util::write_file(&readme, &templates::adopt_readme())?;
    }

    println!(
        "已把 {} 接入 Pyrox。已有的 Rust 源文件均未修改。",
        project.display()
    );
    println!(
        "请阅读 {}，按其中的说明在 src/main.rs 中启动引擎。",
        readme.display()
    );
    Ok(())
}

/// `pyproject.toml` 还缺哪些 maturin 小节：返回需要追加的文本与说明；两节都有时返回 `None`。
fn missing_maturin_sections(existing: &str, maturin: &str) -> Option<(String, String)> {
    let headers: Vec<String> = existing.lines().filter_map(util::header_name).collect();
    let has = |h: &str| headers.iter().any(|x| x == h);
    let (build_system, tool_maturin) = maturin
        .split_once("[tool.maturin]")
        .map(|(b, m)| (b.to_string(), format!("[tool.maturin]{m}")))
        .expect("模板中一定含有 [tool.maturin]");
    match (has("build-system"), has("tool.maturin")) {
        (true, true) => None,
        (true, false) => Some((format!("\n{tool_maturin}"), "[tool.maturin]".to_string())),
        (false, true) => Some((build_system, "[build-system]".to_string())),
        (false, false) => Some((
            maturin.to_string(),
            "[build-system] 与 [tool.maturin]".to_string(),
        )),
    }
}

/// 在 `Cargo.toml` 文本上增量补上 Pyrox 需要的配置，返回新文本与给用户的说明。
/// 只做行级编辑：识别 `[table]` / `[[table]]` 小节头与 `key = value` 行，不重排已有内容。
fn edit_cargo_toml(cargo: &str, names: &Names, project: &Path) -> (String, Vec<String>) {
    let mut notes = Vec::new();
    let mut lines: Vec<String> = cargo.lines().map(str::to_string).collect();

    // `[lib]`：没有就新增；已有则只补 crate-type。
    match section_range(&lines, "lib") {
        Some(range) if has_key(&lines, &range, "crate-type") => {
            notes.push(
                "[lib] 已有 crate-type，未改动（whl 构建需要其中包含 \"cdylib\"）".to_string(),
            );
        }
        Some(range) => {
            lines.insert(
                range.start,
                "crate-type = [\"cdylib\", \"rlib\"]".to_string(),
            );
            notes.push("[lib] 中补上 crate-type = [\"cdylib\", \"rlib\"]".to_string());
        }
        None => {
            push_section(&mut lines, ["[lib]", "crate-type = [\"cdylib\", \"rlib\"]"]);
            notes.push("新增 [lib] crate-type = [\"cdylib\", \"rlib\"]".to_string());
        }
    }

    // `[[bin]]`：仅在项目没有 [[bin]] 且存在 src/main.rs 时添加。
    if section_range(&lines, "bin").is_some() {
        notes.push("已有 [[bin]]，未改动".to_string());
    } else if project.join("src/main.rs").exists() {
        push_section(
            &mut lines,
            [
                "[[bin]]",
                &format!("name = \"{}\"", names.name),
                "path = \"src/main.rs\"",
                "required-features = [\"bin\"]",
            ],
        );
        notes.push(format!(
            "新增 [[bin]]（name = \"{}\"，required-features = [\"bin\"]）",
            names.name
        ));
    }

    // `[features]`：default 追加 "bin"，另加 bin / whl。
    let features = ensure_section(&mut lines, "features", &mut notes);
    let features = append_unless_present(
        &mut lines,
        &features,
        "bin",
        "\"pyo3/auto-initialize\"",
        &mut notes,
    );
    let features = append_unless_present(
        &mut lines,
        &features,
        "whl",
        "\"pyo3/extension-module\"",
        &mut notes,
    );
    match find_key(&lines, &features, "default") {
        Some(at) => match with_array_item(&lines[at], "default", "bin") {
            Some(updated) if updated == lines[at] => {
                notes.push("[features] 的 default 已包含 \"bin\"".to_string())
            }
            Some(updated) => {
                lines[at] = updated;
                notes.push("[features] 的 default 中追加 \"bin\"".to_string());
            }
            None => notes
                .push("[features] 的 default 不是单行的字符串数组，请手工加入 \"bin\"".to_string()),
        },
        None => {
            lines.insert(features.start, "default = [\"bin\"]".to_string());
            notes.push("[features] 中加入 default = [\"bin\"]".to_string());
        }
    }

    // `[dependencies]`：三项依赖，已存在的键不重复添加。
    let deps = ensure_section(&mut lines, "dependencies", &mut notes);
    let mut deps = deps;
    for (key, line) in [
        ("pyrox-core", pyrox_core_dependency()),
        (
            "pyo3",
            "pyo3 = { version = \"0.30\", default-features = false }".to_string(),
        ),
        (
            "pyo3-async-runtimes",
            "pyo3-async-runtimes = { version = \"0.30\", features = [\"tokio-runtime\"] }"
                .to_string(),
        ),
    ] {
        if has_key(&lines, &deps, key) {
            notes.push(format!(
                "[dependencies] 已有 {key}，未改动（pyrox-core 需要 pyo3 0.30）"
            ));
            continue;
        }
        lines.insert(deps.start, line);
        deps.end += 1;
        notes.push(format!("[dependencies] 中加入 {key}"));
    }

    let mut text = lines.join("\n");
    if !text.ends_with('\n') {
        text.push('\n');
    }
    (text, notes)
}

/// `PYROX_CORE_CRATE` 指向本地目录时，`pyrox-core` 依赖改用 path。
fn pyrox_core_dependency() -> String {
    match std::env::var("PYROX_CORE_CRATE") {
        Ok(path) if !path.trim().is_empty() => {
            format!(
                "pyrox-core = {{ path = \"{}\", default-features = false }}",
                path.trim()
            )
        }
        _ => "pyrox-core = { version = \"0.1\", default-features = false }".to_string(),
    }
}

/// 名为 `table` 的小节（`[table]` 或 `[[table]]`）中内容的行号范围，不含小节头。
fn section_range(lines: &[String], table: &str) -> Option<Range<usize>> {
    let start = lines
        .iter()
        .position(|l| util::header_name(l).as_deref() == Some(table))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .map(|offset| start + 1 + offset)
        .unwrap_or(lines.len());
    Some(start + 1..end)
}

/// 确保小节存在（不存在时追加到文件末尾），返回它的行号范围。
/// 在文件末尾追加一个小节：先确保有一个空行与上一节隔开。
fn push_section(lines: &mut Vec<String>, section: impl IntoIterator<Item = impl Into<String>>) {
    if lines.last().is_some_and(|l| !l.trim().is_empty()) {
        lines.push(String::new());
    }
    lines.extend(section.into_iter().map(Into::into));
}

fn ensure_section(lines: &mut Vec<String>, table: &str, notes: &mut Vec<String>) -> Range<usize> {
    if let Some(range) = section_range(lines, table) {
        return range;
    }
    // 先补一个空行（如果末尾还没有），再追加小节头，避免与上一节粘在一起。
    if lines.last().is_some_and(|l| !l.trim().is_empty()) {
        lines.push(String::new());
    }
    lines.push(format!("[{table}]"));
    notes.push(format!("新增 [{table}]"));
    section_range(lines, table).expect("刚加入的小节一定存在")
}

fn find_key(lines: &[String], range: &Range<usize>, key: &str) -> Option<usize> {
    lines[range.clone()]
        .iter()
        .position(|l| {
            !l.trim_start().starts_with('#')
                && l.split_once('=').is_some_and(|(k, _)| k.trim() == key)
        })
        .map(|offset| range.start + offset)
}

fn has_key(lines: &[String], range: &Range<usize>, key: &str) -> bool {
    find_key(lines, range, key).is_some()
}

/// 在小节末尾加入 `key = [value]`（已有则跳过），返回小节新的行号范围。
fn append_unless_present(
    lines: &mut Vec<String>,
    range: &Range<usize>,
    key: &str,
    value: &str,
    notes: &mut Vec<String>,
) -> Range<usize> {
    if has_key(lines, range, key) {
        notes.push(format!("[features] 已有 {key}，未改动"));
        return range.clone();
    }
    // 插在小节最后一个非空行之后，避免新行落在小节末尾的空行之后、粘到下一个小节头上。
    let at = lines[range.clone()]
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map(|offset| range.start + offset + 1)
        .unwrap_or(range.start);
    lines.insert(at, format!("{key} = [{value}]"));
    notes.push(format!("[features] 中加入 {key}"));
    range.start..range.end + 1
}

/// 给 `key = [ ... ]` 形式的单行数组加入 `"item"`（已有则原样返回）；不是这种形式时返回 `None`。
fn with_array_item(line: &str, key: &str, item: &str) -> Option<String> {
    let equals = line.find('=')?;
    if line[..equals].trim() != key {
        return None;
    }
    let open = equals + 1 + line[equals + 1..].find('[')?;
    let close = open + 1 + line[open + 1..].find(']')?;
    let items: Vec<&str> = line[open + 1..close]
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if items.iter().any(|s| s.trim_matches('"') == item) {
        return Some(line.to_string());
    }
    let joined = if items.is_empty() {
        format!("\"{item}\"")
    } else {
        format!("{}, \"{item}\"", items.join(", "))
    };
    // 保留 `]` 之后的内容，例如行内注释。
    Some(format!("{}[{joined}]{}", &line[..open], &line[close + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_sections_to_plain_axum_project() {
        let cargo = "[package]\nname = \"axum-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\naxum = \"0.8\"\n";
        let names = Names::new("axum-demo").unwrap();
        let (edited, _) = edit_cargo_toml(cargo, &names, Path::new("/nonexistent"));
        assert!(
            edited.contains("[lib]\ncrate-type = [\"cdylib\", \"rlib\"]"),
            "{edited}"
        );
        assert!(edited.contains("pyrox-core = { version = \"0.1\", default-features = false }"));
        assert!(
            !edited.contains("[[bin]]"),
            "src/main.rs 不存在时不应添加 [[bin]]"
        );
        assert!(edited.contains("default = [\"bin\"]"));
        assert_eq!(edited.matches("[dependencies]").count(), 1);
        assert!(edited.ends_with('\n'));
    }

    #[test]
    fn existing_values_are_extended_not_duplicated() {
        let names = Names::new("x").unwrap();
        let cargo = "[lib]\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"x\"\n\n[features]\ndefault = [\"a\", \"b\"]  # c\nserde = [\"dep:serde\"]\n\n[dependencies]\npyo3 = { version = \"0.30\", default-features = false }\n";
        let (edited, _) = edit_cargo_toml(cargo, &names, Path::new("/nonexistent"));
        assert!(
            edited.contains("[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\npath = \"src/lib.rs\""),
            "{edited}"
        );
        assert_eq!(edited.matches("[[bin]]").count(), 1);
        assert!(
            edited.contains("default = [\"a\", \"b\", \"bin\"]  # c"),
            "{edited}"
        );
        assert!(edited.contains("serde = [\"dep:serde\"]"));
        assert_eq!(edited.matches("pyo3 =").count(), 1);
        assert!(edited.contains("bin = [\"pyo3/auto-initialize\"]"));
        assert!(edited.contains("whl = [\"pyo3/extension-module\"]"));
    }

    #[test]
    fn maturin_sections_missing() {
        let full = "\n[build-system]\nrequires = [\"x\"]\n\n[tool.maturin]\nbindings = \"pyo3\"\n";
        assert!(missing_maturin_sections(
            "[build-system]\nrequires = [\"y\"]\n\n[tool.maturin]\nb = 1\n",
            full
        )
        .is_none());
        let (addition, missing) =
            missing_maturin_sections("[tool.maturin]\nb = 1\n", full).unwrap();
        assert_eq!(missing, "[build-system]");
        assert!(addition.contains("[build-system]") && !addition.contains("[tool.maturin]"));
    }
}
