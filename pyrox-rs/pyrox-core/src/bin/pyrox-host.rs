//! 预编译的宿主二进制：纯 Python 工程在 bin 形态下使用，不需要 Rust 工具链。
//!
//! 用法：pyrox-host <项目目录> [--listen 地址] [--config 配置目录] [--module 配置模块名] [--app 业务代码目录]

#[path = "../host_args.rs"]
mod host_args;

fn main() {
    let args = host_args::parse();
    if let Err(e) = run(&args) {
        eprintln!("pyrox-host: {e}");
        std::process::exit(1);
    }
}

fn run(args: &host_args::Args) -> Result<(), String> {
    let project_dir = std::fs::canonicalize(&args.project_dir)
        .map_err(|e| format!("项目目录 {} 不存在: {e}", args.project_dir))?;
    let engine = pyrox_core::Engine::new(&project_dir, &args.listen)
        .app_dir(project_dir.join(&args.app_dir))
        .config(project_dir.join(&args.config_dir), &args.module);
    // bin 形态：显式配置 PyConfig 初始化解释器，必须在任何 pyo3 调用之前。
    engine.init_interpreter()?;
    // 主线程被 Python 事件循环占用；Tokio 的工作线程处理请求。
    pyo3::Python::attach(|py| pyrox_rt::run(py, engine.serve_config()))
        .map_err(|e| e.to_string())
}


