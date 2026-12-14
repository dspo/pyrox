//! 工程的 uv 环境：确保 `.venv` 存在并同步依赖。`serve` 与 `build` 共用。

use std::path::{Path, PathBuf};

use crate::util::{self, Cmd, Result};

/// 纯 Python 工程默认使用的 Python 版本。
const DEFAULT_PYTHON: &str = "3.14";

/// 工程内 venv 的解释器路径。
pub fn venv_python(project: &Path) -> PathBuf {
    project.join(".venv").join("bin").join("python")
}

/// 根据 `PYROX_CORE_WHEEL` 指向的 wheel 文件名决定 Python 版本；未设置时用 3.12。
pub fn python_version() -> String {
    match std::env::var("PYROX_CORE_WHEEL") {
        Ok(wheel) if !wheel.trim().is_empty() => {
            let file = Path::new(wheel.trim())
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            match util::python_version_from_wheel(&file) {
                Some(version) => version,
                None => {
                    eprintln!(
                        "pyrox: 无法从 PYROX_CORE_WHEEL=\"{wheel}\" 解析 cp3X 标签，改用 Python {DEFAULT_PYTHON}"
                    );
                    DEFAULT_PYTHON.to_string()
                }
            }
        }
        _ => DEFAULT_PYTHON.to_string(),
    }
}

/// 确保工程目录下有 `.venv/bin/python`，然后执行 `uv sync`。
pub fn ensure_venv_and_sync(project: &Path) -> Result<()> {
    if !venv_python(project).exists() {
        Cmd::new("uv", project)
            .args(["venv", "--python", &python_version(), ".venv"])
            .run()?;
    }
    // 本地开发模式：设置了 PYROX_CORE_WHEEL 就直接安装本地的 wheel。
    // 不走 `uv sync` 的原因：公共 PyPI 上存在同名的无关包 `pyrox`，依赖解析会选中它。
    // 正式环境从内部 PyPI 安装，内部索引必须配置为优先于公共 PyPI。
    if let Ok(core_wheel) = std::env::var("PYROX_CORE_WHEEL") {
        let core = PathBuf::from(&core_wheel);
        let pyrox_wheel = std::env::var("PYROX_WHEEL")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                core.parent()
                    .map(|d| d.join(find_pyrox_wheel(d)))
                    .unwrap_or_default()
            });
        let mut cmd = Cmd::new("uv", project);
        cmd.args(["pip", "install", "--python", ".venv/bin/python", "pydantic"]);
        cmd.arg(&core).arg(&pyrox_wheel);
        return cmd.run();
    }
    Cmd::new("uv", project).arg("sync").run()
}

/// 在目录中找到 `pyrox-*.whl`（纯 Python 包）的文件名。
fn find_pyrox_wheel(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with("pyrox-") && n.ends_with(".whl"))
                .unwrap_or_else(|| "pyrox".to_string())
        })
        .unwrap_or_else(|_| "pyrox".to_string())
}
