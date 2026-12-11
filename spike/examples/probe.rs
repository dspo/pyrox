//! 探针：验证显式初始化后解释器的路径与第三方 C 扩展是否正常。
use pyo3::prelude::*;
use pyo3::types::PyModuleMethods;
use std::path::Path;

fn main() {
    let paths = pyrox_spike::resolve_paths(Path::new(".")).unwrap();
    pyrox_spike::interpreter::initialize(&paths).unwrap();
    println!("初始化方式: 显式 PyConfig（{}）", pyrox_spike::interpreter::describe(&paths));
    Python::attach(|py| {
        let sys = py.import("sys").unwrap();
        let ver: String = sys.getattr("version").unwrap().extract().unwrap();
        println!("解释器版本: {}", ver.split_whitespace().next().unwrap());
        println!("sys.prefix: {}", sys.getattr("prefix").unwrap().extract::<String>().unwrap());
        println!("sys.executable: {}", sys.getattr("executable").unwrap().extract::<String>().unwrap());
        println!("sys.base_prefix: {}", sys.getattr("base_prefix").unwrap().extract::<String>().unwrap());
        println!("encodings 模块路径: {}", py.import("encodings").unwrap().getattr("__file__").unwrap().extract::<String>().unwrap());
        match py.import("numpy") {
            Ok(m) => println!("numpy 导入: 成功，版本 {}", m.getattr("__version__").unwrap().extract::<String>().unwrap()),
            Err(e) => println!("numpy 导入: 失败 -> {e}"),
        }
        let zst = py.import("_ssl").unwrap();
        println!("lib-dynload 中的 C 扩展（_ssl）: {}", zst.getattr("__file__").unwrap().extract::<String>().unwrap());
    });
}
