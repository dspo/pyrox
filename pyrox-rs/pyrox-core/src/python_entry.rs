//! whl 形态的入口：由 Python 解释器启动，在调用方所在线程（主线程）上驱动事件循环。
//!
//! 纯 Python 工程通过 `python -m pyrox` 调用 pyrox-core 自带的模块；
//! 混合工程的 `lib.rs` 也直接调用这里的 [`serve`]，避免重复胶水代码。

use std::path::Path;

use pyo3::prelude::*;
use pyrox_rt;

use crate::Engine;

/// 启动引擎并阻塞，直到收到停止信号且在途请求排空完毕。
///
/// `event_loop` 是调用方创建的 asyncio 事件循环；引擎在当前线程上驱动它，
/// 所有 Python handler 都在这个线程上执行。返回前引擎已经完成优雅停机。
pub fn serve(
    event_loop: Bound<'_, PyAny>,
    project_dir: impl AsRef<Path>,
    config_dir: impl AsRef<Path>,
    module: &str,
    listen: &str,
) -> PyResult<()> {
    // 配置目录与业务目录都相对于项目目录；先转成绝对路径，
    // 因为加入 sys.path 的路径必须在工作目录变化之后仍然有效。
    let project_dir = project_dir.as_ref();
    let app_dir = project_dir.join("app");
    let config_dir = project_dir.join(config_dir.as_ref());
    let engine = Engine::new(project_dir, listen).app_dir(app_dir).config(config_dir, module);
    // 这是同步函数：占用当前线程直到引擎退出。
    pyrox_rt::run_until_complete(event_loop, engine.serve_config())
}

/// `#[pymodule]` 的函数体：供 pyrox-core 自身的 wheel 与混合工程的 lib.rs 复用。
/// 参数全部是字符串，便于从 Python 侧传入。
pub fn serve_str(
    event_loop: Bound<'_, PyAny>,
    project_dir: &str,
    config_dir: &str,
    module: &str,
    listen: &str,
) -> PyResult<()> {
    serve(event_loop, project_dir, config_dir, module, listen)
}
