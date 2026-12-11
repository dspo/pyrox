//! `pyrox build [PATH] --target bin|whl [-o 输出路径]`
//!
//! - 混合工程：`whl` 经 maturin 编译；`bin` 用 cargo 编译出原生可执行文件。
//! - 纯 Python 工程：`bin` 输出目录包（预编译宿主二进制、`.venv`、`config/`、`app/` 的副本与 `start.sh`）；`whl` 没有意义。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::commands::env;
use crate::templates::{self, Names};
use crate::util::{self, Cmd, Result};
use crate::Target;

/// 默认输出目录。
const DEFAULT_DIST: &str = "dist";

pub fn run(path: Option<&Path>, target: Target, output: Option<&Path>) -> Result<()> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    let cargo_toml = project.join("Cargo.toml");
    if !project.join("pyproject.toml").exists() && !cargo_toml.exists() {
        return Err(format!(
            "{} 不是 Pyrox 工程（既没有 pyproject.toml 也没有 Cargo.toml）",
            project.display()
        ));
    }
    match (cargo_toml.exists(), target) {
        (true, Target::Whl) => build_mixed_whl(&project, output),
        (true, Target::Bin) => build_mixed_bin(&project, output),
        (false, Target::Whl) => {
            println!(
                "纯 Python 工程没有 Rust 代码，构建 whl 没有意义：引擎由预编译的 pyrox-core wheel 提供。\n\
                 如需产出部署制品，请使用 pyrox build --target bin（目录包）；\n\
                 如需把业务下沉为 Rust 原生路由、中间件或算子，请先执行 pyrox add-rust。"
            );
            Err("纯 Python 工程不支持 --target whl".to_string())
        }
        (false, Target::Bin) => build_python_bundle(&project, output),
    }
}

/// 混合工程的工程名：`Cargo.toml` 中 `[package] name`。
fn mixed_names(project: &Path) -> Result<Names> {
    let text = fs::read_to_string(project.join("Cargo.toml"))
        .map_err(|e| format!("读取 {}/Cargo.toml 失败: {e}", project.display()))?;
    let name = util::toml_string_value(&text, "package", "name").ok_or_else(|| {
        format!(
            "无法从 {}/Cargo.toml 的 [package] 中读取 name",
            project.display()
        )
    })?;
    Names::new(&name)
}

/// 纯 Python 工程的工程名：`pyproject.toml` 中 `[project] name`。
fn python_names(project: &Path) -> Result<Names> {
    let text = fs::read_to_string(project.join("pyproject.toml"))
        .map_err(|e| format!("读取 {}/pyproject.toml 失败: {e}", project.display()))?;
    let name = util::toml_string_value(&text, "project", "name").ok_or_else(|| {
        format!(
            "无法从 {}/pyproject.toml 的 [project] 中读取 name",
            project.display()
        )
    })?;
    Names::new(&name)
}

/// 相对的输出路径按工程目录解析（而不是当前工作目录）。
fn resolve_output(project: &Path, output: Option<&Path>) -> Option<PathBuf> {
    output.map(|p| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            project.join(p)
        }
    })
}

/// wheel 的输出位置：`-o` 是已存在的目录，或不以 `.whl` 结尾时，视为目录并把 wheel 以原文件名放进去；
/// 否则把 `-o` 本身当作目标文件。未给出 `-o` 时放在工程目录的 `dist/` 下。
fn wheel_output(project: &Path, output: Option<&Path>, wheel: &Path) -> PathBuf {
    match resolve_output(project, output) {
        Some(dir) if dir.is_dir() => dir.join(wheel.file_name().unwrap_or_default()),
        Some(file) if file.extension().is_some_and(|e| e == "whl") => file,
        Some(dir) => dir.join(wheel.file_name().unwrap_or_default()),
        None => project
            .join(DEFAULT_DIST)
            .join(wheel.file_name().unwrap_or_default()),
    }
}

/// 可执行文件的输出位置：`-o` 是已存在的目录时视为目录（放入 `<NAME>`），
/// 否则当作目标文件。未给出 `-o` 时是工程目录下的 `dist/<NAME>`。
fn bin_output(project: &Path, output: Option<&Path>, name: &str) -> PathBuf {
    match resolve_output(project, output) {
        Some(dir) if dir.is_dir() => dir.join(name),
        Some(file) => file,
        None => project.join(DEFAULT_DIST).join(name),
    }
}

