//! 各子命令共用的小工具：工程名与标识符的转换、写入后读回校验、调用外部命令、复制目录。

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

/// 统一的错误类型：所有子命令都以一段可读的中文说明表示失败。
pub type Result<T> = std::result::Result<T, String>;

/// 从 `pyrox init <NAME>` 的路径参数得到工程名：取路径最后一段。
pub fn project_name_from_path(name: &Path) -> Result<String> {
    let Some(base) = name.file_name() else {
        return Err(format!(
            "无法从 \"{}\" 得到工程名：请以目录名结尾，例如 pyrox init my-gateway",
            name.display()
        ));
    };
    let base = base.to_string_lossy().to_string();
    validate_project_name(&base)?;
    Ok(base)
}

/// 工程名同时用作 Cargo 包名、Python 发行包名与二进制名，只允许字母、数字、`-`、`_`，
/// 且不能以数字开头（它还要变成 Rust 标识符与 Python 包名）。
pub fn validate_project_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "非法的工程名 \"{name}\"：只能包含字母、数字、`-`、`_`，且不能以数字开头"
        ))
    }
}

/// 工程名中的 `-` 换成 `_`，用作 Rust 标识符与 Python import 名。
pub fn ident(name: &str) -> String {
    name.replace('-', "_")
}

/// 在 TOML 文本中查找某个小节里的字符串键，例如 `pyproject.toml` 的
/// `[project] name = "..."`。只做行级解析，足以应对本工具生成的文件与常见的简单工程。
pub fn toml_string_value(text: &str, table: &str, key: &str) -> Option<String> {
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            current = header_name(line).unwrap_or_default();
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let Some((k, value)) = line.split_once('=') else { continue };
        let k = k.trim();
        if (current == table && k == key) || k == format!("{table}.{key}") {
            let value = value.trim();
            let value = value.strip_prefix('"')?;
            let end = value.find('"')?;
            return Some(value[..end].to_string());
        }
    }
    None
}

/// TOML 文本中某个小节里是否存在某个键（不关心值是什么形式）。
pub fn toml_has_key(text: &str, table: &str, key: &str) -> bool {
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            current = header_name(line).unwrap_or_default();
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, _)) = line.split_once('=') {
            let k = k.trim();
            if (current == table && k == key) || k == format!("{table}.{key}") {
                return true;
            }
        }
    }
    false
}

/// 从 `[table]` 或 `[[table]]` 这样的行里取出表名。
pub fn header_name(line: &str) -> Option<String> {
    let line = line.trim();
    let line = line.strip_prefix('[')?;
    let line = if let Some(rest) = line.strip_prefix('[') { rest } else { line };
    let end = line.find(']')?;
    Some(line[..end].trim().to_string())
}

/// 从 wheel 文件名里的 `cp3X` 标签解析 Python 版本，例如
/// `pyrox_core-0.1.0-cp314-cp314-macosx_11_0_arm64.whl` -> `3.14`。
pub fn python_version_from_wheel(file_name: &str) -> Option<String> {
    file_name.split('-').find_map(|part| {
        let tag = part.strip_prefix("cp")?;
        let digits: String = tag.chars().take_while(|c| c.is_ascii_digit()).collect();
        // 自由线程构建的标签形如 cp313t，uv 接受 3.13t。
        let suffix = if &tag[digits.len()..] == "t" { "t" } else { "" };
        if digits.len() >= 2 {
            Some(format!("3.{}{}", &digits[1..], suffix))
        } else {
            None
        }
    })
}

/// 创建（必要时）父目录后写入文件，并立刻读回确认内容一致。
/// 这个工作区偶尔会出现写入未生效的情况，所以最多重试三次。
pub fn write_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    for attempt in 1..=3 {
        fs::write(path, content).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
        match fs::read_to_string(path) {
            Ok(readback) if readback == content => return Ok(()),
            Ok(_) => eprintln!("pyrox: 第 {attempt} 次写入 {} 后读回内容不一致，重试", path.display()),
            Err(e) => eprintln!("pyrox: 读回 {} 失败: {e}，重试", path.display()),
        }
    }
    Err(format!("写入 {} 后读回校验失败", path.display()))
}

/// 在文件末尾追加内容（文件不存在则创建），同样读回确认。
pub fn append_file(path: &Path, content: &str) -> Result<()> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    write_file(path, &format!("{existing}{content}"))
}

