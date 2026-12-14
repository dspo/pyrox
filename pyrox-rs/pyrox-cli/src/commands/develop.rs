//! `pyrox develop [PATH]`：把工程中的 Rust SDK 安装到当前 `.venv`，供 Python 单测与 IDE 使用。
//!
//! 工程里用 `#[pyrox_sdk]` 暴露给 Python 的 crate（通常在 `crates/` 或 `host/crates/` 下，
//! 带 `pyproject.toml` 与 `[tool.maturin]`）会被逐个用 maturin 以 editable 方式装进 `.venv`。
//! 装好后：
//! - `import <module>` 在 `.venv` 中直接可用，单测里 `asyncio.run` 就能 `await` SDK 方法；
//! - 宏生成的 `.pyi` 随之进入 `site-packages`，IDE 立即获得类型提示与补全。
//!
//! 这是开发期的高频操作，所以单独成为一个命令；`pyrox build -t whl` 产出的是可分发的 wheel。

use std::path::{Path, PathBuf};

use crate::util::{self, Cmd};

pub fn run(path: Option<&Path>) -> Result<(), String> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    let sdks = find_sdk_crates(&project);
    if sdks.is_empty() {
        return Err(format!(
            "{} 下没有找到 SDK crate：需要同时有 pyproject.toml（含 [tool.maturin]）与 src/lib.rs",
            project.display()
        ));
    }
    let maturin = util::find_uv_tool("maturin").ok_or_else(|| {
        "找不到 maturin：请先执行 uv tool install maturin（并确认 ~/.local/bin 在 PATH 中）".to_string()
    })?;
    // 只保证 .venv 存在，不执行 uv sync：develop 是开发期的高频操作，
    // 不应顺带改动依赖（那可能卸掉手动安装的包）。
    let python = crate::commands::env::venv_python(&project);
    if !python.exists() {
        crate::commands::env::ensure_venv_and_sync(&project)?;
    }

    let maturin = maturin.display().to_string();
    for sdk in &sdks {
        let name = sdk_dir_name(sdk);
        println!("→ 安装 SDK {name}");
        // maturin 要求 python-source 目录预先存在；.pyi 由宏在编译时写入其中。
        // 还需要 __init__.py：只有 .pyi 与 .so 的目录会被 Python 当成命名空间包，.so 不会被加载。
        let module = module_name(sdk);
        let pkg = sdk.join("python").join(&module);
        std::fs::create_dir_all(&pkg).map_err(|e| format!("创建 python/{module} 失败: {e}"))?;
        // __init__.py 把 .so 中的内容导入到包的命名空间，Python 侧 `from <module> import X` 才可用。
        let init = pkg.join("__init__.py");
        let init_src = format!("from .{module} import *\n");
        if !init.exists() || std::fs::read_to_string(&init).unwrap_or_default() != init_src {
            std::fs::write(&init, &init_src).map_err(|e| format!("写入 {}/__init__.py 失败: {e}", pkg.display()))?;
        }
        // 不用 `maturin develop`：它的 editable 模式用 .pth 把 python/ 目录加进 sys.path，
        // 其中与模块同名的目录（只含 .pyi）会遮住 .so。改用 build + 安装：改了 Rust 代码
        // 总要重新编译，editable 对 .so 没有意义。
        let out = sdk.join("target").join("wheels");
        let mut build = Cmd::new(&maturin, sdk);
        build.args(["build", "--release", "-o"]).arg(&out).env("PYO3_PYTHON", &python);
        build.run().map_err(|e| format!("构建 {name} 失败: {e}"))?;
        let wheel = newest_wheel(&out).ok_or_else(|| format!("在 {} 下没有找到构建出的 wheel", out.display()))?;
        let mut install = Cmd::new("uv", sdk);
        install.args(["pip", "install", "--python"]).arg(&python).arg("--force-reinstall").arg("--no-deps").arg(&wheel);
        install.run().map_err(|e| format!("安装 {name} 失败: {e}"))?;
    }
    let modules: Vec<String> = sdks.iter().map(|p| module_name(p)).collect();
    println!(
        "\n已安装 {} 个 SDK：{}\n单测中直接 import 即可；IDE 类型提示来自随 wheel 安装的 .pyi。",
        sdks.len(),
        modules.join(", ")
    );
    Ok(())
}

/// 工程中所有 SDK crate：带 `pyproject.toml`（且声明了 maturin）与 `src/lib.rs` 的目录。
/// 只在常见的 crate 目录下查找，避免遍历 `target/`。
fn find_sdk_crates(project: &Path) -> Vec<PathBuf> {
    let mut roots = vec![project.to_path_buf(), project.join("crates"), project.join("host").join("crates")];
    roots.retain(|p| p.is_dir());
    let mut found = Vec::new();
    for root in &roots {
        for entry in util::list_dir(root) {
            if !entry.is_dir() || entry.file_name().map(|n| n == "target").unwrap_or(false) {
                continue;
            }
            if is_sdk_crate(&entry) {
                found.push(entry.clone());
            }
            // 再往下看一层（crates/<name>/）。
            for sub in util::list_dir(&entry) {
                if sub.is_dir() && is_sdk_crate(&sub) {
                    found.push(sub);
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// SDK crate 的判别：带 `pyproject.toml`（声明了 maturin）与 `src/lib.rs`，且**不是**宿主
/// （没有 `src/main.rs` 与 `[[bin]]`）。宿主的 `pyproject.toml` 是 whl 形态的入口，不是 SDK。
fn is_sdk_crate(dir: &Path) -> bool {
    let pyproject = dir.join("pyproject.toml");
    if !pyproject.is_file() || !dir.join("src").join("lib.rs").is_file() {
        return false;
    }
    if dir.join("src").join("main.rs").is_file() {
        return false;
    }
    std::fs::read_to_string(&pyproject).map(|t| t.contains("[tool.maturin]")).unwrap_or(false)
}

fn sdk_dir_name(dir: &Path) -> String {
    dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| dir.display().to_string())
}

/// Python 侧的模块名：`[tool.maturin] module-name`，缺省时用目录名。
fn module_name(dir: &Path) -> String {
    let text = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
    // module-name 可能是 "pkg._native"（编译模块），Python 侧的包名是 pkg。
    let full = util::toml_string_value(&text, "tool.maturin", "module-name").unwrap_or_else(|| sdk_dir_name(dir));
    full.split('.').next().unwrap_or(&full).to_string()
}

/// 目录中最新的 wheel 文件。
fn newest_wheel(dir: &Path) -> Option<PathBuf> {
    let mut wheels: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|x| x == "whl").unwrap_or(false))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    wheels.sort_by_key(|(t, _)| *t);
    wheels.pop().map(|(_, p)| p)
}
