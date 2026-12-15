//! 暴露给 Python 的 `Request` 代理对象。
//!
//! 持有 Rust 原生的请求数据，仅在 Python 访问某个属性时才转换为 Python 对象。
//! HTTP 报文的解析全部在 Rust 侧完成，handler 拿到的已经是结构化的数据。

use std::collections::HashMap;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};
use tokio::sync::Mutex;

/// 请求体：按需消费。`await req.body.json()`、`await req.body.form()`、`await req.body.bytes()`
/// 第一次调用时才读取并解析请求体，之后复用结果。
#[pyclass]
pub struct Body {
    inner: std::sync::Arc<BodyInner>,
    /// 请求体的 Content-Type 头，multipart 解析需要其中的 boundary。
    content_type: Option<String>,
}

struct BodyInner {
    /// 尚未读取的原始请求体；读取后置为 None。
    pending: tokio::sync::Mutex<Option<axum::body::Body>>,
    /// 读取后的原始字节。
    bytes: std::sync::OnceLock<Vec<u8>>,
}

impl BodyInner {
    /// 读取请求体；只读取一次，之后返回缓存的字节。
    async fn read(&self) -> Result<Vec<u8>, String> {
        if let Some(b) = self.bytes.get() {
            return Ok(b.clone());
        }
        // 用 try_read_or_init 的方式：先取锁，再检查缓存，避免并发读取两次。
        let mut pending = self.pending.lock().await;
        if let Some(b) = self.bytes.get() {
            return Ok(b.clone());
        }
        let body = pending.take().ok_or_else(|| "请求体已经被消费".to_string())?;
        let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024)
            .await
            .map_err(|e| format!("读取请求体失败: {e}"))?
            .to_vec();
        let _ = self.bytes.set(bytes.clone());
        Ok(bytes)
    }
}

#[pymethods]
impl Body {
    /// 返回请求体的 memoryview 视图。重复调用返回同一份数据。
    /// 视图可以直接交给 NumPy、PyTorch 等库的 frombuffer，不会再次复制。
    fn bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let bytes = inner.read().await.map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| -> PyResult<_> {
                let obj = pyo3::types::PyBytes::new(py, &bytes);
                let mv = py.import("builtins")?.call_method1("memoryview", (obj,))?;
                Ok::<_, PyErr>(mv.unbind())
            })
        })?
        .into_any())
    }

    /// 逐块读取请求体的异步迭代器：`async for chunk in req.body.stream():`。
    /// 每一块是 memoryview，块的大小由网络到达的分块决定。适合处理大文件，不必把整个请求体放进内存。
    /// 已经用 bytes、json、form 读取过请求体之后再调用，会以单块的形式返回已读取的全部字节。
    fn stream<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = BodyStream { inner: self.inner.clone(), done: false };
        Ok(Py::new(py, stream)?.into_bound(py).clone().into_any())
    }

    /// 把请求体解析为 JSON。请求体不是合法的 JSON 时抛出 ValueError。
    fn json<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let bytes = inner.read().await.map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("请求体不是合法的 JSON: {e}")))?;
            Python::attach(|py| Ok::<_, PyErr>(pyrox_rt::pyjson::json_to_py(py, &value)?.unbind()))
        })?
        .into_any())
    }

    /// 解析 multipart/form-data：返回 ``(fields, files)``。
    /// `fields` 是文本字段的字典；`files` 是 `UploadFile` 的字典，按字段名索引，同名字段只保留第一个。
    /// 请求体不是 multipart 时抛出 ValueError。
    fn multipart<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        let content_type = self.content_type.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let bytes = inner.read().await.map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            let boundary = multer::parse_boundary(content_type.as_deref().unwrap_or(""))
                .map_err(|_| pyo3::exceptions::PyValueError::new_err("请求体不是 multipart/form-data，缺少 boundary"))?;
            let mut fields = std::collections::HashMap::new();
            let mut files: Vec<(String, UploadFile)> = Vec::new();
            let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) });
            let mut parser = multer::Multipart::new(stream, boundary);
            while let Some(part) = parser.next_field().await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))? {
                let name = part.name().unwrap_or("").to_string();
                if name.is_empty() {
                    continue;
                }
                let file_name = part.file_name().map(str::to_string);
                let content_type = part.content_type().map(|s| s.to_string());
                let data = part.bytes().await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
                if file_name.is_some() {
                    files.push((name.clone(), UploadFile { filename: file_name.unwrap_or_default(), content_type, size: data.len() as u64, data: data.to_vec() }));
                } else {
                    fields.entry(name).or_insert_with(|| String::from_utf8_lossy(&data).into_owned());
                }
            }
            Python::attach(|py| -> PyResult<_> {
                let out = PyDict::new(py);
                let fields_dict = PyDict::new(py);
                for (k, v) in fields {
                    fields_dict.set_item(k, v)?;
                }
                let files_dict = PyDict::new(py);
                for (k, f) in files {
                    if !files_dict.contains(k.as_str())? {
                        files_dict.set_item(k, Py::new(py, f)?)?;
                    }
                }
                out.set_item("fields", fields_dict)?;
                out.set_item("files", files_dict)?;
                Ok(out.into_any().unbind())
            })
        })?
        .into_any())
    }

    /// 把表单编码的请求体解析为字典。
    fn form<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let bytes = inner.read().await.map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| Ok::<_, PyErr>(parse_form(py, &bytes)?.into_any().unbind()))
        })?
        .into_any())
    }
}