/// 把源文件复制到目标路径（覆盖已有文件），并保留权限位；复制后比对长度确认。
pub fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
    }
    let written = fs::copy(from, to)
        .map_err(|e| format!("复制 {} 到 {} 失败: {e}", from.display(), to.display()))?;
    let expected = fs::metadata(from)
        .map_err(|e| format!("读取 {} 失败: {e}", from.display()))?
        .len();
    if written != expected {
        return Err(format!(
            "复制 {} 到 {} 不完整（{} / {} 字节）",
            from.display(),
            to.display(),
            written,
            expected
        ));
    }
    Ok(())
}

/// 递归复制目录。符号链接按链接本身复制（venv 里的 `bin/python` 指向基础解释器，
/// 解引用反而会得到一个找不到标准库的解释器）。
pub fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(|e| format!("创建目录 {} 失败: {e}", to.display()))?;
    for entry in
        fs::read_dir(from).map_err(|e| format!("读取目录 {} 失败: {e}", from.display()))?
    {
        let entry = entry.map_err(|e| format!("读取目录 {} 失败: {e}", from.display()))?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let ty = entry.file_type().map_err(|e| format!("读取 {} 失败: {e}", src.display()))?;
        if ty.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src)
                    .map_err(|e| format!("读取链接 {} 失败: {e}", src.display()))?;
                let _ = fs::remove_file(&dst);
                std::os::unix::fs::symlink(&target, &dst)
                    .map_err(|e| format!("创建链接 {} 失败: {e}", dst.display()))?;
            }
            #[cfg(not(unix))]
            {
                copy_file(&src, &dst)?;
            }
        } else if ty.is_dir() {
            copy_dir(&src, &dst)?;
        } else {
            copy_file(&src, &dst)?;
        }
    }
    Ok(())
}

/// 目录下的直接子项（目录不存在时返回空）。
pub fn list_dir(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// 目录是否存在且非空。
pub fn dir_is_non_empty(path: &Path) -> bool {
    fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// 把相对路径补成绝对路径（不解析符号链接）。
pub fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 在 `$PATH` 中查找可执行文件。
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate.as_path()))
}

/// `uv tool install` 默认把可执行文件放在 `~/.local/bin`，有些环境的 PATH 不包含它。
pub fn find_uv_tool(program: &str) -> Option<PathBuf> {
    if let Some(found) = find_in_path(program) {
        return Some(found);
    }
    let home = std::env::var_os("HOME")?;
    let candidate = PathBuf::from(home).join(".local/bin").join(program);
    is_executable(&candidate).then_some(candidate)
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else { return false };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(OsStr::new("exe")))
    }
}

/// 一条即将执行的外部命令。
pub struct Cmd<'a> {
    program: &'a str,
    args: Vec<String>,
    dir: &'a Path,
    envs: Vec<(String, String)>,
}

impl<'a> Cmd<'a> {
    pub fn new(program: &'a str, dir: &'a Path) -> Self {
        Cmd { program, args: Vec::new(), dir, envs: Vec::new() }
    }

    /// 加入一个参数；字符串与路径都可以。
    pub fn arg(&mut self, value: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(value.as_ref().to_string_lossy().into_owned());
        self
    }

    /// 加入一组参数。
    pub fn args<I, S>(&mut self, values: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args.extend(values.into_iter().map(|v| v.as_ref().to_string_lossy().into_owned()));
        self
    }

    /// 追加一个环境变量；值可以是字符串或路径。
    pub fn env(&mut self, key: impl Into<String>, value: impl AsRef<OsStr>) -> &mut Self {
        self.envs.push((key.into(), value.as_ref().to_string_lossy().into_owned()));
        self
    }

    /// 展示用的命令行。
    pub fn line(&self) -> String {
        let mut line = self.program.to_string();
        for arg in &self.args {
            line.push(' ');
            line.push_str(&shell_quote(arg));
        }
        line
    }

    fn build(&self) -> Command {
        let mut command = Command::new(self.program);
        command.args(&self.args).current_dir(self.dir);
        for (key, value) in &self.envs {
            command.env(key, value);
        }
        command
    }

