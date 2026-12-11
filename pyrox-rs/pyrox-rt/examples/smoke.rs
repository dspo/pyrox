//! pyrox-rt 的冒烟验证：解释器初始化后，在事件循环内依次导入模块并调用 Python。
use pyo3::prelude::*;
use pyrox_rt::{run, Runtime};
fn main() {
    let paths = pyrox_rt::InterpreterPaths::from_venv(std::path::Path::new("/Users/chenzhongrun/projects/dspo/pyrox/spike/.venv")).expect("定位 .venv");
    pyrox_rt::interpreter::initialize(&paths).expect("初始化解释器");
    let tmp = std::env::temp_dir().join("pyrox-rt-smoke");
    std::fs::create_dir_all(&tmp).unwrap();
    let tmp = tmp.to_string_lossy().into_owned();
    Python::attach(|py| {
        run(py, async move {
            Python::attach(|py| -> pyo3::PyResult<()> {
                let dir = std::path::PathBuf::from(tmp);
                let rt = Runtime::new(py, &dir, &[])?;
                let _ = rt;
                for name in ["encodings", "json", "numpy"] {
                    py.import(name)?;
                    eprintln!("导入 {name}: 成功");
                }
                Ok(())
            })
        })
    }).expect("冒烟验证应通过");
    eprintln!("冒烟验证通过");
}
