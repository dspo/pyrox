//! JSON 转换的测试（`pyrox_rt::pyjson`）。
//!
//! 这些操作只需持有 GIL，直接在 `Python::attach` 中进行，不需要事件循环，也不修改全局状态。

mod common;

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString};
use serde_json::{json, Value};

use common::init_interpreter;

/// `json_to_py` 对 null、布尔、整数、浮点、字符串的转换结果正确。
#[test]
fn json_to_py_scalars() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let null = json_to_py(py, &Value::Null)?;
        assert!(null.is_none(), "null 应转为 None");

        let t = json_to_py(py, &json!(true))?;
        assert!(t.is_instance_of::<PyBool>() && t.extract::<bool>()?);
        let f = json_to_py(py, &json!(false))?;
        assert!(f.is_instance_of::<PyBool>() && !f.extract::<bool>()?);

        let i = json_to_py(py, &json!(42))?;
        assert!(i.is_instance_of::<PyInt>(), "整数应转为 int，实际类型 {}", i.get_type().name()?);
        assert_eq!(i.extract::<i64>()?, 42);
        // 超出 f64 精确范围的整数也不能丢失精度。
        let big = json_to_py(py, &json!(9_007_199_254_740_993i64))?;
        assert_eq!(big.extract::<i64>()?, 9_007_199_254_740_993);
        // 负数。
        let neg = json_to_py(py, &json!(-7))?;
        assert_eq!(neg.extract::<i64>()?, -7);

        let flt = json_to_py(py, &json!(1.5))?;
        assert!(flt.is_instance_of::<PyFloat>(), "浮点应转为 float");
        assert_eq!(flt.extract::<f64>()?, 1.5);
        // 带小数部分的负数。
        let flt2 = json_to_py(py, &json!(-0.25))?;
        assert_eq!(flt2.extract::<f64>()?, -0.25);

        let s = json_to_py(py, &json!("hello"))?;
        assert!(s.is_instance_of::<PyString>());
        assert_eq!(s.extract::<String>()?, "hello");
        // 空字符串与包含 Unicode 的字符串。
        let s2 = json_to_py(py, &json!(""))?;
        assert_eq!(s2.extract::<String>()?, "");
        let s3 = json_to_py(py, &json!("pyrox 运行时 🚀"))?;
        assert_eq!(s3.extract::<String>()?, "pyrox 运行时 🚀");
        Ok(())
    })
    .unwrap();
}

/// `json_to_py` 对数组的转换结果正确，包括嵌套与空数组。
#[test]
fn json_to_py_arrays() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let arr = json_to_py(py, &json!([1, "two", 3.0, null, true]))?;
        let list = arr.cast::<PyList>()?;
        assert_eq!(list.len(), 5);
        let items: Vec<Bound<'_, PyAny>> = list.iter().collect();
        assert_eq!(items[0].extract::<i64>()?, 1);
        assert_eq!(items[1].extract::<String>()?, "two");
        assert_eq!(items[2].extract::<f64>()?, 3.0);
        assert!(items[3].is_none());
        assert!(items[4].extract::<bool>()?);

        // 空数组。
        let empty = json_to_py(py, &json!([]))?;
        assert_eq!(empty.cast::<PyList>()?.len(), 0);

        // 嵌套数组。
        let nested = json_to_py(py, &json!([[1, 2], [3, 4]]))?;
        let nested = nested.cast::<PyList>()?;
        let row = nested.get_item(1)?;
        let inner = row.cast::<PyList>()?;
        let a = inner.get_item(0)?;
        let b = inner.get_item(1)?;
        assert_eq!(a.extract::<i64>()?, 3);
        assert_eq!(b.extract::<i64>()?, 4);
        Ok(())
    })
    .unwrap();
}

/// `json_to_py` 对对象的转换结果正确，包括嵌套对象与空对象。
#[test]
fn json_to_py_objects() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let obj = json_to_py(py, &json!({"a": 1, "b": [true, null], "c": {"d": "x"}}))?;
        let dict = obj.cast::<PyDict>()?;
        assert_eq!(dict.len(), 3);
        let a = dict.get_item("a")?.expect("应有键 a");
        assert_eq!(a.extract::<i64>()?, 1);
        let b = dict.get_item("b")?.expect("应有键 b");
        assert_eq!(b.cast::<PyList>()?.len(), 2);
        let c = dict.get_item("c")?.expect("应有键 c");
        let d = c.cast::<PyDict>()?.get_item("d")?.expect("应有键 d");
        assert_eq!(d.extract::<String>()?, "x");

        let empty = json_to_py(py, &json!({}))?;
        assert_eq!(empty.cast::<PyDict>()?.len(), 0);
        Ok(())
    })
    .unwrap();
}