/// cargo 的产物目录：尊重 `CARGO_TARGET_DIR`。
fn target_dir(project: &Path) -> PathBuf {
    std::env::var("CARGO_TARGET_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| util::absolute(Path::new(&v)))
        .unwrap_or_else(|| project.join("target"))
}

fn build_mixed_whl(project: &Path, output: Option<&Path>) -> Result<()> {
    let maturin = util::find_uv_tool("maturin").ok_or_else(|| {
        "找不到 maturin：请先执行 uv tool install maturin（并确认 ~/.local/bin 在 PATH 中）"
            .to_string()
    })?;
    env::ensure_venv_and_sync(project)?;

    let wheels = target_dir(project).join("wheels");
    let before = wheel_mtimes(&wheels);
    let maturin = maturin.display().to_string();
    let mut command = Cmd::new(&maturin, project);
    command
        .args(["build", "--release", "-i"])
        .arg(env::venv_python(project));
    command.run()?;

    // maturin 重新构建时会覆盖同名的 wheel，所以“新出现的”和“修改时间变了的”都算本次产物。
    let produced: Vec<PathBuf> = wheel_mtimes(&wheels)
        .into_iter()
        .filter(|(path, mtime)| before.get(path) != Some(mtime))
        .map(|(path, _)| path)
        .collect();
    let wheel = newest(produced).ok_or_else(|| {
        format!(
            "maturin 执行成功，但在 {} 中没有找到新生成的 wheel",
            wheels.display()
        )
    })?;
    let dest = wheel_output(project, output, &wheel);
    util::copy_file(&wheel, &dest)?;
    println!("已生成 wheel：{}", dest.display());
    Ok(())
}

fn build_mixed_bin(project: &Path, output: Option<&Path>) -> Result<()> {
    let names = mixed_names(project)?;
    env::ensure_venv_and_sync(project)?;
    let mut command = Cmd::new("cargo", project);
    command.args(["build", "--release", "--features", "bin"]);
    command.env("PYO3_PYTHON", env::venv_python(project));
    command.run()?;
    let built = target_dir(project).join("release").join(&names.name);
    let dest = bin_output(project, output, &names.name);
    util::copy_file(&built, &dest)?;
    println!("已生成可执行文件：{}", dest.display());
    Ok(())
}

/// 目录包：宿主二进制（以工程名命名）、`.venv`、`config/`、`app/` 的副本、`start.sh`。
fn build_python_bundle(project: &Path, output: Option<&Path>) -> Result<()> {
    let names = python_names(project)?;
    let host = std::env::var("PYROX_HOST_BIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "纯 Python 工程的 bin 制品由预编译的宿主二进制提供：请通过环境变量 PYROX_HOST_BIN 指向该文件\
             （与 pyrox-core wheel 同版本发布的 pyrox-host）"
                .to_string()
        })?;
    if !host.is_file() {
        return Err(format!(
            "PYROX_HOST_BIN 指向的文件不存在：{}",
            host.display()
        ));
    }
    // 目录包里的 `.venv` 是工程 `.venv` 的副本，所以先确保工程环境是完整的。
    env::ensure_venv_and_sync(project)?;

    let bundle = util::absolute(
        &resolve_output(project, output).unwrap_or_else(|| project.join(DEFAULT_DIST)),
    );
    if bundle == project {
        return Err(format!(
            "-o 不能指向工程目录本身：目录包需要包含 .venv 的副本，而它来自工程的 .venv（{}）",
            project.display()
        ));
    }
    let venv_copy = bundle.join(".venv");
    if venv_copy.exists() {
        fs::remove_dir_all(&venv_copy)
            .map_err(|e| format!("删除旧的 {} 失败: {e}", venv_copy.display()))?;
    }
    util::copy_dir(&project.join(".venv"), &venv_copy)?;
    // 业务代码与配置默认随制品发布；需要 ConfigMap 热更新时，部署阶段再替换目录包中的这两项。
    for dir in ["config", "app"] {
        let from = project.join(dir);
        if from.is_dir() {
            util::copy_dir(&from, &bundle.join(dir))?;
        }
    }
    let main_program = bundle.join(&names.name);
    util::copy_file(&host, &main_program)?;
    let start = bundle.join("start.sh");
    util::write_file(&start, &templates::start_sh(&names.name))?;
    make_executable(&start)?;

    println!("已生成目录包：{}", bundle.display());
    println!(
        "  {}          预编译宿主二进制（来自 {}）",
        names.name,
        host.display()
    );
    println!("  .venv/            工程虚拟环境的副本");
    println!("  config/ app/      业务代码与配置的副本");
    println!("  start.sh          启动脚本：以目录包为项目目录运行宿主二进制");
    println!("提示：需要 ConfigMap 热更新时，部署时用挂载目录替换目录包中的 config/ 与 app/。");
    Ok(())
}

fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 {} 为可执行失败: {e}", path.display()))?;
    }
    Ok(())
}

/// 多个候选时取修改时间最新的一个。
/// 目录下所有 wheel 的修改时间。
fn wheel_mtimes(dir: &Path) -> std::collections::HashMap<PathBuf, SystemTime> {
    util::list_dir(dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "whl"))
        .map(|p| {
            let mtime = p
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (p, mtime)
        })
        .collect()
}

/// 多个候选时取修改时间最新的一个。
fn newest(mut candidates: Vec<PathBuf>) -> Option<PathBuf> {
    let mtime = |p: &PathBuf| {
        p.metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    candidates.sort_by_key(mtime);
    candidates.pop()
}
