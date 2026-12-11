use pyo3::prelude::*;
use pyrox_spike::engine::Arg;
fn main() {
    pyrox_spike::interpreter::initialize(&pyrox_spike::resolve_paths(std::path::Path::new(".")).unwrap()).unwrap();
    Python::attach(|py| {
        for (name, a) in [("None", Arg::None), ("Str", Arg::Str("x"))] {
            let o = a.into_py(py);
            println!("{name}: 类型 {}，长度 {:?}", o.bind(py).get_type(), o.bind(py).len());
        }
    });
}