/// multipart/form-data 中的一个文件部分。
#[pyclass]
pub struct UploadFile {
    filename: String,
    content_type: Option<String>,
    size: u64,
    data: Vec<u8>,
}

#[pymethods]
impl UploadFile {
    /// 客户端提供的文件名。
    #[getter]
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// 该部分的 Content-Type，没有时为 None。
    #[getter]
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// 文件内容的字节数。
    #[getter]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// 文件内容，返回 bytes。
    pub fn read(&self) -> &[u8] {
        &self.data
    }
}

/// 请求体的异步迭代器，实现 Python 的 `__aiter__` 与 `__anext__`。
#[pyclass]
struct BodyStream {
    inner: std::sync::Arc<BodyInner>,
    /// 已经读完的标志。
    done: bool,
}

#[pymethods]
impl BodyStream {
    fn __aiter__(slf: Py<Self>, py: Python<'_>) -> PyResult<Py<Self>> {
        Ok(slf.clone_ref(py))
    }

    /// 读取下一块。没有更多数据时抛出 StopAsyncIteration。
    fn __anext__<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.done {
            return Err(pyo3::exceptions::PyStopAsyncIteration::new_err(()));
        }
        let inner = self.inner.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            // 已被其他方法读取过：返回缓存的全部字节，然后结束。
            if let Some(cached) = inner.bytes.get() {
                return Python::attach(|py| -> PyResult<_> {
                    let obj = pyo3::types::PyBytes::new(py, cached);
                    Ok::<_, PyErr>(py.import("builtins")?.call_method1("memoryview", (obj,))?.unbind())
                });
            }
            let chunk = {
                let mut pending = inner.pending.lock().await;
                match pending.as_mut() {
                    None => None,
                    Some(body) => {
                        use http_body_util::BodyExt;
                        match body.frame().await {
                            Some(Ok(frame)) if frame.is_data() => Some(frame.into_data().unwrap_or_default().to_vec()),
                            Some(Ok(_)) => Some(Vec::new()),
                            Some(Err(e)) => return Err(pyo3::exceptions::PyRuntimeError::new_err(e.to_string())),
                            None => None,
                        }
                    }
                }
            };
            match chunk {
                Some(c) => Python::attach(|py| -> PyResult<_> {
                    let obj = pyo3::types::PyBytes::new(py, &c);
                    Ok::<_, PyErr>(py.import("builtins")?.call_method1("memoryview", (obj,))?.unbind())
                }),
                None => Err(pyo3::exceptions::PyStopAsyncIteration::new_err(())),
            }
        })?
        .into_any())
    }
}