/// `py_to_json` 对 None、布尔、整数、浮点、字符串的转换结果正确。
#[test]
fn py_to_json_scalars() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let none = py.None();
        assert_eq!(py_to_json(&none.into_bound(py))?, Value::Null);

        let t = PyBool::new(py, true).to_owned().into_any();
        assert_eq!(py_to_json(&t)?, json!(true));
        let f = PyBool::new(py, false).to_owned().into_any();
        assert_eq!(py_to_json(&f)?, json!(false));

        let i = PyInt::new(py, 42).to_owned().into_any();
        assert_eq!(py_to_json(&i)?, json!(42));
        // Python 的 bool 是 int 的子类：true 转为 JSON 的 true，而不是 1。
        let neg = PyInt::new(py, -7).to_owned().into_any();
        assert_eq!(py_to_json(&neg)?, json!(-7));

        let flt = PyFloat::new(py, 1.5).to_owned().into_any();
        assert_eq!(py_to_json(&flt)?, json!(1.5));

        let s = PyString::new(py, "hello").to_owned().into_any();
        assert_eq!(py_to_json(&s)?, json!("hello"));
        let s2 = PyString::new(py, "pyrox 运行时 🚀").to_owned().into_any();
        assert_eq!(py_to_json(&s2)?, json!("pyrox 运行时 🚀"));
        Ok(())
    })
    .unwrap();
}

/// `py_to_json` 对列表与字典的转换结果正确，包括嵌套。
#[test]
fn py_to_json_containers() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let list = PyList::new(py, vec![1i64, 2, 3])?.into_any();
        assert_eq!(py_to_json(&list)?, json!([1, 2, 3]));

        let empty_list = PyList::empty(py).into_any();
        assert_eq!(py_to_json(&empty_list)?, json!([]));

        let dict = PyDict::new(py);
        dict.set_item("a", 1i64)?;
        dict.set_item("b", "x")?;
        let dict: Bound<'_, PyAny> = dict.into_any();
        assert_eq!(py_to_json(&dict)?, json!({"a": 1, "b": "x"}));

        let empty_dict: Bound<'_, PyAny> = PyDict::new(py).into_any();
        assert_eq!(py_to_json(&empty_dict)?, json!({}));

        // 嵌套：{"items": [1, {"k": null}]}
        let inner = PyDict::new(py);
        inner.set_item("k", py.None())?;
        let items = PyList::new(py, vec![PyInt::new(py, 1).to_owned().into_any(), inner.into_any()])?;
        let outer = PyDict::new(py);
        outer.set_item("items", items)?;
        let outer: Bound<'_, PyAny> = outer.into_any();
        assert_eq!(py_to_json(&outer)?, json!({"items": [1, {"k": null}]}));
        Ok(())
    })
    .unwrap();
}

/// 函数、类型之类的不可表示对象转换为 Null，而不是报错。
#[test]
fn py_to_json_unrepresentable_becomes_null() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::py_to_json;

        let f = py.eval(c"(lambda x: x)", None, None)?;
        assert_eq!(py_to_json(&f)?, Value::Null, "函数应转为 Null");

        let t = py.eval(c"ValueError", None, None)?;
        assert_eq!(py_to_json(&t)?, Value::Null, "类型应转为 Null");

        // 由 Python 字面量创建的对象实例。
        let obj = py.eval(c"object()", None, None)?;
        assert_eq!(py_to_json(&obj)?, Value::Null, "object() 实例应转为 Null");

        // 元组不是列表，当前实现把它视为不可表示对象。
        let tup = py.eval(c"(1, 2)", None, None)?;
        assert_eq!(py_to_json(&tup)?, Value::Null, "元组应转为 Null");
        Ok(())
    })
    .unwrap();
}

/// `json_to_py` 与 `py_to_json` 互为逆运算：往返后值保持不变。
#[test]
fn roundtrip_preserves_value() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::{json_to_py, py_to_json};

        let cases = vec![
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(-123),
            json!(1.5),
            json!(-0.25),
            json!(""),
            json!("hello"),
            json!([]),
            json!([1, 2, 3]),
            json!({}),
            json!({"a": 1, "b": [true, null, "x"], "c": {"d": 2.5}}),
        ];
        for v in cases {
            let py_obj = json_to_py(py, &v)?;
            let back = py_to_json(&py_obj)?;
            assert_eq!(back, v, "往返后值应不变");
        }
        Ok(())
    })
    .unwrap();
}

/// 转换出的对象在 Python 侧可用：用 `json.dumps` 序列化后与原始 JSON 文本一致。
#[test]
fn json_to_py_is_usable_from_python() {
    init_interpreter();
    Python::attach(|py| -> PyResult<()> {
        use pyrox_rt::pyjson::json_to_py;

        let v = json!({"name": "pyrox", "n": 1, "ok": true, "tags": ["a", "b"], "meta": null});
        let obj = json_to_py(py, &v)?;
        let dumps = py.import("json")?.getattr("dumps")?;
        let s: String = dumps.call1((&obj,))?.call_method1("replace", (" ", ""))?.extract()?;
        assert_eq!(s, r#"{"name":"pyrox","n":1,"ok":true,"tags":["a","b"],"meta":null}"#);
        Ok(())
    })
    .unwrap();
}
