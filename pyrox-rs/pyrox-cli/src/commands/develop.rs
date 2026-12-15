//! `pyrox develop [PATH]`：把工程中的 Rust SDK 编译、打包并安装到当前 `.venv`，供 Python 单测与 IDE 使用。
//!
//! 工程里用 `#[pyrox::sdk]` 暴露给 Python 的 crate（依赖 `pyrox` 宏 crate、`[lib] crate-type` 含
//! `cdylib`，通常在 `crates/` 下）逐个处理：
//! 1. `cargo build --release -p <crate>` 编译出 `.so` / `.dylib`；
//! 2. 复制到 `python/src/<module>/_native<EXT_SUFFIX>`，与宏生成的 `.py` / `.pyi` 放在一起
//!    （`<module>` 就是 crate 名）；
//! 3. 打成 wheel（`zip` + `dist-info`，不依赖 maturin）；
//! 4. `uv pip install --force-reinstall --no-deps`。
//!
//! 装好后 `import <module>` 在 `.venv` 中直接可用，`.pyi` 进入 `site-packages`，IDE 立即获得
//! 类型提示与补全。不用 `maturin develop`：它的 editable 模式用 `.pth` 把目录加进 `sys.path`，
//! JetBrains 对此显示 Unknown；改了 Rust 代码总要重新编译，editable 对 `.so` 没有意义。
//!
//! 这是开发期的高频操作，所以单独成为一个命令。

use std::path::{Path, PathBuf};

use crate::util::{self, Cmd};

pub fn run(path: Option<&Path>) -> Result<(), String> {
    let project = util::absolute(path.unwrap_or(Path::new(".")));
    let sdks = find_sdk_crates(&project);
    if sdks.is_empty() {
        return Err(format!(
            "{} 下没有找到 SDK crate：需要是依赖了 pyrox 宏 crate 且 crate-type 含 cdylib 的 Cargo 包",
            project.display()
        ));
    }
    // 只保证 .venv 存在，不执行 uv sync：develop 是开发期的高频操作，
    // 不应顺带改动依赖（那可能卸掉手动安装的包）。
    let python = crate::commands::env::venv_python(&project);
    if !python.exists() {
        crate::commands::env::ensure_venv_and_sync(&project)?;
    }
    let (ext_suffix, platform_tag) = python_tags(&python)?;

    let source = project.join("python").join("src");
    let out = project.join("target").join("wheels");
    std::fs::create_dir_all(&out).map_err(|e| format!("创建 {} 失败: {e}", out.display()))?;

    let mut installed = Vec::new();
    for (module, crate_name, crate_dir) in &sdks {
        println!("→ 构建 SDK {module}（crate {crate_name}）");
        // 1. 编译。
        let mut build = Cmd::new("cargo", &project);
        build.args(["build", "--release", "-p"]).arg(crate_name).env("PYO3_PYTHON", &python);
        build.run().map_err(|e| format!("编译 {crate_name} 失败: {e}"))?;
        // 2. 放置 .so。cargo 的产物名是 lib<crate>.dylib / lib<crate>.so。
        let native = find_native_artifact(&project, crate_name)?;
        let pkg_dir = source.join(module);
        std::fs::create_dir_all(&pkg_dir).map_err(|e| format!("创建 {} 失败: {e}", pkg_dir.display()))?;
        let dest = pkg_dir.join(format!("_native{ext_suffix}"));
        std::fs::copy(&native, &dest).map_err(|e| format!("复制 {} 到 {} 失败: {e}", native.display(), dest.display()))?;
        // 3. 打 wheel。wheel 名：<name>-<version>-<py tag>-<abi tag>-<platform>.whl
        let version = crate_version(crate_dir)?;
        let wheel = out.join(format!("{module}-{version}-{platform_tag}.whl"));
        write_wheel(&wheel, &source, module, &version)?;
        // 4. 安装。
        let mut install = Cmd::new("uv", &project);
        install.args(["pip", "install", "--python"]).arg(&python).arg("--force-reinstall").arg("--no-deps").arg(&wheel);
        install.run().map_err(|e| format!("安装 {module} 失败: {e}"))?;
        installed.push(module.clone());
    }
    println!(
        "\n已安装 {} 个 SDK：{}\n单测中直接 import 即可；IDE 类型提示来自随 wheel 安装的 .pyi。",
        installed.len(),
        installed.join(", ")
    );
    Ok(())
}

