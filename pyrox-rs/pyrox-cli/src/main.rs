//! `pyrox`：Pyrox 网关框架的工程脚手架与构建工具。
//!
//! 本 crate 只负责生成工程骨架、调用 `uv` / `cargo` / `maturin`，本身不链接 Python。
//! 这里只做参数解析与分发，各子命令的实现见 `commands/`。

mod commands;
mod templates;
mod util;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::commands::{add_rust, adopt, build, develop, init, serve};

#[derive(Parser)]
#[command(
    name = "pyrox",
    version,
    about = "Pyrox 网关框架的工程脚手架与构建工具",
    long_about = "Pyrox 网关框架的工程脚手架与构建工具。\n\
                  本工具只生成工程骨架并调用 uv / cargo / maturin，自身不链接 Python。"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 在 <NAME> 目录下生成工程骨架（目录已存在且非空时拒绝）
    Init {
        /// 新工程所在的目录；工程名取自该路径的最后一段
        name: PathBuf,
        /// 生成混合工程（额外生成 Cargo.toml、src/main.rs、src/lib.rs 与 python 入口包）
        #[arg(long)]
        rust: bool,
    },
    /// 把工程中的 Rust SDK 安装到 .venv（editable）：单测可直接 import，IDE 获得类型提示
    Develop {
        /// 工程目录，默认为当前目录
        path: Option<PathBuf>,
    },
    /// 启动开发服务器：同步 uv 环境后运行引擎（前台运行，Ctrl+C 停止）
    Serve {
        /// 工程目录，默认为当前目录
        path: Option<PathBuf>,
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:8080", value_name = "ADDR")]
        listen: String,
    },
    /// 构建制品：混合工程产出 bin 或 whl，纯 Python 工程产出 bin 目录包
    Build {
        /// 工程目录，默认为当前目录
        path: Option<PathBuf>,
        /// 制品类型
        #[arg(long, value_enum, value_name = "KIND")]
        target: Target,
        /// 输出路径：whl 为目录（默认 dist/）；混合工程 bin 为文件（默认 dist/<NAME>）；
        /// 纯 Python 工程的 bin 为目录包（默认 dist/）
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// 把纯 Python 工程升级为混合工程（已有 Cargo.toml 时拒绝）
    AddRust {
        /// 工程目录，默认为当前目录
        path: Option<PathBuf>,
    },
    /// 把已有的纯 Axum 项目接入 Pyrox（不修改已有的 Rust 源文件）
    Adopt {
        /// 项目目录，默认为当前目录
        path: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Target {
    /// 原生可执行文件
    Bin,
    /// Python wheel
    Whl,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // `serve` 透传子进程的退出码，其它命令成功时返回 0。
    let result: Result<ExitCode, String> = match cli.command {
        Command::Init { name, rust } => init::run(&name, rust).map(|_| ExitCode::SUCCESS),
        Command::Develop { path } => develop::run(path.as_deref()).map(|_| ExitCode::SUCCESS),
        Command::Serve { path, listen } => serve::run(path.as_deref(), &listen),
        Command::Build {
            path,
            target,
            output,
        } => build::run(path.as_deref(), target, output.as_deref()).map(|_| ExitCode::SUCCESS),
        Command::AddRust { path } => add_rust::run(path.as_deref()).map(|_| ExitCode::SUCCESS),
        Command::Adopt { path } => adopt::run(path.as_deref()).map(|_| ExitCode::SUCCESS),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("错误: {message}");
            ExitCode::from(1)
        }
    }
}
