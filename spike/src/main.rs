use std::path::Path;

fn main() {
    // 先转成绝对路径：之后会切换工作目录，相对路径会失效。
    let project_dir = std::env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let project_dir = std::fs::canonicalize(&project_dir).unwrap().to_string_lossy().into_owned();
    let paths = match pyrox_spike::resolve_paths(Path::new(&project_dir)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("pyrox-spike 启动失败: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = pyrox_spike::interpreter::initialize(&paths) {
        eprintln!("pyrox-spike 初始化解释器失败: {e}");
        std::process::exit(1);
    }
    eprintln!("解释器已初始化（{}）", pyrox_spike::interpreter::describe(&paths));

    // 主线程被 Python 事件循环占用；Tokio 的工作线程负责处理 Axum 请求。
    let result = pyo3::Python::attach(|py| {
        pyo3_async_runtimes::tokio::run(py, async move { pyrox_spike::run(&project_dir).await })
    });
    if let Err(e) = result {
        pyo3::Python::attach(|py| e.print_and_set_sys_last_vars(py));
        std::process::exit(1);
    }
}
