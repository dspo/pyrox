//! pyrox-rt：Pyrox 的 CPython 运行时（微内核底座）。
//!
//! 只依赖 Tokio 与 PyO3，不依赖任何 Web 框架。提供四项能力：
//! 解释器的初始化（[`interpreter`]）、Python 可调用对象的调用桥接（[`python`]）、
//! 事件循环的驱动与任务提交（[`runtime`]）、项目模块的缓存清理与重新导入（[`runtime::reload_modules`]）。
//! 上层的网关与 Web 框架通过这些接口使用 Python，不需要接触 PyO3 的事件循环细节。

pub mod interpreter;
pub mod pyjson;
pub mod python;
pub mod runtime;

pub use interpreter::InterpreterPaths;
pub use python::PyCallable;
pub use runtime::{future_into_py, run, run_until_complete, Runtime, SdkRegistration, SdkRegistrar};
pub use runtime::sdk;
