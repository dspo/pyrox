//! 暴露给 Python 的 `Request` 代理对象。
//!
//! 持有 Rust 原生的请求数据，仅在 Python 访问某个属性时才转换为 Python 对象。
//! HTTP 报文的解析全部在 Rust 侧完成，handler 拿到的已经是结构化的数据。

use std::collections::HashMap;

use base64::Engine as _;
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
    /// 读取请求体时连接已断开（客户端在请求体传完之前关闭）。供 ``Request.is_disconnected()`` 读取。
    disconnected: std::sync::atomic::AtomicBool,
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
        let bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
            Ok(b) => b.to_vec(),
            // 读到一半失败几乎总是客户端断开：记下状态，让 is_disconnected() 能报告。
            Err(e) => {
                self.disconnected.store(true, std::sync::atomic::Ordering::Release);
                return Err(format!("读取请求体失败: {e}"));
            }
        };
        let _ = self.bytes.set(bytes.clone());
        Ok(bytes)
    }

    /// 客户端是否在请求体传完之前断开。请求体正常读完之后连接状态不再可观测，此时为 False。
    fn is_disconnected(&self) -> bool {
        self.disconnected.load(std::sync::atomic::Ordering::Acquire)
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
    /// 解析 multipart/form-data：返回 ``(fields, files)``。
    ///
    /// 流式解析：请求体的每一帧直接喂给 multer，文件部分逐块写入 :class:`UploadFile`（内存超过阈值后落盘），
    /// 整个过程不把请求体完整放进内存，因此不受 ``bytes()`` / ``json()`` 的 16 MiB 上限约束。
    /// 上限由 multer 的 ``Constraints`` 控制：整个请求 ``PYROX_UPLOAD_MAX_TOTAL``（默认 1 GiB）、
    /// 单个部分 ``PYROX_UPLOAD_MAX_FILE``（默认 256 MiB）；文件与字段的数量各不超过 1000。
    /// 超限抛 ``HTTPException(413)``。
    ///
    /// ``fields`` 是文本字段的字典；``files`` 是 ``{name: [UploadFile, ...]}``，同名的多个文件都在列表中。
    fn multipart<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = self.inner.clone();
        let content_type = self.content_type.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let boundary = multer::parse_boundary(content_type.as_deref().unwrap_or(""))
                .map_err(|_| pyo3::exceptions::PyValueError::new_err("请求体不是 multipart/form-data，缺少 boundary"))?;
            // 从 pending 取出未消费的 Body，逐帧喂给 multer；不经过 BodyInner::read 的全量缓冲。
            use futures_util::StreamExt;
            let stream = {
                let mut pending = inner.pending.lock().await;
                match pending.take() {
                    Some(body) => BodyFrameStream { inner: inner.clone(), body: Some(body) }.map(|r| r.map_err(std::io::Error::other)).boxed(),
                    None => {
                        // 已被 bytes()/json() 读过：用缓存的字节（受 16 MiB 上限约束的旧路径）。
                        let cached = inner.bytes.get().cloned().unwrap_or_default();
                        futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes::Bytes::from(cached)) }).boxed()
                    }
                }
            };
            let limits = upload_limits();
            let constraints = multer::Constraints::new().size_limit(
                multer::SizeLimit::new().whole_stream(limits.total).per_field(limits.per_part),
            );
            let mut parser = multer::Multipart::with_constraints(stream, boundary, constraints);
            let mut fields: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            let mut files: Vec<(String, Vec<UploadFile>)> = Vec::new();
            let mut n_fields = 0usize;
            while let Some(mut part) = parser.next_field().await.map_err(upload_error)? {
                let name = part.name().unwrap_or("").to_string();
                if name.is_empty() {
                    continue;
                }
                let file_name = part.file_name().map(str::to_string);
                let part_type = part.content_type().map(|s| s.to_string());
                if file_name.is_some() {
                    if files.iter().map(|(_, v)| v.len()).sum::<usize>() >= limits.max_files {
                        return Err(upload_too_large("too many files"));
                    }
                    // 逐块写入：内存里累积到阈值后落盘，之后继续追加到临时文件。
                    let mut upload = UploadFile::empty(file_name.unwrap_or_default(), part_type);
                    upload.spill_threshold = limits.memory;
                    while let Some(chunk) = part.chunk().await.map_err(upload_error)? {
                        upload.append_chunk(&chunk).map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(format!("保存上传内容失败: {e}")))?;
                    }
                    match files.iter_mut().find(|(k, _)| *k == name) {
                        Some((_, v)) => v.push(upload),
                        None => files.push((name, vec![upload])),
                    }
                } else {
                    n_fields += 1;
                    if n_fields > limits.max_fields {
                        return Err(upload_too_large("too many fields"));
                    }
                    let data = part.bytes().await.map_err(upload_error)?;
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
                for (k, list) in files {
                    let py_list = PyList::empty(py);
                    for f in list {
                        py_list.append(Py::new(py, f)?)?;
                    }
                    files_dict.set_item(k, py_list)?;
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

/// multipart/form-data 中的一个文件部分，与 FastAPI 的 ``UploadFile`` 对应。
///
/// 内容是 spooled 的：小于阈值（默认 1 MiB，``PYROX_UPLOAD_MAX_MEMORY``）时放在内存，超过则写入临时文件，
/// 随对象释放自动删除。上传过程中逐块写入，内存占用恒定。``await read()``、``await write()``、``seek()``
/// 的语义与文件对象一致；``path()`` 给出临时文件路径，便于直接交给需要文件名的 SDK。
#[pyclass]
pub struct UploadFile {
    filename: String,
    content_type: Option<String>,
    size: std::sync::atomic::AtomicU64,
    /// 内容与当前读写位置放在同一把锁下。
    inner: std::sync::Mutex<UploadInner>,
    /// 超过这个字节数后落盘。
    spill_threshold: usize,
}

struct UploadInner {
    store: Spooled,
    pos: u64,
}

/// 内存或临时文件中的内容。
enum Spooled {
    Mem(Vec<u8>),
    File(tempfile::NamedTempFile),
}

impl Spooled {
    fn spill(&mut self) -> std::io::Result<()> {
        if let Spooled::Mem(data) = self {
            let mut f = tempfile::NamedTempFile::new()?;
            std::io::Write::write_all(&mut f, data)?;
            *self = Spooled::File(f);
        }
        Ok(())
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Spooled::Mem(data) => {
                let start = (pos as usize).min(data.len());
                let n = buf.len().min(data.len() - start);
                buf[..n].copy_from_slice(&data[start..start + n]);
                Ok(n)
            }
            Spooled::File(f) => {
                use std::io::{Read, Seek, SeekFrom};
                f.seek(SeekFrom::Start(pos))?;
                f.read(buf)
            }
        }
    }

    fn write_at(&mut self, pos: u64, data: &[u8]) -> std::io::Result<u64> {
        match self {
            Spooled::Mem(vec) => {
                let start = pos as usize;
                if start + data.len() > vec.len() {
                    vec.resize(start + data.len(), 0);
                }
                vec[start..start + data.len()].copy_from_slice(data);
                Ok(pos + data.len() as u64)
            }
            Spooled::File(f) => {
                use std::io::{Seek, SeekFrom, Write};
                f.seek(SeekFrom::Start(pos))?;
                f.write_all(data)?;
                Ok(pos + data.len() as u64)
            }
        }
    }
}

/// 上传的限制，环境变量可覆盖。
struct UploadLimits {
    /// 单个文件在内存中的上限，超过后落盘。
    memory: usize,
    /// 整个 multipart 请求的上限。
    total: u64,
    /// 单个部分（文件或字段）的上限。
    per_part: u64,
    max_files: usize,
    max_fields: usize,
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn upload_limits() -> UploadLimits {
    UploadLimits {
        memory: env_or("PYROX_UPLOAD_MAX_MEMORY", 1024 * 1024) as usize,
        total: env_or("PYROX_UPLOAD_MAX_TOTAL", 1024 * 1024 * 1024),
        per_part: env_or("PYROX_UPLOAD_MAX_FILE", 256 * 1024 * 1024),
        max_files: env_or("PYROX_UPLOAD_MAX_FILES", 1000) as usize,
        max_fields: env_or("PYROX_UPLOAD_MAX_FIELDS", 1000) as usize,
    }
}

/// 上传超过限制：构造 Python 侧的 ``HTTPException(413)``，由 ``error_response`` 转为响应。
fn upload_too_large(what: &str) -> PyErr {
    Python::attach(|py| -> PyResult<PyErr> {
        let detail = pyo3::types::PyDict::new(py);
        detail.set_item("error", "payload_too_large")?;
        detail.set_item("detail", format!("上传内容超过限制: {what}"))?;
        let exc = py.import("pyrox._signature")?.getattr("HTTPException")?;
        let instance = exc.call1((413, detail))?;
        Ok(PyErr::from_value(instance))
    })
    .unwrap_or_else(|e| e)
}

/// multer 的错误映射：超限转为 ``HTTPException(413)``，其他原样抛出。
fn upload_error(e: multer::Error) -> PyErr {
    match e {
        multer::Error::FieldSizeExceeded { .. } | multer::Error::StreamSizeExceeded { .. } => upload_too_large("size"),
        other => pyo3::exceptions::PyRuntimeError::new_err(other.to_string()),
    }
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
        self.size.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 读取最多 ``size`` 字节（``-1`` 读到末尾），返回 bytes。``await file.read()``。
    #[pyo3(signature = (size = -1))]
    fn read<'py>(&self, py: Python<'py>, size: i64) -> PyResult<Bound<'py, PyAny>> {
        let value = self.read_sync(size).map_err(pyo3::exceptions::PyIOError::new_err)?;
        Ok(resolved_future(py, pyo3::types::PyBytes::new(py, &value).into_any())?)
    }

    /// 读取到 ``buffer``（bytearray / memoryview），返回读取的字节数。``await file.readinto(buf)``。
    fn readinto<'py>(&self, py: Python<'py>, buffer: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        // 目标是 bytearray / memoryview：先读出来再拷贝进去（read 返回 Vec，拷贝一次）。
        let cap: usize = buffer.len()?.saturating_sub(0).max(0);
        let data = self.read_sync(cap as i64).map_err(pyo3::exceptions::PyIOError::new_err)?;
        let n = data.len();
        if n > 0 {
            let src = pyo3::types::PyBytes::new(py, &data);
            buffer.call_method1("__setitem__", (pyo3::types::PySlice::new(py, 0, n as isize, 1), src))?;
        }
        Ok(resolved_future(py, pyo3::types::PyInt::new(py, n).into_any())?)
    }

    /// 读取全部内容（从当前位置到末尾），同步的便捷方法。
    pub fn read_all(&self) -> Vec<u8> {
        self.read_sync(-1).unwrap_or_default()
    }

    /// 写入数据，返回写入后的位置。``await file.write(b"...")``。
    fn write<'py>(&self, py: Python<'py>, data: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let n = self.write_sync(&data).map_err(pyo3::exceptions::PyIOError::new_err)?;
        Ok(resolved_future(py, pyo3::types::PyInt::new(py, n).into_any())?)
    }

    /// 移动读写位置：``whence=0`` 开头、``1`` 当前、``2`` 末尾，返回新位置。
    #[pyo3(signature = (offset, whence = 0))]
    fn seek(&self, offset: i64, whence: i64) -> PyResult<u64> {
        let mut inner = self.inner.lock().map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("UploadFile 锁中毒"))?;
        let base = match whence {
            0 => 0,
            1 => inner.pos as i64,
            2 => self.size() as i64,
            _ => return Err(pyo3::exceptions::PyValueError::new_err("whence 必须是 0、1 或 2")),
        };
        let new = base + offset;
        if new < 0 {
            return Err(pyo3::exceptions::PyValueError::new_err("negative seek position"));
        }
        inner.pos = new as u64;
        Ok(inner.pos)
    }

    /// 临时文件的路径。内容还在内存时先落盘再返回，因此总是可用；便于直接交给需要文件名的 SDK。
    pub fn path(&self) -> PyResult<String> {
        let mut inner = self.inner.lock().map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("UploadFile 锁中毒"))?;
        inner.store.spill().map_err(pyo3::exceptions::PyIOError::new_err)?;
        match &inner.store {
            Spooled::File(f) => Ok(f.path().to_string_lossy().into_owned()),
            Spooled::Mem(_) => unreachable!("spill 之后一定是 File"),
        }
    }
}