/// 工程中所有 SDK：根 Cargo.toml 的 [dependencies] 中依赖了 pyrox 宏 crate 且 crate-type 含
/// cdylib 的包。Python 模块名取自 crate 源码中的 `#[pyrox::sdk(name = "<module>")]`——这是
/// 宏生成目录 `python/src/<module>/` 时用的名字，也是 `.so` 要放到的地方；crate 名可以不同
/// （例如 crate 叫 meituan，模块叫 pyrox_meituan）。
fn find_sdk_crates(project: &Path) -> Vec<(String, String, PathBuf)> {
    let mut found = Vec::new();
    let root_manifest = std::fs::read_to_string(project.join("Cargo.toml")).unwrap_or_default();
    let mut in_deps = false;
    for line in root_manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_deps = line == "[dependencies]" || line.starts_with("[dependencies.");
            continue;
        }
        if !in_deps {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else { continue };
        // package = "real-name" 时 crate 名以它为准。
        let crate_name = rest
            .split("package")
            .nth(1)
            .and_then(|s| s.split('"').nth(1))
            .map(str::to_string)
            .unwrap_or_else(|| key.trim().trim_matches('"').to_string());
        let Some(path) = rest.split("path").nth(1).and_then(|s| s.split('"').nth(1)) else { continue };
        let dir = project.join(path);
        if !is_sdk_crate(&dir) {
            continue;
        }
        let Some(module) = sdk_module_name(&dir) else { continue };
        found.push((module, crate_name, dir));
    }
    found.sort();
    found.dedup();
    found
}