    /// 执行命令并等待结束。继承当前环境变量（`UV_FIND_LINKS` 之类的外部配置因此生效）；
    /// stderr 一边透传给用户一边留存，失败时放进错误说明里。
    pub fn run(&self) -> Result<()> {
        eprintln!("pyrox: $ {}", self.line());
        let mut child = self
            .build()
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.describe_launch_failure(&e))?;
        let stderr = pump_stderr(child.stderr.take());
        let status = child.wait().map_err(|e| format!("等待 {} 结束失败: {e}", self.program))?;
        let stderr = stderr.join().unwrap_or_default();
        if status.success() {
            return Ok(());
        }
        Err(self.describe_failure(&status, &stderr))
    }

    /// 以前台方式运行长命令（开发服务器）：输出直接透传，等待子进程结束后返回其退出码。
    pub fn run_foreground(&self) -> Result<ExitCode> {
        eprintln!("pyrox: $ {}", self.line());
        let mut child = self
            .build()
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| self.describe_launch_failure(&e))?;
        let status = child.wait().map_err(|e| format!("等待 {} 结束失败: {e}", self.program))?;
        Ok(exit_code(status))
    }

    fn describe_launch_failure(&self, e: &io::Error) -> String {
        if e.kind() == io::ErrorKind::NotFound {
            format!("找不到命令 {}: 请先安装并加入 PATH", self.program)
        } else {
            format!("无法执行 {}: {e}", self.line())
        }
    }

    fn describe_failure(&self, status: &ExitStatus, stderr: &[u8]) -> String {
        let mut message = format!(
            "命令执行失败（{}），工作目录 {}：\n  $ {}",
            status,
            self.dir.display(),
            self.line()
        );
        let stderr = String::from_utf8_lossy(stderr);
        let stderr = stderr.trim();
        if stderr.is_empty() {
            message.push_str("\n该命令没有输出 stderr。");
        } else {
            message.push_str("\nstderr:\n");
            message.push_str(stderr);
        }
        message
    }
}

/// 把子进程的 stderr 原样转写到本进程的 stderr，同时留存一份副本。
fn pump_stderr<R: Read + Send + 'static>(
    reader: Option<R>,
) -> std::thread::JoinHandle<Vec<u8>> {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buffer = [0u8; 8192];
        while let Ok(Some(read)) = reader.as_mut().map(|r| r.read(&mut buffer)).transpose() {
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            let _ = io::stderr().write_all(chunk);
            if let Ok(mut sink) = sink.lock() {
                sink.extend_from_slice(chunk);
            }
        }
        Arc::try_unwrap(captured)
            .map(|m| m.into_inner().unwrap_or_default())
            .unwrap_or_default()
    })
}

/// 把 `ExitStatus` 转成退出码：被信号终止时按 128 + 信号号的惯例处理。
pub fn exit_code(status: ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        ExitCode::from(code as u8)
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return ExitCode::from((128 + signal) as u8);
            }
        }
        ExitCode::from(1)
    }
}

/// 为了在日志里展示命令行而做的最小化引用。
fn shell_quote(arg: &str) -> String {
    if arg.is_empty()
        || arg.chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '"' | '\'' | '$' | '`' | '\\'))
    {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_tag_to_python_version() {
        assert_eq!(
            python_version_from_wheel("pyrox_core-0.1.0-cp314-cp314-macosx_11_0_arm64.whl")
                .as_deref(),
            Some("3.14")
        );
        assert_eq!(
            python_version_from_wheel("x-1.0-cp312-cp312-manylinux_2_17_x86_64.whl").as_deref(),
            Some("3.12")
        );
        assert_eq!(
            python_version_from_wheel("x-1.0-cp310-cp310-win_amd64.whl").as_deref(),
            Some("3.10"),
        );
        assert_eq!(
            python_version_from_wheel("x-1.0-cp313t-cp313t-linux_x86_64.whl").as_deref(),
            Some("3.13t")
        );
        assert_eq!(python_version_from_wheel("pyrox-0.1.0-py3-none-any.whl"), None);
    }

    #[test]
    fn toml_lookup() {
        let text = "[project]\nname = \"my-gw\"\nversion = \"0.1.0\"\n\n[tool.maturin]\nmodule-name = \"x\"";
        assert_eq!(toml_string_value(text, "project", "name").as_deref(), Some("my-gw"));
        assert_eq!(
            toml_string_value(text, "tool.maturin", "module-name").as_deref(),
            Some("x")
        );
        assert_eq!(toml_string_value(text, "tool.uv", "package"), None);
        assert_eq!(header_name("[[bin]]").as_deref(), Some("bin"));
        assert_eq!(header_name("[tool.maturin] # x").as_deref(), Some("tool.maturin"));
        assert!(toml_has_key(
            "[dependencies]\npyrox-core = { version = \"0.1\", default-features = false }\n",
            "dependencies",
            "pyrox-core"
        ));
        assert!(!toml_has_key("[dependencies]\npyo3 = \"0.30\"\n", "dependencies", "pyrox-core"));
    }

    #[test]
    fn name_conversion() {
        assert_eq!(ident("demo-rs"), "demo_rs");
        assert!(validate_project_name("demo-rs").is_ok());
        assert!(validate_project_name("demo_rs").is_ok());
        assert!(validate_project_name("1demo").is_err());
        assert!(validate_project_name("de.mo").is_err());
        assert!(validate_project_name("").is_err());
    }
}
