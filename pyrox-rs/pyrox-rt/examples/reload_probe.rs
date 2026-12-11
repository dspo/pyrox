use std::path::PathBuf;
use pyo3::prelude::*;
use pyrox_rt::{run, runtime::reload_modules};
fn main() {
    pyrox_rt::interpreter::initialize(&pyrox_rt::InterpreterPaths::from_venv(std::path::Path::new("/Users/chenzhongrun/projects/dspo/pyrox/spike/.venv")).unwrap()).unwrap();
    let tmp = std::env::temp_dir().join("pyrox-reload-probe");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("mod_a.py"), "X = 1\n").unwrap();
    let tmp_s = tmp.to_string_lossy().into_owned();
    Python::attach(|py| run(py, async move {
        Python::attach(|py| -> PyResult<()> {
            let dir = PathBuf::from(tmp_s);
            py.import("sys")?.getattr("path")?.call_method1("insert", (0, dir.to_string_lossy().to_string()))?;
            let first = py.import("mod_a")?;
            println!("首次 X = {}", first.getattr("X")?.extract::<i64>()?);
            std::thread::sleep(std::time::Duration::from_millis(1100));
            std::fs::write(dir.join("mod_a.py"), "X = 2\n").unwrap();
            let m = reload_modules(py, &dir, &dir, "mod_a")?;
            println!("reload_modules 后 X = {:?}", m.bind(py).getattr("X")?.extract::<i64>());
            let cache = py.import("sys")?.getattr("path_importer_cache")?;
            cache.call_method0("clear")?;
            let m2 = PyModule::import(py, "mod_a")?;
            println!("clear 后再 import X = {}", m2.getattr("X")?.extract::<i64>()?);
            Ok(())
        })
    })).unwrap();
}