/// 请求头：大小写不敏感的只读映射。`req.headers.get("Authorization")` 与
/// `req.headers.get("authorization")` 等价。
#[pyclass]
pub struct Headers {
    headers: hyper::http::HeaderMap,
}

#[pymethods]
impl Headers {
    /// 按名称读取请求头，名称大小写不敏感。不存在时返回 None。
    #[pyo3(signature = (name, default=None))]
    pub fn get(&self, py: Python<'_>, name: &str, default: Option<Py<PyAny>>) -> PyResult<Py<PyAny>> {
        let lower = name.to_ascii_lowercase();
        Ok(match self.headers.get(&lower).and_then(|v| v.to_str().ok()) {
            Some(v) => PyString::new(py, v).unbind().into_any(),
            None => default.unwrap_or_else(|| py.None()),
        })
    }

    /// 是否包含该请求头，名称大小写不敏感。
    pub fn __contains__(&self, name: &str) -> bool {
        self.headers.contains_key(name.to_ascii_lowercase())
    }

    /// 同名请求头的全部值，按出现顺序；不存在时为空列表。名称大小写不敏感。
    ///
    /// 多个 ``X-Forwarded-For`` 头各算一个值；单个头里用逗号分隔的列表（``a, b``）不在这里拆分，
    /// 由调用方按需处理。
    pub fn get_list<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyList>> {
        let lower = name.to_ascii_lowercase();
        let list = PyList::empty(py);
        for value in self.headers.get_all(&lower) {
            // 非 ASCII 的值（例如 base64 二进制）无法按 str 读取时跳过，与 ``get`` 的行为一致。
            if let Ok(vs) = value.to_str() {
                list.append(vs)?;
            }
        }
        Ok(list)
    }

    /// 全部请求头的 ``(name, value)`` 对，按出现顺序，同名头出现多次。名称为小写。
    pub fn multi_items<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for (name, value) in &self.headers {
            if let Ok(vs) = value.to_str() {
                list.append((name.as_str(), vs))?;
            }
        }
        Ok(list)
    }

    /// 返回全部请求头的字典，键为小写。
    pub fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        for (k, v) in &self.headers {
            if let Ok(vs) = v.to_str() {
                out.set_item(k.as_str(), vs)?;
            }
        }
        Ok(out)
    }

    pub fn __len__(&self) -> usize {
        self.headers.len()
    }

    pub fn keys<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for k in self.headers.keys() {
            list.append(k.as_str())?;
        }
        Ok(list)
    }
}

/// 请求的代理对象。handler 以 `req: Request` 作为参数时由引擎传入。
#[pyclass]
pub struct Request {
    method: String,
    path: String,
    query_string: String,
    /// 在 Rust 侧解析好的查询参数；同名参数保留最后一个值。
    query: HashMap<String, String>,
    /// 全部查询参数，按首次出现的键分组，保留重复的键与出现顺序。
    query_list: Vec<(String, Vec<String>)>,
    host: Option<String>,
    client_ip: Option<String>,
    headers: HeaderMap,
    /// 由路由器提取的路径参数，例如 /users/{id} 中的 id。
    path_params: HashMap<String, String>,
    body: Py<Body>,
    /// 请求的 scheme；明文 HTTP/1.1 的 URI 没有它，此时为 None（按 http 处理）。
    scheme: Option<String>,
}

use hyper::http::HeaderMap;

