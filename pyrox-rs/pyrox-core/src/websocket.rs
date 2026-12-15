//! 暴露给 Python 的 `WebSocket` 对象：`@app.websocket("/ws")` 的 handler 收到的 ``socket``。
//!
//! 连接由 Axum 的 `WebSocketUpgrade` 升级得到，拆成发送端与接收端两半，各自包在
//! `Arc<tokio::sync::Mutex>` 中；Python 侧的每个 ``send_*`` / ``receive_*`` 都是一个 awaitable，
//! 在 tokio 运行时上执行（与引擎共用一个运行时）。帧的编解码全部在 Rust 侧完成。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::ws::{CloseFrame, Message};
use axum::extract::ws::WebSocket as AxumWebSocket;
use futures_util::{SinkExt, StreamExt};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use tokio::sync::Mutex;

type Sender = futures_util::stream::SplitSink<AxumWebSocket, Message>;
type Receiver = futures_util::stream::SplitStream<AxumWebSocket>;

/// Python 侧的 ``WebSocket``。`close` 之后发送端被关闭，后续 ``send_*`` 抛 ``RuntimeError``。
#[pyclass]
pub struct WebSocket {
    sender: Arc<Mutex<Option<Sender>>>,
    receiver: Arc<Mutex<Option<Receiver>>>,
    /// 是否已经发送过 Close 帧；重复 ``close()`` 不再发送。
    closed: Arc<AtomicBool>,
    /// handler 是否调用过 ``accept()``。pyrox 的握手在 handler 运行前已由引擎完成（``accept()`` 是
    /// 兼容用的 no-op），但这个标记用于决定 ``WebSocketException`` 的关闭码：accept 之前抛出按
    /// ``1002``（协议错误）关闭，accept 之后按异常给出的 ``code`` / ``reason`` 关闭。
    accepted: Arc<AtomicBool>,
}

impl WebSocket {
    /// 由升级后的连接构造。调用方随后用 [`Self::into_py`] 取得 Python 对象交给 handler。
    pub fn new(socket: AxumWebSocket) -> Self {
        let (sender, receiver) = socket.split();
        WebSocket {
            sender: Arc::new(Mutex::new(Some(sender))),
            receiver: Arc::new(Mutex::new(Some(receiver))),
            closed: Arc::new(AtomicBool::new(false)),
            accepted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn into_py(self, py: Python<'_>) -> PyResult<Py<Self>> {
        Py::new(py, self)
    }

    /// 取得一个可在 Rust 侧直接关闭连接的句柄（与 Python 对象共享发送端与关闭标记）。
    pub fn closer(&self) -> WebSocketCloser {
        WebSocketCloser { sender: self.sender.clone(), closed: self.closed.clone() }
    }
}

/// 可在 Rust 侧直接关闭连接的句柄：引擎在 handler 返回或抛异常后用它发送 Close 帧，
/// 不需要经过 Python 事件循环（``future_into_py`` 在 Tokio 工作线程上没有 running loop）。
#[derive(Clone)]
pub struct WebSocketCloser {
    sender: Arc<Mutex<Option<Sender>>>,
    closed: Arc<AtomicBool>,
}

impl WebSocketCloser {
    /// 发送 Close 帧并关闭连接；重复调用不做任何事情。
    pub async fn close(&self, code: u16, reason: &str) {
        let _ = close(self.sender.clone(), self.closed.clone(), code, reason).await;
    }
}

/// 构造 ``WebSocketDisconnect`` 异常：连接已关闭（对端发了 Close 帧、断开，或本端调用了 ``close()``）。
/// ``code`` 是对端 Close 帧中的状态码，没有时为 None。
fn disconnect_exc(py: Python<'_>, code: Option<u16>) -> PyErr {
    let cls = match py.import("pyrox._signature").and_then(|m| m.getattr("WebSocketDisconnect")) {
        Ok(cls) => cls,
        Err(e) => return e,
    };
    let instance = match code {
        Some(c) => cls.call1((c,)),
        None => cls.call0(),
    };
    match instance {
        Ok(exc) => PyErr::from_value(exc.into_any()),
        Err(e) => e,
    }
}

/// 从接收端读取下一帧：文本、二进制；Ping / Pong 跳过（tungstenite 自动回应）；Close 时抛
/// ``WebSocketDisconnect``。接收端已被取走（本端调用了 ``close()``）或流结束（对端断开）时同样抛出。
async fn next_message(receiver: Arc<Mutex<Option<Receiver>>>) -> Result<Message, PyErr> {
    let mut guard = receiver.lock().await;
    let stream = match guard.as_mut() {
        Some(s) => s,
        None => return Err(Python::attach(|py| disconnect_exc(py, None))),
    };
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(t))) => return Ok(Message::Text(t)),
            Some(Ok(Message::Binary(b))) => return Ok(Message::Binary(b)),
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(Message::Close(frame))) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                return Err(Python::attach(|py| disconnect_exc(py, code)));
            }
            Some(Err(_)) | None => return Err(Python::attach(|py| disconnect_exc(py, None))),
        }
    }
}

/// 发送一帧。发送端已被 ``close()`` 关闭时抛 ``RuntimeError``。
async fn send_message(sender: Arc<Mutex<Option<Sender>>>, message: Message) -> Result<(), PyErr> {
    let mut guard = sender.lock().await;
    let sink = match guard.as_mut() {
        Some(s) => s,
        None => return Err(pyo3::exceptions::PyRuntimeError::new_err("WebSocket 已经关闭")),
    };
    sink.send(message).await.map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(format!("发送 WebSocket 帧失败: {e}")))
}