impl UploadFile {
    /// 空的 UploadFile，后续用 ``append_chunk`` 逐块填充。
    fn empty(filename: String, content_type: Option<String>) -> Self {
        UploadFile {
            filename,
            content_type,
            size: std::sync::atomic::AtomicU64::new(0),
            inner: std::sync::Mutex::new(UploadInner { store: Spooled::Mem(Vec::new()), pos: 0 }),
            spill_threshold: upload_limits().memory,
        }
    }

    /// 追加一块内容；超过阈值时落盘。
    fn append_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        let mut inner = self.inner.lock().map_err(|_| std::io::Error::other("UploadFile 锁中毒"))?;
        let len = inner.store.len();
        inner.store.write_at(len, chunk)?;
        if len + chunk.len() as u64 > self.spill_threshold as u64 {
            inner.store.spill()?;
        }
        self.size.store(len + chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn read_sync(&self, size: i64) -> std::io::Result<Vec<u8>> {
        let mut inner = self.inner.lock().map_err(|_| std::io::Error::other("UploadFile 锁中毒"))?;
        let remaining = self.size().saturating_sub(inner.pos);
        let n = if size < 0 { remaining as usize } else { (size as usize).min(remaining as usize) };
        let mut buf = vec![0u8; n];
        let pos = inner.pos;
        let read = inner.store.read_at(pos, &mut buf)?;
        buf.truncate(read);
        inner.pos += read as u64;
        Ok(buf)
    }

    fn read_sync_into(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut inner = self.inner.lock().map_err(|_| std::io::Error::other("UploadFile 锁中毒"))?;
        let pos = inner.pos;
        let read = inner.store.read_at(pos, buf)?;
        inner.pos += read as u64;
        Ok(read)
    }

    fn write_sync(&self, data: &[u8]) -> std::io::Result<u64> {
        let mut inner = self.inner.lock().map_err(|_| std::io::Error::other("UploadFile 锁中毒"))?;
        let pos = inner.pos;
        let new_pos = inner.store.write_at(pos, data)?;
        inner.pos = new_pos;
        if new_pos > self.size() {
            self.size.store(new_pos, std::sync::atomic::Ordering::Relaxed);
        }
        if self.size() > self.spill_threshold as u64 {
            inner.store.spill()?;
        }
        Ok(new_pos)
    }
}

impl Spooled {
    fn len(&self) -> u64 {
        match self {
            Spooled::Mem(v) => v.len() as u64,
            Spooled::File(f) => f.as_file().metadata().map(|m| m.len()).unwrap_or(0),
        }
    }
}

/// 已完成的 asyncio Future：handler 在事件循环线程上 await 它，接口与 FastAPI 一致。
fn resolved_future<'py>(py: Python<'py>, value: Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let fut = py.import("asyncio")?.call_method0("get_running_loop")?.call_method0("create_future")?;
    fut.call_method1("set_result", (value,))?;
    Ok(fut)
}

