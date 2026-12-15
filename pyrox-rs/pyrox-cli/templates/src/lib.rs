//! 宿主的库：把 SDK crate 的注册信息转交给 main.rs。
//! SDK 本身在 crates/{{ident}}_sdk/ 中，用 #[pyrox::sdk] 暴露给 Python。

pub use {{ident}}_sdk::SDK;