/// 发送 Close 帧并关闭发送端。重复调用时不做任何事情。
async fn close(sender: Arc<Mutex<Option<Sender>>>, closed: Arc<AtomicBool>, code: u16, reason: &str) -> Result<(), PyErr> {
    if closed.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let mut guard = sender.lock().await;
    if let Some(sink) = guard.as_mut() {
        let frame = CloseFrame { code: code.into(), reason: reason.into() };
        // 对端可能已经关闭：忽略发送错误，本端仍然关闭。
        let _ = sink.send(Message::Close(Some(frame))).await;
        let _ = sink.close().await;
    }
    *guard = None;
    Ok(())
}

/// 把 Python 对象序列化为 JSON 字符串：``json.dumps``，与响应体序列化一致。
fn dumps(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<String> {
    let json = py.import("json")?;
    json.call_method1("dumps", (obj,))?.extract()
}

async fn unit() -> PyResult<Py<PyAny>> {
    Python::attach(|py| Ok(py.None()))
}

#[pymethods]
impl WebSocket {
    /// 与 FastAPI 的写法兼容：``await socket.accept()`` 不做任何事情。握手（101）在 handler 调用之前
    /// 已经由引擎完成；``subprotocol`` 参数被忽略。调用它会记住 accept 已发生（用于
    /// ``WebSocketException`` 的关闭码：accept 之前抛出按 1002 关闭，之后按异常给出的 code）。
    #[pyo3(signature = (subprotocol=None))]
    pub fn accept<'py>(&self, py: Python<'py>, subprotocol: Option<&str>) -> PyResult<Bound<'py, PyAny>> {
        let _ = subprotocol;
        self.accepted.store(true, Ordering::Release);
        pyrox_rt::future_into_py(py, unit())
    }

    /// handler 是否调用过 ``accept()``（供引擎处理 ``WebSocketException`` 时读取）。
    #[getter]
    pub fn accepted(&self) -> bool {
        self.accepted.load(Ordering::Acquire)
    }

    /// 接收一帧文本。连接关闭时抛 ``WebSocketDisconnect``。
    pub fn receive_text<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let receiver = self.receiver.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            match next_message(receiver).await? {
                Message::Text(t) => Python::attach(|py| Ok(PyString::new(py, &t).into_any().unbind())),
                Message::Binary(b) => Python::attach(|py| Ok(PyString::new(py, &String::from_utf8_lossy(&b)).into_any().unbind())),
                _ => unreachable!(),
            }
        })?
        .into_any())
    }

    /// 接收一帧二进制。连接关闭时抛 ``WebSocketDisconnect``。
    pub fn receive_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let receiver = self.receiver.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            match next_message(receiver).await? {
                Message::Binary(b) => Python::attach(|py| Ok(PyBytes::new(py, &b).into_any().unbind())),
                Message::Text(t) => Python::attach(|py| Ok(PyBytes::new(py, t.as_bytes()).into_any().unbind())),
                _ => unreachable!(),
            }
        })?
        .into_any())
    }

    /// 接收一帧并解析为 JSON。连接关闭时抛 ``WebSocketDisconnect``；不是合法 JSON 时抛 ``ValueError``。
    pub fn receive_json<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let receiver = self.receiver.clone();
        Ok(pyrox_rt::future_into_py(py, async move {
            let bytes = match next_message(receiver).await? {
                Message::Text(t) => t.as_bytes().to_vec(),
                Message::Binary(b) => b.to_vec(),
                _ => unreachable!(),
            };
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("WebSocket 消息不是合法的 JSON: {e}")))?;
            Python::attach(|py| Ok::<_, PyErr>(pyrox_rt::pyjson::json_to_py(py, &value)?.into_any().unbind()))
        })?
        .into_any())
    }

    /// 发送一帧文本。
    pub fn send_text<'py>(&self, py: Python<'py>, data: &str) -> PyResult<Bound<'py, PyAny>> {
        let sender = self.sender.clone();
        let msg = Message::Text(data.to_string().into());
        Ok(pyrox_rt::future_into_py(py, async move { send_message(sender, msg).await?; unit().await })?.into_any())
    }

    /// 发送一帧二进制；``bytes`` / ``bytearray`` / ``memoryview`` 都可以。
    pub fn send_bytes<'py>(&self, py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyAny>> {
        let sender = self.sender.clone();
        let msg = Message::Binary(data.to_vec().into());
        Ok(pyrox_rt::future_into_py(py, async move { send_message(sender, msg).await?; unit().await })?.into_any())
    }

    /// 把 ``data`` 序列化为 JSON（``json.dumps``）后作为文本帧发送。
    pub fn send_json<'py>(&self, py: Python<'py>, data: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let text = dumps(py, data)?;
        let sender = self.sender.clone();
        let msg = Message::Text(text.into());
        Ok(pyrox_rt::future_into_py(py, async move { send_message(sender, msg).await?; unit().await })?.into_any())
    }

    /// 发送 Close 帧（``code`` 默认 1000，正常关闭）并关闭连接。重复调用不做任何事情。
    #[pyo3(signature = (code=1000, reason=""))]
    pub fn close<'py>(&self, py: Python<'py>, code: u16, reason: &str) -> PyResult<Bound<'py, PyAny>> {
        let sender = self.sender.clone();
        let closed = self.closed.clone();
        let reason = reason.to_string();
        Ok(pyrox_rt::future_into_py(py, async move { close(sender, closed, code, &reason).await?; unit().await })?.into_any())
    }
}