/// 请求体的帧流：逐帧产出数据帧，供 multer 直接消费，不把整个请求体放进内存。
struct BodyFrameStream {
    inner: std::sync::Arc<BodyInner>,
    body: Option<axum::body::Body>,
}

impl futures_util::Stream for BodyFrameStream {
    type Item = Result<bytes::Bytes, String>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let this = &mut *self;
        let Some(body) = this.body.as_mut() else { return std::task::Poll::Ready(None) };
        match <axum::body::Body as http_body::Body>::poll_frame(std::pin::Pin::new(body), cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                std::task::Poll::Ready(Some(Ok(frame.into_data().unwrap_or_default())))
            }
            std::task::Poll::Ready(Some(Err(e))) => {
                this.inner.disconnected.store(true, std::sync::atomic::Ordering::Release);
                std::task::Poll::Ready(Some(Err(e.to_string())))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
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
                            Some(Err(e)) => {
                                inner.disconnected.store(true, std::sync::atomic::Ordering::Release);
                                return Err(pyo3::exceptions::PyRuntimeError::new_err(e.to_string()));
                            }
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
    /// 与 ``body`` 共享的请求体状态，``is_disconnected()`` 据此读取断开标志，不经过 Python。
    body_inner: std::sync::Arc<BodyInner>,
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
        let body_inner = std::sync::Arc::new(BodyInner { pending: Mutex::new(Some(body)), bytes: std::sync::OnceLock::new(), disconnected: std::sync::atomic::AtomicBool::new(false) });
        let body = Py::new(py, Body { inner: body_inner.clone(), content_type })?;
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
            body_inner,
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

    /// ``Authorization: Basic`` 的解析结果：``(username, password)`` 元组；没有 `Authorization`、
    /// 不是 Basic、base64 非法或解码结果不是 ASCII / 不含冒号时为 None。与 Starlette 的
    /// ``Request.auth``（``HTTPBasicCredentials``）一致。Bearer 等其他方案返回 None，业务身份用
    /// ``auth_subject()``。
    #[getter]
    pub fn auth(&self) -> Option<(String, String)> {
        let raw = self.headers.get(hyper::http::header::AUTHORIZATION)?.to_str().ok()?;
        parse_basic_auth(raw)
    }

    /// 客户端是否已经断开连接（与 Starlette 的 ``Request.is_disconnected`` 同名，同步方法）。
    ///
    /// 基于请求体流的状态：客户端在请求体**尚未传完**时断开，读取请求体会失败，此后返回 True。
    /// 请求体已经读完（例如 ``await req.body.json()``）之后连接状态不再可观测，一直返回 False。
    pub fn is_disconnected(&self) -> bool {
        self.body_inner.is_disconnected()
    }
}

/// 解析 ``Authorization: Basic base64(username:password)``；不合法时返回 None。
fn parse_basic_auth(raw: &str) -> Option<(String, String)> {
    let (scheme, encoded) = raw.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
    if !decoded.is_ascii() {
        return None;
    }
    let text = String::from_utf8(decoded).ok()?;
    let (username, password) = text.split_once(':')?;
    Some((username.to_string(), password.to_string()))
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

/// 客户端在请求体传完之前断开：读取失败后 ``is_disconnected()`` 为 True；正常读完之后为 False。
#[cfg(test)]
mod disconnect_tests {
    use super::BodyInner;
    use std::sync::atomic::AtomicBool;

    fn inner(body: axum::body::Body) -> BodyInner {
        BodyInner { pending: tokio::sync::Mutex::new(Some(body)), bytes: std::sync::OnceLock::new(), disconnected: AtomicBool::new(false) }
    }

    /// 一个立刻报错的请求体流，模拟连接被客户端关闭。
    fn broken_body() -> axum::body::Body {
        axum::body::Body::from_stream(futures_util::stream::poll_fn(|_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
            std::task::Poll::Ready(Some(Err(std::io::Error::other("connection reset"))))
        }))
    }

    #[tokio::test]
    async fn read_failure_marks_disconnected() {
        let inner = inner(broken_body());
        assert!(!inner.is_disconnected());
        assert!(inner.read().await.is_err());
        assert!(inner.is_disconnected());
    }

    #[tokio::test]
    async fn successful_read_keeps_connected() {
        let inner = inner(axum::body::Body::from("hello"));
        assert_eq!(inner.read().await.unwrap(), b"hello");
        assert!(!inner.is_disconnected());
        // 重复读取返回缓存的字节，不会因为请求体已消费而误报断开。
        assert_eq!(inner.read().await.unwrap(), b"hello");
        assert!(!inner.is_disconnected());
    }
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
mod auth_tests {
    use super::parse_basic_auth;
    use base64::Engine as _;

    #[test]
    fn parses_basic_credentials() {
        assert_eq!(parse_basic_auth("Basic dXNlcjpwYXNz"), Some(("user".to_string(), "pass".to_string())));
        assert_eq!(parse_basic_auth("basic dXNlcjpwYXNz"), Some(("user".to_string(), "pass".to_string())));
        // 密码里可以有冒号，只按第一个冒号切分。
        let encoded = base64::engine::general_purpose::STANDARD.encode("user:pa:ss");
        assert_eq!(parse_basic_auth(&format!("Basic {encoded}")), Some(("user".to_string(), "pa:ss".to_string())));
    }

    #[test]
    fn rejects_non_basic_or_malformed() {
        assert_eq!(parse_basic_auth("Bearer token"), None);
        assert_eq!(parse_basic_auth("Basic !!!"), None);
        assert_eq!(parse_basic_auth("Basic"), None);
        let no_colon = base64::engine::general_purpose::STANDARD.encode("username");
        assert_eq!(parse_basic_auth(&format!("Basic {no_colon}")), None);
        let non_ascii = base64::engine::general_purpose::STANDARD.encode([0xff_u8, b':', b'x']);
        assert_eq!(parse_basic_auth(&format!("Basic {non_ascii}")), None);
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