impl Request {
    /// 由请求的各个部分构造。`body` 是尚未读取的请求体。
    pub fn new(
        py: Python<'_>,
        parts: &hyper::http::request::Parts,
        path: &str,
        path_params: HashMap<String, String>,
        body: axum::body::Body,
    ) -> PyResult<Self> {
        let query_string = parts.uri.query().unwrap_or("").to_string();
        let query = parse_query(&query_string);
        let query_list = parse_query_list(&query_string);
        // Host 头缺失时（HTTP/2 或 HTTP/1.0 请求）退回到 URI 的 authority。
        let host = parts
            .headers
            .get(hyper::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| parts.uri.authority().map(|a| a.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // 明文 HTTP/1.1 的请求行是 origin-form，URI 没有 scheme；HTTP/2（h2c）的 :scheme 会进入 URI。
        // 引擎目前只处理明文连接，缺失时按 http。
        let scheme = parts.uri.scheme_str().map(str::to_string);
        let client_ip = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').next().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty());
        let content_type = parts.headers.get(hyper::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = Py::new(py, Body { inner: std::sync::Arc::new(BodyInner { pending: Mutex::new(Some(body)), bytes: std::sync::OnceLock::new() }), content_type })?;
        Ok(Request {
            method: parts.method.as_str().to_string(),
            path: path.to_string(),
            query_string,
            query,
            query_list,
            host,
            client_ip,
            headers: parts.headers.clone(),
            path_params,
            body,
            scheme,
        })
    }

    /// ``scheme://host``，用于 ``url`` 与 ``base_url``。
    ///
    /// 引擎只处理明文连接，请求里没有 scheme 时按 ``http``。Host 头与 URI 的 authority 都缺失时
    /// 得到 ``http://localhost``，与 Starlette 在没有 ``base_url`` 时的行为一致。
    fn base_url_root(&self) -> String {
        format!("{}://{}", self.scheme.as_deref().unwrap_or("http"), self.host.as_deref().unwrap_or("localhost"))
    }

    /// 用于判断 handler 的参数应传入 Request 还是字典。
    pub fn is_request(obj: &Bound<'_, PyAny>) -> bool {
        obj.get_type().name().map(|n| n == "Request").unwrap_or(false)
    }
}

#[pymethods]
impl Request {
    #[getter]
    pub fn method(&self) -> &str {
        &self.method
    }

    #[getter]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// 原始的查询字符串，不含开头的问号。
    #[getter]
    pub fn query_string(&self) -> &str {
        &self.query_string
    }

    /// 在 Rust 侧解析好的查询参数；同名参数保留最后一个值（与 Starlette 的 QueryParams 一致）。
    #[getter]
    pub fn query<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        for (k, v) in &self.query {
            out.set_item(k, v)?;
        }
        Ok(out)
    }

    /// 全部查询参数，保留重复的键：``?tags=a&tags=b`` -> ``{"tags": ["a", "b"]}``。
    /// 供 ``list[T]`` 类型的查询参数使用；没有出现的键不在字典中。
    #[getter]
    pub fn query_list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        for (k, values) in &self.query_list {
            out.set_item(k, PyList::new(py, values.iter().map(|v| PyString::new(py, v)))?)?;
        }
        Ok(out)
    }

    /// 完整的请求 URL：``http://host/path?query``。scheme 未知时按 ``http``。
    #[getter]
    pub fn url(&self) -> String {
        if self.query_string.is_empty() {
            format!("{}{}", self.base_url_root(), self.path)
        } else {
            format!("{}{}?{}", self.base_url_root(), self.path, self.query_string)
        }
    }

    /// ``http://host/``：不含路径与查询串。scheme 未知时按 ``http``。
    #[getter]
    pub fn base_url(&self) -> String {
        format!("{}/", self.base_url_root())
    }

    #[getter]
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// 客户端地址：优先取 X-Forwarded-For 中的第一个地址。
    #[getter]
    pub fn client_ip(&self) -> Option<&str> {
        self.client_ip.as_deref()
    }

    #[getter]
    pub fn headers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(Py::new(py, Headers { headers: self.headers.clone() })?.into_bound(py).clone().into_any())
    }

