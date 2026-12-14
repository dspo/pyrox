//! 各子命令的实现。每个模块暴露一个 `run` 函数，返回值是给用户看的错误说明。

pub mod add_rust;
pub mod adopt;
pub mod build;
pub mod develop;
pub mod env;
pub mod init;
pub mod serve;
