//! 暴露给 Python 的 SDK：Python 侧 `import {{ident}}_sdk` 即可调用。
//! 存根由宏生成，IDE 可补全；运行时方法体在编译的 _native 模块中。

use pyo3::prelude::*;

/// SDK 的错误类型。实现 Into<PyErr> 后，宏会把它转成 Python 异常。
#[derive(Debug, thiserror::Error)]
pub enum SdkError {
#[error("sdk error: {0}")]
Other(String),
}

impl From<SdkError> for PyErr {
fn from(e: SdkError) -> Self {
    pyo3::exceptions::PyRuntimeError::new_err(e.to_string())
}
}

#[pyrox::class]
#[derive(Clone)]
pub struct {{class}} {
factor: i64,
}

#[pyrox::sdk(name = "{{ident}}_sdk")]
impl {{class}} {
#[new]
#[pyo3(signature = (factor=None))]
fn new(factor: Option<i64>) -> PyResult<Self> {
    Ok({{class}} { factor: factor.unwrap_or(1) })
}

/// 示例：Python 侧 `await sdk.multiply(3, 4)`。
async fn multiply(&self, a: i64, b: i64) -> Result<i64, SdkError> {
    Ok(a * b * self.factor)
}
}