/// 在 crate 的 src/ 下找 `#[pyrox::sdk(name = "<module>")]`，取模块名。
fn sdk_module_name(crate_dir: &Path) -> Option<String> {
    let src = crate_dir.join("src");
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().map(|e| e == "rs").unwrap_or(false) {
                let text = std::fs::read_to_string(&path).ok()?;
                if let Some(pos) = text.find("pyrox::sdk") {
                    let rest = &text[pos..];
                    if let Some(name_pos) = rest.find("name") {
                        let after = &rest[name_pos..];
                        if let Some(q1) = after.find('"') {
                            if let Some(q2) = after[q1 + 1..].find('"') {
                                return Some(after[q1 + 1..q1 + 1 + q2].to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// SDK crate 的判别：`[lib] crate-type` 含 `cdylib`，且 `[dependencies]` 中有 `pyrox`（宏 crate）。
fn is_sdk_crate(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) else { return false };
    let mut section = String::new();
    let mut has_cdylib = false;
    let mut has_pyrox = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line.to_string();
            continue;
        }
        if section == "[lib]" && line.contains("cdylib") {
            has_cdylib = true;
        }
        if (section == "[dependencies]" || section.starts_with("[dependencies.")) && (line.starts_with("pyrox ") || line.starts_with("pyrox =")) {
            has_pyrox = true;
        }
    }
    has_cdylib && has_pyrox
}

fn crate_version(crate_dir: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(crate_dir.join("Cargo.toml")).map_err(|e| e.to_string())?;
    util::toml_string_value(&text, "package", "version").ok_or_else(|| format!("{} 的 Cargo.toml 没有 [package] version", crate_dir.display()))
}

/// 从 Python 解释器取扩展模块后缀与 wheel 的平台 tag。
/// `EXT_SUFFIX` 如 `.cpython-314-darwin.so` → py tag `cp314`、abi tag `cp314`；
/// `sysconfig.get_platform()` 如 `macosx-11_0-arm64` → `macosx_11_0_arm64`（wheel 文件名用下划线）。
fn python_tags(python: &Path) -> Result<(String, String), String> {
    let script = "import sysconfig, sys; v = sys.version_info; \
                  print(sysconfig.get_config_var('EXT_SUFFIX') or '.so'); \
                  print('cp%d%d' % (v.major, v.minor)); \
                  print(sysconfig.get_platform().replace('-', '_').replace('.', '_'))";
    let out = std::process::Command::new(python)
        .args(["-c", script])
        .output()
        .map_err(|e| format!("运行 {} 失败: {e}", python.display()))?;
    if !out.status.success() {
        return Err(format!("读取 Python 标签失败: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() < 3 {
        return Err("读取 Python 标签失败：输出不完整".into());
    }
    let tag = format!("{}-{}-{}", lines[1], lines[1], lines[2]);
    Ok((lines[0].to_string(), tag))
}

/// 在 target/release 下找 crate 的原生产物：lib<name>.dylib / lib<name>.so / <name>.dll。
fn find_native_artifact(project: &Path, name: &str) -> Result<PathBuf, String> {
    let release = project.join("target").join("release");
    let lib_name = name.replace('-', "_");
    for candidate in [format!("lib{lib_name}.dylib"), format!("lib{lib_name}.so"), format!("{lib_name}.dll"), format!("lib{lib_name}.dll")] {
        let p = release.join(&candidate);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(format!("在 {} 下没有找到 {} 的编译产物（lib{lib_name}.dylib / .so）", release.display(), name))
}

/// 写 wheel：`zip` + `<name>-<version>.dist-info/{METADATA,WHEEL,RECORD}`。
/// 源目录下只收 `<name>/` 子目录（一个 wheel 一个包）；RECORD 按规范记录每个文件的 sha256（urlsafe base64，去掉填充）。
fn write_wheel(dest: &Path, source: &Path, name: &str, version: &str) -> Result<(), String> {
    use std::io::Write;

    let file = std::fs::File::create(dest).map_err(|e| format!("创建 {} 失败: {e}", dest.display()))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let mut record: Vec<(String, String, usize)> = Vec::new();
    let dist_info = format!("{name}-{version}.dist-info");
    let pkg_dir = source.join(name);
    let mut files: Vec<PathBuf> = Vec::new();
    collect_files(&pkg_dir, &mut files)?;
    files.sort();

    // 包文件。
    for path in files {
        let rel = path.strip_prefix(source).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
        let data = std::fs::read(&path).map_err(|e| e.to_string())?;
        zip.start_file(rel.clone(), options).map_err(|e| e.to_string())?;
        zip.write_all(&data).map_err(|e| e.to_string())?;
        record.push((rel, sha256_b64(&data), data.len()));
    }

    // dist-info。
    let metadata = format!(
        "Metadata-Version: 2.1\nName: {name}\nVersion: {version}\nRequires-Python: >=3.14\n"
    );
    let wheel_txt = "Wheel-Version: 1.0\nGenerator: pyrox\nRoot-Is-Purelib: false\n";
    let mut entries = vec![
        (format!("{dist_info}/METADATA"), metadata.into_bytes()),
        (format!("{dist_info}/WHEEL"), wheel_txt.as_bytes().to_vec()),
    ];
    for (rel, data) in &entries {
        zip.start_file(rel.clone(), options).map_err(|e| e.to_string())?;
        zip.write_all(data).map_err(|e| e.to_string())?;
        record.push((rel.clone(), sha256_b64(data), data.len()));
    }
    // RECORD 自身：有路径、无 hash、无大小。
    record.push((format!("{dist_info}/RECORD"), String::new(), 0));
    let record_txt: String = record.iter().map(|(p, h, n)| if h.is_empty() { format!("{p},,\n") } else { format!("{p},{h},{n}\n") }).collect();
    zip.start_file(format!("{dist_info}/RECORD"), options).map_err(|e| e.to_string())?;
    zip.write_all(record_txt.as_bytes()).map_err(|e| e.to_string())?;
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() == "__pycache__" {
                continue;
            }
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// sha256 → urlsafe base64（去掉 `=` 填充），RECORD 的格式。
fn sha256_b64(data: &[u8]) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(data))
}