    /// 路由器从路径中提取的参数。
    #[getter]
    pub fn path_params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        for (k, v) in &self.path_params {
            out.set_item(k, v)?;
        }
        Ok(out)
    }

    /// 请求体，提供 `await req.body.json()`、`await req.body.form()`、`await req.body.bytes()`。
    #[getter]
    pub fn body<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(self.body.bind(py).clone().into_any())
    }

    /// 解析 Cookie 头得到的 cookie；同名多个取第一个。
    #[getter]
    pub fn cookies<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        if let Some(raw) = self.headers.get(hyper::http::header::COOKIE).and_then(|v| v.to_str().ok()) {
            for (k, v) in parse_cookies(raw) {
                out.set_item(k, v)?;
            }
        }
        Ok(out)
    }

    /// 请求体的 Content-Type，没有时为 None。
    #[getter]
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get(hyper::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
    }
}

/// 解析 Cookie 头：``a=1; b=2``，名字与值都去掉首尾空白，值两端的引号去掉。
pub fn parse_cookies(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                return None;
            }
            let v = v.trim();
            let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v);
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// 在 Rust 侧解析查询字符串，返回全部键值对（含重复键，按出现顺序）。解析失败时返回空。
pub fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    serde_urlencoded::from_bytes::<Vec<(String, String)>>(query.as_bytes()).unwrap_or_default()
}

/// 在 Rust 侧解析查询字符串，同名参数保留最后一个值（与 Starlette 的 QueryParams 一致）。
pub fn parse_query(query: &str) -> HashMap<String, String> {
    parse_query_pairs(query).into_iter().collect()
}

/// 按键分组全部查询参数：保留重复键与首次出现的顺序，``?tags=a&tags=b`` -> ``{"tags": ["a", "b"]}``。
/// 供 ``list[T]`` 类型的查询参数使用。
pub fn parse_query_list(query: &str) -> Vec<(String, Vec<String>)> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in parse_query_pairs(query) {
        match grouped.entry(k) {
            std::collections::hash_map::Entry::Occupied(mut e) => e.get_mut().push(v),
            std::collections::hash_map::Entry::Vacant(e) => {
                order.push(e.key().clone());
                e.insert(vec![v]);
            }
        }
    }
    order.into_iter().map(|k| (k.clone(), grouped.remove(&k).unwrap_or_default())).collect()
}

/// 在 Rust 侧解析表单编码的字节。
pub fn parse_form<'py>(py: Python<'py>, bytes: &[u8]) -> PyResult<Bound<'py, PyDict>> {
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_bytes(bytes).map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("解析表单失败: {e}")))?;
    let out = PyDict::new(py);
    for (k, v) in pairs {
        if !out.contains(k.as_str())? {
            out.set_item(k, v)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod cookie_tests {
    use super::parse_cookies;

    #[test]
    fn parses_pairs_and_trims() {
        assert_eq!(parse_cookies("a=1; b=2"), vec![("a".into(), "1".into()), ("b".into(), "2".into())]);
        assert_eq!(parse_cookies("  s = \"x y\" "), vec![("s".into(), "x y".into())]);
        assert!(parse_cookies("novalue; =empty").is_empty());
        assert!(parse_cookies("").is_empty());
    }
}

#[cfg(test)]
mod query_tests {
    use super::{parse_query, parse_query_list};

    #[test]
    fn scalar_keeps_last_value_and_list_keeps_all_in_order() {
        let q = "tags=a&page=1&tags=b";
        let scalar = parse_query(q);
        assert_eq!(scalar.get("tags").map(String::as_str), Some("b"));
        assert_eq!(scalar.get("page").map(String::as_str), Some("1"));
        assert_eq!(
            parse_query_list(q),
            vec![("tags".to_string(), vec!["a".to_string(), "b".to_string()]), ("page".to_string(), vec!["1".to_string()])]
        );
    }

    #[test]
    fn empty_and_bare_keys() {
        assert!(parse_query_list("").is_empty());
        assert_eq!(parse_query_list("flag"), vec![("flag".to_string(), vec![String::new()])]);
    }
}
