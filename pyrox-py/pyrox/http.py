"""HTTP 接口开发：路由、请求、响应、依赖、过滤器、链路追踪。

这是写 handler 时的入口，提供类似 FastAPI 的体验::

    from pyrox.http import get, Request, JSONResponse

    @get("/api/users/{user_id}")
    async def get_user(user_id: int, verbose: bool = False) -> dict:
        return {"user_id": user_id, "verbose": verbose}

参数按签名绑定：路径参数与查询参数按名字和类型自动转换，类型不符返回 400。
请求体用 Pydantic 模型声明，校验失败返回 422。需要请求头、请求体或客户端地址时用 ``Request``。
"""

from __future__ import annotations

import contextlib
import importlib
import logging
import os
import re
import time
import pathlib
from collections.abc import Iterator, Sequence
from dataclasses import dataclass
from typing import TYPE_CHECKING, Annotated, Any, Callable, Generic, Literal, TypeVar

from pydantic import BaseModel, ConfigDict, Field, PrivateAttr, field_validator, model_validator

from pyrox import status

from pyrox._signature import (
    Headers,
    HTTPError,
    HTTPException,
    Request,
    InvalidParameter,
    ConstraintViolation,
    MissingParameter,
    ParameterError,
    SignatureError,
    ValidationError,
    apply_exception_handlers,
    compile_handler,
    compile_response_model,
    error_response,
    ResponseValidationError,
    BackgroundTasks,
)
from pyrox._params import Body, Cookie, File, Form, Header, ParamMarker, Path, Query  # noqa: F401

try:
    # 运行期由引擎提供；纯类型检查环境下退回到只有声明的占位类。
    from pyrox_core import UploadFile  # type: ignore[import-not-found]
except ImportError:  # pragma: no cover

    class UploadFile:  # type: ignore[no-redef]
        """multipart/form-data 中的一个文件部分，与 FastAPI 的 ``UploadFile`` 对应。运行期由 Rust 引擎提供实例。

        内容是 spooled 的：小于 ``PYROX_UPLOAD_MAX_MEMORY``（默认 1 MiB）放在内存，超过则写入临时文件，
        随对象释放自动删除。``await read()``、``await write()``、``seek()`` 的语义与文件对象一致。
        """

        filename: str
        content_type: str | None
        size: int

        async def read(self, size: int = -1) -> bytes: ...
        async def readinto(self, buffer: bytearray | memoryview) -> int: ...
        async def write(self, data: bytes) -> int: ...
        def seek(self, offset: int, whence: int = 0) -> int: ...
        def path(self) -> str: ...


from pyrox._signature import WebSocketDisconnect, WebSocketException  # noqa: E402


class WebSocket:
    """``@app.websocket("/ws")`` 的 handler 收到的 socket，与 FastAPI / Starlette 的 ``WebSocket`` 同名。

    .. code-block:: python

        @app.websocket("/ws")
        async def ws(socket: WebSocket):
            while True:
                data = await socket.receive_text()
                await socket.send_text(f"echo: {data}")

    这个类**只用于类型注解**，运行期引擎传入的是 Rust 实现的对象（``pyrox_core`` 的 ``WebSocket``）。
    ``accept()`` 只为与 FastAPI 的写法兼容：握手在 handler 调用之前已经由引擎完成（101），调用它不做任何事情。
    ``receive_*()`` 在对端关闭连接时抛 :class:`WebSocketDisconnect`；handler 返回时引擎自动发送 Close 帧。
    主动关闭连接抛 :class:`WebSocketException`：``accept()`` 之后抛出时以给定 code/reason 发送 Close 帧；
    pyrox 的握手在 handler 运行前已由引擎完成，``accept()`` 之前抛出时以 1002（协议错误）关闭。
    """

    async def accept(self, subprotocol: str | None = None) -> None:
        """不做任何事情：握手已由引擎完成。保留这个方法是为了与 FastAPI 的写法兼容。"""

    async def receive_text(self) -> str:
        """接收一帧文本；连接关闭时抛 ``WebSocketDisconnect``。"""
        ...

    async def receive_bytes(self) -> bytes:
        """接收一帧二进制；连接关闭时抛 ``WebSocketDisconnect``。"""
        ...

    async def receive_json(self) -> Any:
        """接收一帧并解析为 JSON；不是合法 JSON 时抛 ``ValueError``。"""
        ...

    async def send_text(self, data: str) -> None:
        """发送一帧文本。"""
        ...

    async def send_bytes(self, data: bytes) -> None:
        """发送一帧二进制。"""
        ...

    async def send_json(self, data: Any) -> None:
        """把 ``data`` 序列化为 JSON 后作为文本帧发送。"""
        ...

    async def close(self, code: int = 1000, reason: str = "") -> None:
        """发送 Close 帧（默认 1000，正常关闭）并关闭连接；重复调用不做任何事情。"""
        ...


from pyrox._depends import Depends, DependsMarker, T, T_co, depends, state, header, auth_subject, client_ip, trace_id  # noqa: F401

if TYPE_CHECKING:
    from collections.abc import AsyncIterator

__all__ = [
    "CompressionLayer", "CorsLayer", "HTTPSRedirectLayer", "TrustedHostLayer",
    # 请求与响应
    "Request", "Headers", "Response", "JSONResponse", "RedirectResponse", "HTMLResponse", "PlainTextResponse", "StreamingResponse", "FileResponse",
    # 路由
    "get", "post", "put", "patch", "delete", "route",
    "ROUTE_ATTR",  # 装饰器挂元数据的属性名；gateway.collect_routes 据此读取
    # 过滤器与依赖
    "Filter",
    # 应用与路由
    "App", "Router", "collect_routes", "Route", "Service", "Upstream", "Node", "WeightedTarget", "GatewayConfig",
    "StaticFiles", "WebSocket", "WebSocketDisconnect", "WebSocketException", "status",
    # 依赖
    # 参数标记与依赖：与 FastAPI 同名同形
    "Query", "Path", "Header", "Cookie", "Body", "Form", "File", "UploadFile", "Depends",
    "depends", "state", "header", "auth_subject", "client_ip", "trace_id", "DependsMarker",
    "HTTPException", "ConstraintViolation", "ResponseValidationError", "BackgroundTasks",
    # 链路追踪
    "span", "start_span", "current_trace_id", "current_span_id", "current_traceparent",
    # 错误
    "HTTPError", "ParameterError", "ValidationError", "InvalidParameter", "MissingParameter", "SignatureError",
    # 引擎契约的重导出，便于从一处访问
    "compile_handler", "apply_exception_handlers", "error_response",
]




import datetime
import json as _json
from typing import Any, Mapping

from pydantic import BaseModel, Field, PrivateAttr


class Response(BaseModel):
    """handler 的自定义响应：状态码、响应头与响应体。

    引擎按类名识别这个类型；``body`` 是字符串时原样发送，``json_body`` 不为 ``None`` 时
    序列化为 JSON 并自动设置 ``Content-Type``。用 :meth:`set_cookie` / :meth:`delete_cookie`
    设置 Cookie：同名键可以多次设置，``to_http()`` 输出时不会互相覆盖。
    """

    status_code: int = Field(default=200, ge=100, le=599)
    headers: dict[str, str] = Field(default_factory=dict)
    body: str | bytes | None = None
    json_body: Any = None
    media_type: str | None = None
    # set_cookie 追加的第 2 个及之后的 Set-Cookie 值。headers 是 dict，存不了重复键：第 1 个值
    # 放在 headers 里（保持 ``res.headers["Set-Cookie"]`` 可读），其余放这里，to_http() 时一并输出。
    _extra_cookies: list[str] = PrivateAttr(default_factory=list)

    _SAMESITE_VALUES = ("lax", "strict", "none")

    def set_cookie(
        self,
        key: str,
        value: str = "",
        max_age: int | None = None,
        expires: int | datetime.datetime | None = None,
        path: str = "/",
        domain: str | None = None,
        secure: bool = False,
        httponly: bool = False,
        samesite: Literal["lax", "strict", "none"] = "lax",
    ) -> None:
        """设置一个响应 Cookie，签名与 Starlette / FastAPI 的 ``Response.set_cookie`` 一致。

        ``max_age`` 是存活秒数（``Max-Age``），``expires`` 是纪元秒数或 ``datetime``（``Expires``，
        按 GMT 格式化）。``samesite`` 只能是 ``"lax"`` / ``"strict"`` / ``"none"``，其他值抛 ``ValueError``。
        同一个 ``Response`` 上多次调用会追加多条 ``Set-Cookie``，不会互相覆盖。
        """
        if samesite is not None and samesite.lower() not in self._SAMESITE_VALUES:
            raise ValueError("samesite must be either 'lax', 'strict', or 'none'")
        cookie: list[str] = [f"{key}={_quote_cookie(value)}"]
        if max_age is not None:
            cookie.append(f"Max-Age={max_age}")
        if expires is not None:
            cookie.append(f"Expires={_format_cookie_expires(expires)}")
        if path is not None:
            cookie.append(f"Path={path}")
        if domain is not None:
            cookie.append(f"Domain={domain}")
        if secure:
            cookie.append("Secure")
        if httponly:
            cookie.append("HttpOnly")
        if samesite is not None:
            cookie.append(f"SameSite={samesite.lower()}")
        self._append_set_cookie("; ".join(cookie))

    def delete_cookie(
        self,
        key: str,
        path: str = "/",
        domain: str | None = None,
        secure: bool = False,
        httponly: bool = False,
        samesite: Literal["lax", "strict", "none"] = "lax",
    ) -> None:
        """让浏览器删除一个 Cookie：值为空、``Max-Age=0`` 且 ``Expires`` 为纪元起点。"""
        self.set_cookie(key, value="", max_age=0, expires=0, path=path, domain=domain, secure=secure, httponly=httponly, samesite=samesite)

    def _append_set_cookie(self, value: str) -> None:
        """追加一条 Set-Cookie：第 1 条进 headers，之后的进 _extra_cookies。"""
        if "Set-Cookie" in self.headers:
            self._extra_cookies.append(value)
        else:
            self.headers["Set-Cookie"] = value

    def to_http(self) -> tuple[int, dict[str, str] | list[tuple[str, str]], bytes]:
        """转换为引擎可读取的 ``(status_code, headers, body_bytes)``。

        ``headers`` 一般是 ``dict[str, str]``；用 :meth:`set_cookie` 设置了多个 Cookie 时是
        ``list[tuple[str, str]]``，以保留重复的 ``Set-Cookie`` 键（引擎两种形式都接受）。
        """
        headers = dict(self.headers)
        if self.json_body is not None:
            payload = _json.dumps(self.json_body, ensure_ascii=False).encode("utf-8")
            # json_body 的默认 Content-Type：显式给出 media_type 时用它（JSONResponse 为 application/json），
            # 否则沿用 application/json; charset=utf-8。headers 里已有的 Content-Type 优先。
            headers.setdefault("Content-Type", self.media_type or "application/json; charset=utf-8")
        elif isinstance(self.body, bytes):
            payload = self.body
        else:
            payload = (self.body or "").encode("utf-8")
        if self.media_type and "Content-Type" not in headers:
            headers["Content-Type"] = self.media_type
        if not self._extra_cookies:
            return self.status_code, headers, payload
        # 有多条 Set-Cookie：headers 里的其他头在前，全部 Set-Cookie 按设置顺序在后。
        cookies = [headers.pop("Set-Cookie"), *self._extra_cookies]
        return self.status_code, [*headers.items(), *(("Set-Cookie", c) for c in cookies)], payload


def _quote_cookie(value: str) -> str:
    """Cookie 值按 RFC 6265 §4.1.1 输出：含有 cookie-value 不允许的字符或空白时加双引号，内部的
    ``"`` 与 ``\\`` 转义；其他值原样输出（``session=abc`` 而不是 ``session="abc"``）。"""
    if value and all(c.isalnum() or c in "!#$%&'*+-.^_`|~" for c in value):
        return value
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def _format_cookie_expires(expires: int | datetime.datetime) -> str:
    """``Expires`` 属性的值：``datetime`` 或纪元秒数都转为 ``Wdy, DD Mon YYYY HH:MM:SS GMT``。

    naive ``datetime`` 按 UTC 处理（Starlette 用 ``timezone.make_aware``，国内环境默认时区会让同一个
    naive 值得到不同的结果；Cookie 的 Expires 只有 GMT 一种表示，按 UTC 更不会出错）。
    """
    if isinstance(expires, datetime.datetime):
        dt = expires.replace(tzinfo=datetime.timezone.utc) if expires.tzinfo is None else expires.astimezone(datetime.timezone.utc)
    else:
        dt = datetime.datetime.fromtimestamp(expires, tz=datetime.timezone.utc)
    return dt.strftime("%a, %d %b %Y %H:%M:%S GMT")


def JSONResponse(data: Any, status_code: int = 200, headers: Mapping[str, str] | None = None, media_type: str | None = "application/json") -> Response:
    """返回 JSON 响应的快捷方式。

    ``media_type`` 默认 ``application/json``（不带 charset，与 FastAPI 一致）；``application/problem+json``
    这类厂商类型直接传入即可。``headers`` 里显式给出的 ``Content-Type`` 优先。
    """
    return Response(status_code=status_code, headers=dict(headers or {}), json_body=data, media_type=media_type)


def RedirectResponse(location: str, status_code: int = 302) -> Response:
    """返回重定向响应的快捷方式。"""
    return Response(status_code=status_code, headers={"Location": location}, body="")


def HTMLResponse(html: str, status_code: int = 200, headers: Mapping[str, str] | None = None) -> Response:
    """返回 HTML 响应的快捷方式，``Content-Type: text/html; charset=utf-8``。"""
    return Response(status_code=status_code, headers=dict(headers or {}), body=html, media_type="text/html; charset=utf-8")


def PlainTextResponse(text: str, status_code: int = 200, headers: Mapping[str, str] | None = None) -> Response:
    """返回纯文本响应的快捷方式，``Content-Type: text/plain; charset=utf-8``。"""
    return Response(status_code=status_code, headers=dict(headers or {}), body=text, media_type="text/plain; charset=utf-8")


def _chunk_bytes(chunk: Any) -> bytes:
    if isinstance(chunk, bytes):
        return chunk
    if isinstance(chunk, str):
        return chunk.encode("utf-8")
    if isinstance(chunk, (bytearray, memoryview)):
        return bytes(chunk)
    raise TypeError(f"StreamingResponse 的迭代器必须产出 bytes 或 str，得到 {type(chunk).__name__}")


class StreamingResponse(Response):
    """流式响应：``content`` 是同步或异步迭代器，逐块产出 ``bytes`` / ``str`` / ``memoryview``。

    引擎不等待内容读完：响应头先发出，之后每从迭代器拉到一块就立即发送（``Transfer-Encoding: chunked``）。
    内存占用是一块的大小，适用于 ``text/event-stream``、大文件、导出。迭代器耗尽或连接断开时，
    引擎调用 ``aclose()`` / ``close()``，生成器的 ``finally`` 会执行。``media_type`` 缺省时不设置
    ``Content-Type``，与 FastAPI 一致。
    """

    streaming: Literal[True] = True
    # 原始迭代器，不参与序列化。
    _iterator: Any = PrivateAttr(default=None)

    def __init__(self, content: Any, status_code: int = 200, headers: Mapping[str, str] | None = None, media_type: str | None = None) -> None:
        super().__init__(status_code=status_code, headers=dict(headers or {}), media_type=media_type)
        self._iterator = content

    @property
    def content(self) -> Any:
        """构造时传入的迭代器。"""
        return self._iterator

    def __pyrox_stream_parts__(self) -> tuple[int, list[tuple[str, str]], Any]:
        """引擎协议：返回 ``(status_code, headers, iterator)``，引擎逐块拉取 iterator。"""
        headers: list[tuple[str, str]] = list(self.headers.items())
        if self.media_type and "Content-Type" not in self.headers:
            headers.append(("Content-Type", self.media_type))
        return self.status_code, headers, self._iterator

    def to_http(self) -> tuple[int, list[tuple[str, str]], bytes]:
        """一次性读取全部内容（用于测试或非引擎场景）。异步迭代器必须在协程中消费，这里会抛出。"""
        if hasattr(self._iterator, "__anext__"):
            raise RuntimeError("异步迭代器只能由引擎流式消费：请把 StreamingResponse 作为 handler 的返回值")
        body = b"".join(_chunk_bytes(chunk) for chunk in self._iterator)
        return self.status_code, list(self.headers.items()), body


class FileResponse(Response):
    """以流式方式发送文件：按块读取，不把整个文件放进内存。

    ``media_type`` 缺省时按扩展名猜测（与 ``mimetypes`` 的常见类型一致）；``filename`` 给出时
    加 ``Content-Disposition: attachment``，浏览器会下载而不是显示。
    """

    streaming: Literal[True] = True
    _path: pathlib.PurePath = PrivateAttr()
    _filename: str | None = PrivateAttr(default=None)
    _chunk_size: int = PrivateAttr(default=64 * 1024)

    def __init__(self, path: str | pathlib.PurePath, status_code: int = 200, headers: Mapping[str, str] | None = None, media_type: str | None = None, *, filename: str | None = None, chunk_size: int = 64 * 1024) -> None:
        super().__init__(status_code=status_code, headers=dict(headers or {}), media_type=media_type or _guess_media_type(str(path)))
        self._path = pathlib.Path(path)
        self._filename = filename
        self._chunk_size = chunk_size

    @property
    def path(self) -> pathlib.PurePath:
        return self._path

    def _chunks(self) -> Iterator[bytes]:
        with self._path.open("rb") as f:
            while chunk := f.read(self._chunk_size):
                yield chunk

    def __pyrox_stream_parts__(self) -> tuple[int, list[tuple[str, str]], Iterator[bytes]]:
        headers: list[tuple[str, str]] = list(self.headers.items())
        if self.media_type and "Content-Type" not in self.headers:
            headers.append(("Content-Type", self.media_type))
        filename = self._filename if self._filename is not None else self._path.name
        if filename and "Content-Disposition" not in self.headers:
            headers.append(("Content-Disposition", f'attachment; filename="{filename}"'))
        if not self._path.is_file():
            raise FileNotFoundError(str(self._path))
        headers.append(("Content-Length", str(self._path.stat().st_size)))
        return self.status_code, headers, self._chunks()

    def to_http(self) -> tuple[int, list[tuple[str, str]], bytes]:
        return self.status_code, list(self.headers.items()), self._path.read_bytes()


_MEDIA_TYPES = {
    ".html": "text/html; charset=utf-8", ".htm": "text/html; charset=utf-8", ".css": "text/css; charset=utf-8",
    ".js": "text/javascript; charset=utf-8", ".mjs": "text/javascript; charset=utf-8", ".json": "application/json",
    ".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg", ".gif": "image/gif", ".svg": "image/svg+xml",
    ".webp": "image/webp", ".ico": "image/x-icon", ".woff": "font/woff", ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8", ".csv": "text/csv; charset=utf-8", ".pdf": "application/pdf",
    ".xml": "application/xml", ".zip": "application/zip", ".gz": "application/gzip", ".mp4": "video/mp4",
    ".mp3": "audio/mpeg", ".wasm": "application/wasm",
}


def _guess_media_type(path: str) -> str:
    return _MEDIA_TYPES.get(pathlib.Path(path).suffix.lower(), "application/octet-stream")


class Filter(BaseModel):
    """请求生命周期中的一个钩子，与 APISIX 的插件同构。

    传入一个 Python 对象（通常是实例），框架在加载期读取它按阶段命名的方法：
    rewrite、access、balancer、header_filter、body_filter、log。没有实现的方法不被调用。

    rewrite 与 access 返回 ``Response`` 时请求立即结束；header_filter 在 ``ctx["response_headers"]``
    上增删响应头（``ctx["response_status"]`` 是状态码），返回 None 或返回 ctx 都可以。

    ``priority`` 数值大的先执行；作用域之间固定为：全局 → Service → Route。

    ``rewrite`` 阶段可以用 ``ctx["set_headers"]``（``dict[str, str]``）与 ``ctx["del_headers"]``
    （``list[str]``）修改转发到远程上游（``Upstream.remote``）的请求头：``set_headers`` 覆盖同名头
    （包括 ``Host``，在 ``pass_host`` 之后生效），``del_headers`` 删除同名头。它们只影响转发，
    本地 handler 的 ``req.headers`` 看到的仍是原始请求头。

    ``CompressionLayer`` 不是过滤器：放在 ``filters`` 里时会被 ``App`` 提出来交给引擎（见 :class:`CompressionLayer`）。
    """

    obj: Any
    priority: int = 0

    @model_validator(mode="before")
    @classmethod
    def _wrap_bare_object(cls, value: Any) -> Any:
        """允许直接写 ``filters=[MyFilter()]``：裸对象自动包装为 Filter(obj=...)。
        优先级取对象的 priority 属性，没有则为 0。"""
        if isinstance(value, dict) or hasattr(value, "__pydantic_validator__"):
            return value
        if isinstance(value, type):
            return {"obj": value(), "priority": getattr(value, "priority", 0)}
        if callable(value) or hasattr(value, "__dict__"):
            return {"obj": value, "priority": getattr(value, "priority", 0)}
        return value

    @property
    def name(self) -> str:
        return type(self.obj).__name__


class CompressionLayer(BaseModel):
    """响应压缩，与 FastAPI / Starlette 的 ``CompressionLayer`` 同名同参；在 pyrox 里**不是**过滤器。

    用法（三种写法等价，都是对全部路由生效）：

    .. code-block:: python

        app = App(compress=True)                                   # 默认参数
        app = App(compress=CompressionLayer(minimum_size=1024))     # 自定义
        app = App(filters=[CompressionLayer(compresslevel=6)])       # 放在 filters 里也会被识别

    压缩在 Rust 侧完成（tower-http 的 ``CompressionLayer``）：按请求的 ``Accept-Encoding`` 协商，
    只用 gzip；响应体小于 ``minimum_size`` 字节时不压缩。对 handler 返回的 dict、``Response``、
    流式响应一视同仁，handler 不需要改动；已经带有 ``Content-Encoding`` 的响应不会被二次压缩。

    ``compresslevel`` 是 1-9（与 Python ``gzip`` 的含义一致），引擎映射为三档：1-3 最快、4-6 默认、
    7-9 最高压缩率。不像 Starlette 那样在 Python 里压缩整个响应体，大响应的内存占用与延迟都不受影响。
    """

    minimum_size: int = Field(default=500, ge=0, le=65535)
    compresslevel: int = Field(default=9, ge=1, le=9)



class CorsLayer(BaseModel):
    """跨源资源共享，与 FastAPI / Starlette 的 ``CorsLayer`` 同名同参。

    .. code-block:: python

        app = App(cors=CorsLayer(
            allow_origins=["https://app.example.com"],
            allow_methods=["GET", "POST"],
            allow_headers=["Authorization"],
            allow_credentials=True,
            max_age=3600,
        ))

    它只是配置描述符：预检（``OPTIONS``）的应答与 ``Access-Control-*`` 头的注入由 Rust 侧
    tower-http 的 ``CorsLayer`` 完成，Python 侧不执行任何 CORS 逻辑。
    """

    allow_origins: list[str] = Field(default_factory=lambda: ["*"])
    allow_methods: list[str] = Field(default_factory=lambda: ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"])
    allow_headers: list[str] = Field(default_factory=list)
    allow_credentials: bool = False
    expose_headers: list[str] = Field(default_factory=list)
    max_age: int | None = Field(default=None, ge=0)

    @property
    def _app_kwargs(self) -> dict[str, Any]:
        return {"cors": self}


class HTTPSRedirectLayer(BaseModel):
    """把 HTTP 请求 301 重定向到同一 URL 的 HTTPS 版本，对应 Starlette 的 ``HTTPSRedirectMiddleware``。

    .. code-block:: python

        app = App(https_redirect=HTTPSRedirectLayer())

    判断是否 HTTPS：请求 URI 的 scheme 为 ``https``，或带 ``X-Forwarded-Proto: https``
    （反向代理终止 TLS 时）。非 HTTPS 请求返回 ``301``，``Location`` 为
    ``https://{Host}{path_and_query}``。挂在路由器最外层（CORS、压缩与业务逻辑之外）。
    不处理 WebSocket：``ws://`` 升级请求交给部署层。
    """


class TrustedHostLayer(BaseModel):
    """只允许指定的 Host 头，对应 Starlette 的 ``TrustedHostMiddleware``。

    .. code-block:: python

        app = App(trusted_hosts=TrustedHostLayer(allowed_hosts=["example.com", "*.example.com"]))

    ``"*"`` 允许全部（默认，即不启用校验）。``*.example.com`` 只匹配一级子域名
    （``a.example.com``），不匹配 ``example.com`` 或 ``a.b.example.com``。
    Host 不匹配时返回 ``400 Bad Request``。挂在 ``HTTPSRedirectLayer`` 之内（先重定向，再校验 Host）。
    """

    allowed_hosts: list[str] = Field(default_factory=lambda: ["*"])


# 旧名，保留兼容；新代码请用与 tower-http 一致的名称。
GZipMiddleware = CompressionLayer
CORSMiddleware = CorsLayer






# RFC 9110 §5.1：HTTP 方法名是一个 token，由 tchar 组成，区分大小写。
# 标准方法名全大写；这里只要求它是合法 token，不限定在已知方法之内，
# 以便网关能转发业务自定义的方法。
_TCHAR = r"[!#$%&'*+\-.^_`|~0-9A-Za-z]"
_METHOD_TOKEN_RE = re.compile(rf"^{_TCHAR}+$")



class Node(BaseModel):
    """远程 Upstream 的一个节点地址。"""

    addr: str  # 形如 "host:port"
    weight: int = Field(default=1, ge=0)  # 必须 >= 0
    priority: int = 0  # 数值越大越优先


class Upstream(BaseModel):
    """流量的最终去向。``remote`` 转发到远端集群，``local`` 调用进程内的 async 函数，
    ``static`` 提供磁盘上的静态文件。"""

    # DependsMarker 与异常处理器是任意 Python 对象：按 isinstance 校验，不做 schema 生成。
    model_config = ConfigDict(arbitrary_types_allowed=True)

    kind: Literal["remote", "local", "static"]

    # remote 专用
    nodes: list[Node] = []
    pass_host: Literal["pass", "node", "rewrite"] = "pass"
    upstream_host: str | None = None

    # local 专用
    handler: Callable | None = None  # 一个 async 函数
    # WebSocket 路由（``@app.websocket(path)``）：handler 接收 ``WebSocket`` 对象，连接升级后由引擎驱动。
    # Rust 侧据此走 WebSocketUpgrade 而不是普通分发；不参与序列化之外的任何逻辑。
    is_websocket: bool = False
    # 路由级依赖（``@app.get(path, dependencies=[...])``）：在 handler 的参数之前执行，返回值丢弃。
    # 由 ``Route`` 在解析时合并进来，这里保存全部依赖；不参与序列化。
    dependencies: list[DependsMarker] = Field(default_factory=list, exclude=True)
    # 路由级异常处理器（``@app.exception_handler``）：``{异常类或状态码: handler}``。
    # 与 dependencies 一样由 ``Route`` 合并进来，不参与序列化。
    exception_handlers: dict[Any, Callable] | None = Field(default=None, exclude=True)

    # static 专用：目录，按用户给出的原值保存（相对路径在加载期由 Rust 侧相对配置目录解析）
    directory: str | None = None
    # static 专用：挂载前缀（``app.mount("/static", StaticFiles(...))``）。请求路径先去掉它再映射到目录：
    # ``/static/css/app.css`` -> ``directory/css/app.css``，与 Starlette 的 ``Mount`` 一致。
    # 手写 ``Upstream.static(directory)`` 时为 None，请求路径原样映射到目录（目录就是站点根）。
    strip_path: str | None = None

    @classmethod
    def remote(
        cls,
        nodes: list[Node],
        pass_host: Literal["pass", "node", "rewrite"] = "pass",
        upstream_host: str | None = None,
    ) -> Upstream:
        """构造一个远程 Upstream。``pass_host="rewrite"`` 时必须提供 ``upstream_host``。"""
        return cls(
            kind="remote",
            nodes=nodes,
            pass_host=pass_host,
            upstream_host=upstream_host,
        )

    @classmethod
    def local(cls, handler: Callable, dependencies: Sequence[DependsMarker] = ()) -> Upstream:
        """构造一个本地 Upstream，``handler`` 是一个 async 函数。

        ``handler`` 会经 :func:`pyrox.signature.compile_handler` 处理（在验证器中，因此
        直接构造与 ``model_validate`` 也不例外）：按函数签名声明参数的 handler 被替换为
        一个第一个参数名为 ``req`` 的包装函数，引擎据此传入 Request 对象，包装函数再按
        加载期生成的计划提取参数；不需要绑定的 handler（第一个参数已经是 ``req`` 且只有
        这一个参数）原样保存。

        ``dependencies`` 是路由级依赖：在 handler 的参数之前执行，返回值丢弃，抛出异常则短路。
        """
        return cls(kind="local", handler=handler, dependencies=list(dependencies))

    @classmethod
    def websocket(cls, handler: Callable, dependencies: Sequence[DependsMarker] = ()) -> Upstream:
        """构造一个 WebSocket Upstream（``@app.websocket(path)``）：``handler`` 接收 ``WebSocket`` 对象。

        handler 用与普通 handler 相同的规则编译：``socket: WebSocket`` 参数从请求上下文取 socket，
        路径参数、依赖与普通路由一致。引擎用 ``WebSocketUpgrade`` 升级连接后调用 handler，
        handler 返回或抛 ``WebSocketDisconnect`` 时发送 Close 帧。
        """
        return cls(kind="local", handler=handler, dependencies=list(dependencies), is_websocket=True)

    @classmethod
    def static(cls, directory: str | Path, strip_path: str | None = None) -> Upstream:
        """构造一个静态文件 Upstream：请求路径对应 ``directory`` 下的文件。

        ``directory`` 相对于配置文件所在的目录解析。未命中的路径返回 404，不会落到其他路由。
        请求路径原样映射到目录（``directory`` 是站点根，例如 ``Route(path="/*", upstream=Upstream.static("web/dist"))``
        让 ``/assets/app.js`` 对应 ``web/dist/assets/app.js``）。要把目录挂在某个前缀下时用
        :meth:`App.mount`，它通过 ``strip_path`` 让请求路径先去掉前缀再映射。
        """
        return cls(kind="static", directory=str(directory), strip_path=strip_path.rstrip("/") if strip_path else None)

    @model_validator(mode="after")
    def _check_kind(self) -> Upstream:
        if self.kind == "remote":
            if not self.nodes:
                raise ValueError("remote upstream must have at least one node")
        elif self.kind == "static":
            if not self.directory:
                raise ValueError("static upstream must have a directory")
        else:
            if self.handler is None:
                raise ValueError("local upstream must have a handler")
            if not callable(self.handler):
                raise ValueError("local upstream handler must be callable")
            # 把按签名声明参数的 handler 包装成第一个参数为 req 的函数。对已经是包装函数
            # （或本来就不需要绑定）的 handler，compile_handler 原样返回，因此重复验证
            # 不会重复包装。签名无法编译时抛 SignatureError，由 pydantic 包成 ValidationError。
            # 带路由级依赖时从原函数重新编译，依赖在参数步骤之前执行。
            self.handler = compile_handler(self.handler, self.dependencies)
            # 异常处理器包在最外层：handler 或依赖抛出已注册的异常时由处理器生成响应。
            if self.exception_handlers:
                self.handler = apply_exception_handlers(self.handler, self.exception_handlers)
        if self.pass_host == "rewrite" and not self.upstream_host:
            raise ValueError("upstream_host is required when pass_host is 'rewrite'")
        return self


class WeightedTarget(BaseModel):
    """Service 分流的一个目标及其权重。"""

    upstream: Upstream
    weight: int = Field(default=1, gt=0)  # 必须 > 0



@dataclass(frozen=True)
class StaticFiles:
    """一个静态文件目录，与 FastAPI / Starlette 的 ``StaticFiles`` 同名：``StaticFiles(directory="static")``。

    只持有目录名，配合 :meth:`App.mount` 使用：

    .. code-block:: python

        app.mount("/static", StaticFiles(directory="static"), name="static")

    ``directory`` 相对于配置文件所在的目录解析（与 ``Upstream.static`` 一致）；挂载点下的请求路径
    去掉前缀后对应目录中的文件（``/static/css/app.css`` -> ``static/css/app.css``），目录默认返回
    其中的 ``index.html``，未命中的路径返回 404。
    """

    directory: str


class Service(BaseModel):
    """把流量按权重分发到一个或多个 Upstream。"""

    targets: list[WeightedTarget] = []  # 构造后至少有一个元素
    filters: list[Filter] = []

    @model_validator(mode="after")
    def _check_targets(self) -> Service:
        if not self.targets:
            raise ValueError("service must have at least one target")
        return self


def _merge_dependencies(*groups: Sequence[DependsMarker]) -> list[DependsMarker]:
    """按顺序合并路由级依赖并去重：同一提取函数（与 ``use_cache``）只保留第一次出现。"""
    merged: list[DependsMarker] = []
    seen: set[tuple[int, bool]] = set()
    for group in groups:
        for dep in group or ():
            key = (id(getattr(dep, "extractor", dep)), bool(getattr(dep, "use_cache", True)))
            if key in seen:
                continue
            seen.add(key)
            merged.append(dep)
    return merged


class Route(BaseModel):
    """一条请求匹配规则，只指向一个 Service。

    ``paths`` 与 ``path`` 至少提供一个，同时提供时合并。目标可以是一个已有的
    ``service``，或者内联一个 ``upstream``；后者（以及二者都不提供时）由框架
    生成一个匿名的 Service，保证 ``service`` 字段总能读到。
    """

    # DependsMarker 与异常处理器是任意 Python 对象：按 isinstance 校验，不做 schema 生成。
    model_config = ConfigDict(arbitrary_types_allowed=True)

    paths: list[str] = []
    path: str | None = None
    methods: list[str] = []  # 形如 ["GET", "POST"]，为空表示全部允许
    priority: int = 0
    # 路由名，供 App.url_for 反查；与 FastAPI 的 name 一致。缺省为 None。
    name: str | None = None

    service: Service | None = None
    upstream: Upstream | None = None
    filters: list[Filter] = []
    # handler 返回字典时的默认状态码（与 FastAPI 的 status_code 一致）；返回 Response 对象时以对象为准。
    status_code: int = 200
    # 声明响应的类型：校验返回值、过滤多余字段。与 FastAPI 的 response_model 一致；返回 Response 对象时不介入。
    response_model: Any = None
    # 加载期由 response_model 编译出的校验函数；Rust 侧读取。不参与序列化。
    _response_validator: Callable[[Any], Any] | None = PrivateAttr(default=None)
    # 路由级依赖（``@app.get(path, dependencies=[...])``、``app.include(router, dependencies=[...])``）：
    # 解析时合并进 upstream，由引擎在 handler 之前执行。与 FastAPI 同名。
    dependencies: list[DependsMarker] = Field(default_factory=list, exclude=True)
    # 路由级异常处理器（``@app.exception_handler`` 注册后由 App 快照到每条路由）：
    # ``{异常类或状态码: handler}``，解析时合并进 upstream。
    exception_handlers: dict[Any, Callable] | None = Field(default=None, exclude=True)

    @model_validator(mode="after")
    def _compile_response(self) -> "Route":
        if self.response_model is not None:
            self._response_validator = compile_response_model(self.response_model)
        return self

    def response_validator(self) -> Callable[[Any], Any] | None:
        """Rust 侧读取：返回响应校验函数，没有 response_model 时为 None。"""
        return self._response_validator

    # 标记本实例是否已经完成过匿名 Service 的生成。
    #
    # pydantic 把一个已构造的模型嵌入父模型（例如放进 GatewayConfig.routes）时，
    # 会保留实例本身，但仍会重新执行 mode="after" 验证器。解析过的 Route 同时
    # 带有 service 与 upstream，若不区分就会误报「二者不能同时提供」。
    # 这个私有属性不参与序列化，Rust 侧看不到它。
    _resolved: bool = PrivateAttr(default=False)

    @field_validator("methods")
    @classmethod
    def _check_methods(cls, methods: list[str]) -> list[str]:
        normalized = []
        for method in methods:
            if not _METHOD_TOKEN_RE.match(method):
                raise ValueError(f"invalid HTTP method name: {method!r}")
            normalized.append(method.upper())
        return normalized

    @model_validator(mode="after")
    def _resolve(self) -> Route:
        if not self.paths and not self.path:
            raise ValueError("route must provide at least one of 'paths' or 'path'")

        if self._resolved:
            # 已经解析过：这是对既有实例的重新验证，保持原样。
            return self

        if self.service is not None and self.upstream is not None:
            # 二者同时出现有两种来源：
            #   1. 已经解析过的 Route 被 model_dump() 后重新加载（service 是由 upstream
            #      派生的匿名 Service），这是合法的往返，不能误报；
            #   2. 用户真的同时指定了一个独立的 service 和一个 upstream，这是冲突。
            # 匿名 Service 的形状是固定的：恰好一个目标，且该目标就是 upstream 本身。
            if not self._is_anonymous_service(self.service):
                raise ValueError("route cannot set both 'service' and 'upstream'")

        if self.service is None:
            # 匿名 Service。它是唯一允许 targets 为空的例外，所以绕过校验构造。
            targets = [WeightedTarget(upstream=self.upstream)] if self.upstream is not None else []
            self.service = Service.model_construct(targets=targets)

        # 路由级依赖与异常处理器合并进本地 upstream：handler 用全部依赖重新编译，
        # 处理器包在最外层。只在首次解析时做一次（上面的 _resolved 判断保证幂等）。
        self._merge_into_upstream()

        if self.path is not None:
            # 合并 paths 与 path；合并后 path 不再单独保留，避免 Rust 侧重复读取。
            self.paths = [*self.paths, self.path]
            self.path = None

        self._resolved = True
        return self

    def _is_anonymous_service(self, service: Service) -> bool:
        """"service" 是否就是由 "self.upstream" 派生出来的匿名 Service。"""
        targets = service.targets
        return len(targets) == 1 and targets[0].upstream == self.upstream

    def _merge_into_upstream(self) -> None:
        """把 ``self.dependencies`` 与 ``self.exception_handlers`` 合并进本地 upstream。

        ``Upstream.local`` 的验证器已经用 upstream 自己的依赖编译过 handler；这里把路由上的
        依赖追加进去，再从 ``handler.__pyrox_original__`` 重新设置 handler，让 Upstream 的
        验证器用全部依赖重新编译（compile_handler 对已编译的函数是幂等的）。
        重新验证得到的是新的 Upstream 实例，不改动传入的那个；匿名 Service 的 targets 一并替换。
        """
        upstream = self.upstream
        if upstream is None or upstream.kind != "local":
            return
        # 只追加本路由新增的部分：upstream 上已有的依赖来自上一次合并（或 Upstream.local 自己的）。
        # 去重后 upstream 的依赖始终是 merged 的前缀，len 切片拿到真正新增的部分。
        merged_deps = _merge_dependencies(upstream.dependencies, self.dependencies)
        new_deps = merged_deps[len(upstream.dependencies):]
        handlers = dict(upstream.exception_handlers or {})
        if self.exception_handlers:
            handlers.update(self.exception_handlers)
        if not new_deps and (handlers or None) == upstream.exception_handlers:
            return  # 没有新增：Upstream 验证器已经编译过
        merged = merged_deps
        original = getattr(upstream.handler, "__pyrox_original__", upstream.handler)
        rebuilt = Upstream(
            kind="local",
            handler=original,
            dependencies=merged,
            exception_handlers=handlers or None,
            is_websocket=upstream.is_websocket,  # WebSocket 路由重新合并依赖时保持标记
        )
        self._attach_upstream(rebuilt)

    def _attach_upstream(self, upstream: Upstream) -> None:
        """替换本路由的 upstream，并同步到匿名 Service（它的 targets 持有同一个 upstream）。"""
        anonymous = self.service is not None and self._is_anonymous_service(self.service)
        self.upstream = upstream
        if anonymous:
            self.service = Service.model_construct(targets=[WeightedTarget(upstream=upstream)])

    def add_dependencies(self, dependencies: Sequence[DependsMarker]) -> None:
        """追加路由级依赖并重新编译 handler（``app.include(router, dependencies=[...])`` 用）。"""
        if dependencies:
            self.dependencies = [*self.dependencies, *dependencies]
            self.rebind()

    def add_exception_handlers(self, handlers: Mapping[Any, Callable]) -> None:
        """合并异常处理器并重新编译 handler（``app.exception_handler`` 注册到已有路由时用）。"""
        merged = {**(self.exception_handlers or {}), **handlers}
        if merged != (self.exception_handlers or {}):
            self.exception_handlers = merged
            self.rebind()

    def rebind(self) -> None:
        """路由级依赖或异常处理器变化后，重新把它们合并进本地 upstream。

        只对已解析过（``_resolved``）的本地路由有效；未解析的路由在验证器里自动合并。
        合并得到的是新的 Upstream 实例，不会改动其他路由可能还在共享的那个。
        """
        if self._resolved:
            self._merge_into_upstream()


ROUTE_ATTR = "__pyrox_route__"

# 路径模式中的参数：``{id}`` 或 Axum 的通配 ``{*rest}``。
_PATH_PARAM_RE = re.compile(r"\{(\*?)([^{}]+)\}")


def _fill_path(path: str, params: Mapping[str, Any]) -> str:
    """把路径模式中的 ``{id}`` 替换为 ``str(params["id"])``，``{*rest}`` 替换为各段的 ``/`` 连接。

    缺少参数时抛 ``KeyError``；多余的参数忽略（与 ``str.format`` 一致）。
    """
    def replace(match: re.Match[str]) -> str:
        wildcard, name = match.group(1), match.group(2)
        if name not in params:
            raise KeyError(name)
        value = params[name]
        if wildcard:
            parts = value if isinstance(value, (list, tuple)) else [value]
            return "/".join(str(part).strip("/") for part in parts)
        return str(value)

    return _PATH_PARAM_RE.sub(replace, path)


def _route(path: str, methods: list[str], filters: list[Filter], priority: int, name: str | None, status_code: int = 200, response_model: Any = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    def decorate(fn: F) -> F:
        if hasattr(fn, ROUTE_ATTR):
            raise TypeError(f"{fn.__name__} 已经绑定了路由，一个 handler 只能绑定一条路由")
        setattr(fn, ROUTE_ATTR, dict(path=path, methods=methods, filters=filters, priority=priority, name=name, status_code=status_code, response_model=response_model, dependencies=list(dependencies)))
        return fn

    return decorate


def get(path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    """GET（含 HEAD）路由。"""
    return _route(path, ["GET"], filters or [], priority, name, status_code, response_model, dependencies)


def post(path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    return _route(path, ["POST"], filters or [], priority, name, status_code, response_model, dependencies)


def put(path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    return _route(path, ["PUT"], filters or [], priority, name, status_code, response_model, dependencies)


def patch(path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    return _route(path, ["PATCH"], filters or [], priority, name, status_code, response_model, dependencies)


def delete(path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    return _route(path, ["DELETE"], filters or [], priority, name, status_code, response_model, dependencies)


def route(path: str, methods: list[str], *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
    """任意方法的组合。"""
    return _route(path, methods, filters or [], priority, name, status_code, response_model, dependencies)





if TYPE_CHECKING:  # 仅为类型检查器提供提示；运行期不导入。
    from opentelemetry import trace
    from opentelemetry.trace import SpanContext


_logger = logging.getLogger(__name__)

# 创建 span 时使用的 tracer 名称，会出现在 instrumentation scope 的属性里。
_INSTRUMENTATION_NAME = "pyrox"

# 引擎写入请求上下文的宿主模块与变量名。模块由引擎在运行期注入 sys.modules。
_HOST_MODULE = "pyrox_host"
_REQUEST_CONTEXT_VAR = "REQUEST_CONTEXT"

# 除了 traceparent 之外，请求上下文里若有这些键，也一并交给传播器处理。
_PROPAGATION_KEYS = ("tracestate", "baggage")


# ---------------------------------------------------------------------------
# 读取引擎注入的请求上下文
# ---------------------------------------------------------------------------


def _request_context() -> Mapping[str, Any] | None:
    """返回引擎为当前请求写入的上下文字典；宿主模块不存在或没有设置时返回 None。"""
    try:
        host = importlib.import_module(_HOST_MODULE)
    except ImportError:
        # 单元测试、独立脚本，或引擎尚未注入宿主模块。
        return None

    var = getattr(host, _REQUEST_CONTEXT_VAR, None)
    if var is None:
        return None
    try:
        value = var.get()
    except LookupError:
        # ContextVar 既没有设置也没有默认值。
        return None
    return value if isinstance(value, Mapping) else None


def _traceparent_in(request_ctx: Mapping[str, Any] | None) -> str | None:
    """从请求上下文字典里取出 traceparent；缺失、为空或类型不对时返回 None。"""
    if not request_ctx:
        return None
    traceparent = request_ctx.get("traceparent")
    if isinstance(traceparent, str) and traceparent:
        return traceparent
    return None


def current_traceparent() -> str | None:
    """返回引擎为当前请求注入的 traceparent；不存在或为空时返回 None。"""
    return _traceparent_in(_request_context())


# ---------------------------------------------------------------------------
# OpenTelemetry 的可选依赖
# ---------------------------------------------------------------------------

# ``opentelemetry.trace`` 模块：首次成功导入后缓存。
_trace_module: Any = None
# 首次导入失败（没有安装 opentelemetry-api）后置为 True，不再重复尝试。
_trace_missing = False
# 由 _SpanMixin 与 opentelemetry.trace.Span 组合而成的类，确认依赖可用之后才创建。
_span_class: Any = None
# 名为 ``pyrox`` 的 tracer。代理 tracer 会在 SDK 设置 provider 之后自动转发。
_tracer: Any = None


def _otel_trace() -> Any:
    """返回 ``opentelemetry.trace`` 模块；没有安装时返回 None。

    导入放在函数内部，保证只把 pyrox 当作配置描述符使用、并不关心追踪的业务工程
    不必安装 OpenTelemetry。
    """
    global _trace_module, _trace_missing, _span_class
    if _trace_module is None and not _trace_missing:
        try:
            _trace_module = importlib.import_module("opentelemetry.trace")
        except ImportError:
            _trace_missing = True
            _logger.debug("未安装 opentelemetry-api，pyrox.tracing 的 span 为空操作")
        else:
            _span_class = type(
                "_PyroxSpan",
                (_SpanMixin, _trace_module.Span),
                {"__module__": __name__, "__doc__": _SpanMixin.__doc__},
            )
    return _trace_module


def _get_tracer() -> Any:
    global _tracer
    if _tracer is None:
        _tracer = _otel_trace().get_tracer(_INSTRUMENTATION_NAME)
    return _tracer


# ---------------------------------------------------------------------------
# 父上下文
# ---------------------------------------------------------------------------


def _parent_context(trace_module: Any) -> Any:
    """决定新 span 的父上下文。

    - 当前已经处于某个有效的 span 之中（例如嵌套调用）：返回 None，让 tracer 以当前
      span 作为父级；
    - 否则若引擎注入了 traceparent：从它提取父上下文，新 span 就成为 Rust 侧 span 的
      子 span；
    - 否则返回 None，新 span 是根 span。
    """
    current = trace_module.get_current_span().get_span_context()
    if current.is_valid:
        return None

    request_ctx = _request_context()
    traceparent = _traceparent_in(request_ctx)
    if traceparent is None:
        return None

    from opentelemetry import propagate  # 延迟导入：传播器与 trace 同属 opentelemetry-api

    carrier: dict[str, str] = {"traceparent": traceparent}
    for key in _PROPAGATION_KEYS:
        value = request_ctx.get(key) if request_ctx else None
        if isinstance(value, str) and value:
            carrier[key] = value
    return propagate.extract(carrier)


# ---------------------------------------------------------------------------
# span 对象
# ---------------------------------------------------------------------------


class _SpanMixin:
    """由 :func:`start_span` 返回的 span 所用的委托逻辑：在真实的 span 之上管理
    "当前 span"的生命周期。

    运行期的类 ``_PyroxSpan`` 由它与 ``opentelemetry.trace.Span`` 组合而成，因此
    ``isinstance(sp, opentelemetry.trace.Span)`` 成立。``opentelemetry.trace.Span``
    的方法全部原样转发，其余属性（例如 SDK span 的 ``end_time``）也转发给内部 span。
    与直接使用 SDK span 的唯一区别是：调用 :meth:`end` 时会同时退出 ``use_span``
    的上下文，把当前 span 恢复成进入之前的状态。
    """

    __slots__ = ("_inner", "_use_span")

    def __init__(self, inner: "trace.Span", use_span_cm: Any) -> None:
        self._inner = inner
        # use_span 的上下文管理器已经进入。必须一直持有它：一旦被回收，生成器会在
        # yield 处收到 GeneratorExit 并执行 finally 里的 detach，当前 span 随即被重置。
        self._use_span = use_span_cm

    # -- 生命周期 -------------------------------------------------------------

    def end(self) -> None:
        use_span_cm, self._use_span = self._use_span, None
        if use_span_cm is not None:
            # 退出上下文管理器：detach，恢复之前的当前 span。
            use_span_cm.__exit__(None, None, None)
        self._inner.end()

    def __enter__(self) -> Any:
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.end()

    # -- opentelemetry.trace.Span 的接口，全部转发 -----------------------------

    def get_span_context(self) -> "SpanContext":
        return self._inner.get_span_context()

    def set_attribute(self, key: str, value: Any) -> None:
        self._inner.set_attribute(key, value)

    def set_attributes(self, attributes: Mapping[str, Any]) -> None:
        self._inner.set_attributes(attributes)

    def add_event(self, name: str, attributes: Mapping[str, Any] | None = None) -> None:
        self._inner.add_event(name, attributes)

    def add_link(self, link: Any) -> None:
        self._inner.add_link(link)

    def update_name(self, name: str) -> None:
        self._inner.update_name(name)

    def is_recording(self) -> bool:
        return self._inner.is_recording()

    def record_exception(
        self, exception: BaseException, attributes: Mapping[str, Any] | None = None
    ) -> None:
        self._inner.record_exception(exception, attributes)

    def set_status(self, status: Any, description: str | None = None) -> None:
        self._inner.set_status(status, description)

    # -- 其余属性转发给内部 span ----------------------------------------------

    def __getattr__(self, name: str) -> Any:
        # 只有常规查找失败时才会调用到这里；_inner 在 __init__ 里一定已设置。
        inner = object.__getattribute__(self, "_inner")
        return getattr(inner, name)

    def __repr__(self) -> str:
        return f"<pyrox span {self.get_span_context()!r}>"


class _NoopSpanContext:
    """空操作 span 的上下文：全部无效，形状与 ``opentelemetry.trace.SpanContext`` 一致。"""

    __slots__ = ()

    trace_id = 0
    span_id = 0
    trace_flags = 0
    trace_state: tuple[Any, ...] = ()
    is_remote = False

    @property
    def is_valid(self) -> bool:
        return False

    def __repr__(self) -> str:
        return (
            "SpanContext(trace_id=0x00000000000000000000000000000000, "
            "span_id=0x0000000000000000, trace_flags=0x00, trace_state=[], is_remote=False)"
        )


_INVALID_SPAN_CONTEXT = _NoopSpanContext()


class _NoopSpan:
    """没有安装 ``opentelemetry-api`` 时 :func:`start_span` 返回的空操作 span。

    接口与 ``opentelemetry.trace.Span`` 保持一致，所有方法都不做任何事。
    """

    __slots__ = ("_name",)

    def __init__(self, name: str) -> None:
        self._name = name

    def get_span_context(self) -> _NoopSpanContext:
        return _INVALID_SPAN_CONTEXT

    def set_attribute(self, key: str, value: Any) -> None:
        pass

    def set_attributes(self, attributes: Mapping[str, Any]) -> None:
        pass

    def add_event(self, name: str, attributes: Mapping[str, Any] | None = None) -> None:
        pass

    def add_link(self, link: Any) -> None:
        pass

    def update_name(self, name: str) -> None:
        self._name = name

    def is_recording(self) -> bool:
        return False

    def record_exception(
        self, exception: BaseException, attributes: Mapping[str, Any] | None = None
    ) -> None:
        pass

    def set_status(self, status: Any, description: str | None = None) -> None:
        pass

    def end(self) -> None:
        pass

    def __enter__(self) -> "_NoopSpan":
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.end()

    def __repr__(self) -> str:
        return f"<pyrox noop span {self._name!r}>"


# ---------------------------------------------------------------------------
# 公开 API
# ---------------------------------------------------------------------------


def start_span(name: str, **attributes: Any) -> "trace.Span":
    """基于当前请求的 traceparent 创建一个 span，并把它设为当前 span。

    - 如果当前已处于某个 pyrox span 之中，新 span 是它的子 span；
    - 否则如果引擎注入了 traceparent：用它提取出父上下文，新 span 的 trace_id 与父级
      相同，parent_span_id 指向 Rust 侧的 span；
    - 否则（例如在单元测试或独立脚本中）：创建一个根 span。

    ``attributes`` 作为 span 的属性记录。返回的 span 已被 start；调用方用
    ``with start_span("name"):`` 或者在 finally 中调用 ``end()``。``end()`` 会同时把当前
    span 恢复成创建之前的状态。

    新 span 在返回的那一刻起就是当前 span：在 ``async`` 函数里紧跟在后面（任何 ``await``
    之前）调用 :func:`current_span_id` 读到的就是它。当前 span 保存在 OpenTelemetry 的
    context 里，它基于 ``contextvars``，因此 ``await`` 之后以及并发任务之间都各自独立。

    没有安装 ``opentelemetry-api`` 时返回一个不做任何事的空操作 span。
    """
    trace_module = _otel_trace()
    if trace_module is None:
        return _NoopSpan(name)

    context = _parent_context(trace_module)
    inner = _get_tracer().start_span(
        name,
        context=context,
        kind=trace_module.SpanKind.INTERNAL,
        attributes=attributes,
    )
    use_span_cm = trace_module.use_span(inner, end_on_exit=False)
    use_span_cm.__enter__()
    return _span_class(inner, use_span_cm)


@contextlib.contextmanager
def span(name: str, **attributes: Any) -> Iterator["trace.Span"]:
    """``start_span`` 的上下文管理器形式，退出时自动 end，并恢复之前的当前 span。

    代码块抛出异常时，与 ``tracer.start_as_current_span`` 的约定一致：如果 span 正在
    记录，把异常记为事件并将状态置为 ERROR，然后异常继续向外抛出。
    """
    sp = start_span(name, **attributes)
    try:
        yield sp
    except Exception as exc:
        if sp.is_recording():
            trace_module = _otel_trace()
            sp.record_exception(exc)
            sp.set_status(
                trace_module.Status(
                    status_code=trace_module.StatusCode.ERROR,
                    description=f"{type(exc).__name__}: {exc}",
                )
            )
        raise
    finally:
        sp.end()


def _current_span_context() -> "SpanContext | None":
    """返回当前 span 的上下文；没有安装 opentelemetry-api 时返回 None。"""
    trace_module = _otel_trace()
    if trace_module is None:
        return None
    return trace_module.get_current_span().get_span_context()


def current_trace_id() -> str | None:
    """返回当前 span 的 trace_id，以 32 位十六进制字符串表示；没有 span 时返回 None。

    没有安装 ``opentelemetry-sdk`` 时 tracer 不会真正生成 span（上下文无效），此时同样
    返回 None；需要在日志里关联请求的话，可以改用 :func:`current_traceparent`。
    """
    ctx = _current_span_context()
    if ctx is None or ctx.trace_id == 0:
        return None
    return format(ctx.trace_id, "032x")


def current_span_id() -> str | None:
    """返回当前 span 的 span_id，以 16 位十六进制字符串表示；没有 span 时返回 None。"""
    ctx = _current_span_context()
    if ctx is None or ctx.span_id == 0:
        return None
    return format(ctx.span_id, "016x")
class GatewayConfig(BaseModel):
    """一个网关实例的完整拓扑。"""

    routes: list[Route] = []
    filters: list[Filter] = []  # 全局过滤器，对所有路由生效
    # 响应压缩：``compress=True`` 用默认参数（minimum_size=500, compresslevel=9），
    # ``compress=CompressionLayer(minimum_size=...)`` 自定义；None 时不开。压缩在 Rust 侧完成。
    compress: CompressionLayer | bool | None = None
    # 跨源资源共享：``App(cors=CorsLayer(...))``；None 时不开。预检与响应头由 Rust 侧 CorsLayer 完成。
    cors: CorsLayer | None = None
    # HTTP → HTTPS 重定向：``App(https_redirect=HTTPSRedirectLayer())``；None / False 时不开。
    https_redirect: HTTPSRedirectLayer | bool | None = None
    # Host 头校验：``App(trusted_hosts=TrustedHostLayer(allowed_hosts=[...]))``；None 时不开。
    trusted_hosts: TrustedHostLayer | None = None

    @model_validator(mode="before")
    @classmethod
    def _extract_gzip_from_filters(cls, value: Any) -> Any:
        """``filters=[CompressionLayer(...)]``（与 FastAPI 的 ``add_middleware`` 写法对应）：它不是过滤器，
        在字段校验之前提出来放到 ``compress`` 上，避免被当成 Filter 校验失败。"""
        if not isinstance(value, dict) or "filters" not in value:
            return value
        filters = value["filters"]
        if not isinstance(filters, list):
            return value
        gzip = next((f for f in filters if isinstance(f, CompressionLayer)), None)
        if gzip is None:
            return value
        value = {**value, "filters": [f for f in filters if not isinstance(f, CompressionLayer)]}
        value.setdefault("compress", gzip)
        return value

    @model_validator(mode="after")
    def _normalize_compress(self) -> "GatewayConfig":
        # ``True`` -> 默认的 CompressionLayer；``False`` / None -> None。Rust 侧只认 CompressionLayer 或 None。
        if isinstance(self.compress, bool):
            self.compress = CompressionLayer() if self.compress else None
        if isinstance(self.https_redirect, bool):
            self.https_redirect = HTTPSRedirectLayer() if self.https_redirect else None
        return self

def collect_routes(*modules_or_objs: object) -> list[Route]:
    """从模块或对象中收集所有用 ``@get`` 等装饰器声明的 handler，转为 Route 列表。

    装饰器写法的配套函数：装饰器只把路由元数据挂在函数上，由这里统一构造 Route。
    传入模块时扫描其顶层函数；传入对象时扫描其属性。顺序与源码中的定义顺序一致。
    """
    import inspect

    routes: list[Route] = []
    seen: set[int] = set()
    for target in modules_or_objs:
        members = inspect.getmembers(target) if inspect.ismodule(target) or inspect.isclass(target) else [(None, target)]
        for _, obj in members:
            if not callable(obj) or id(obj) in seen:
                continue
            meta = getattr(obj, ROUTE_ATTR, None)
            if meta is None:
                continue
            seen.add(id(obj))
            routes.append(
                Route(
                    path=meta["path"],
                    methods=meta["methods"],
                    filters=meta["filters"],
                    priority=meta["priority"],
                    name=meta.get("name"),
                    status_code=meta.get("status_code", 200),
                    response_model=meta.get("response_model"),
                    dependencies=meta.get("dependencies", ()),
                    upstream=Upstream.local(handler=obj),
                )
            )
    return routes


class App:
    """应用：路由挂在它上面，对应 FastAPI 的 ``FastAPI()``。

    也可以作为路由分组使用（:class:`Router` 继承自它）：``App(dependencies=[...])`` /
    ``Router(dependencies=[...])`` 声明的路由级依赖对直接注册或（对 Router）组内全部路由生效。

    .. code-block:: python

        from pyrox.http import App

        app = App()

        @app.get("/api/hello")
        async def hello(name: str = "world") -> dict:
            return {"message": f"hello, {name}"}

    引擎在 ``app/handlers/__init__.py`` 中找名为 ``app`` 的变量，读取它的路由。
    需要网关能力（负载均衡、全局过滤器）时，用 ``GatewayConfig(app=app)`` 组装。
    """

    def __init__(
        self,
        *,
        filters: list[Filter] | None = None,
        compress: CompressionLayer | bool | None = None,
        cors: CorsLayer | None = None,
        https_redirect: HTTPSRedirectLayer | bool | None = None,
        trusted_hosts: TrustedHostLayer | None = None,
        dependencies: Sequence[DependsMarker] = (),
    ) -> None:
        """``filters`` 是对全部路由生效的过滤器；``CompressionLayer`` 放在里面或直接用 ``compress`` 都可以。

        ``compress=True`` 用默认参数开压缩，``compress=CompressionLayer(minimum_size=...)`` 自定义，
        ``compress=False`` / ``None`` 不开（默认）。压缩在 Rust 侧完成，见 :class:`CompressionLayer`。
        ``cors=CorsLayer(...)`` 开启跨源共享，预检与响应头由 Rust 侧 ``CorsLayer`` 完成。
        ``https_redirect=HTTPSRedirectLayer()`` 开启 HTTP → HTTPS 重定向；
        ``trusted_hosts=TrustedHostLayer(...)`` 校验 Host 头。
        ``dependencies`` 是对全部路由生效的路由级依赖（在装饰器 ``dependencies=`` 与 handler 的参数
        依赖之前执行），对应 FastAPI 的 ``APIRouter(dependencies=[...])``。
        """
        self.filters: list[Filter] = []
        # 响应压缩配置；None 时不开。``compress`` 参数与 ``filters`` 里的 CompressionLayer 二选一，同时给出时参数优先。
        self.compress: CompressionLayer | None = None
        if compress is True:
            self.compress = CompressionLayer()
        elif isinstance(compress, CompressionLayer):
            self.compress = compress
        # 跨源资源共享配置；None 时不开。
        self.cors: CorsLayer | None = cors
        # HTTP → HTTPS 重定向配置；None 时不开。
        self.https_redirect: HTTPSRedirectLayer | None = None
        if https_redirect is True:
            self.https_redirect = HTTPSRedirectLayer()
        elif isinstance(https_redirect, HTTPSRedirectLayer):
            self.https_redirect = https_redirect
        # Host 校验配置；None 时不开。
        self.trusted_hosts: TrustedHostLayer | None = trusted_hosts if isinstance(trusted_hosts, TrustedHostLayer) else None
        for f in filters or []:
            if isinstance(f, CompressionLayer):
                self.compress = self.compress or f
            elif isinstance(f, CorsLayer):
                self.cors = self.cors or f
            elif isinstance(f, HTTPSRedirectLayer):
                self.https_redirect = self.https_redirect or f
            elif isinstance(f, TrustedHostLayer):
                self.trusted_hosts = self.trusted_hosts or f
            else:
                self.filters.append(f)
        if isinstance(compress, CompressionLayer):
            self.compress = compress
        elif compress:
            self.compress = CompressionLayer()
        # 应用级（Router/App）依赖：对全部路由生效，在装饰器参数与 handler 参数依赖之前执行。
        self.dependencies: list[DependsMarker] = list(dependencies)
        # 已 include 过的 (router 身份, prefix)：重复 include 同一个 router 不重复追加路由与依赖。
        self._included: set[tuple[int, str]] = set()
        self._routes: list[Route] = []
        # 已注册的异常处理器：``{异常类或状态码: handler}``。注册时快照到每条已有的路由上，
        # 之后新增的路由在 _add 时带上当时的全部处理器。
        self._exception_handlers: dict[Any, Callable] = {}

    @property
    def routes(self) -> list[Route]:
        return list(self._routes)

    def exception_handler(self, exc_type_or_status: type[BaseException] | int) -> Callable[[Callable], Callable]:
        """注册异常处理器，对应 FastAPI 的 ``@app.exception_handler``。

        .. code-block:: python

            @app.exception_handler(ItemNotFound)
            async def not_found(exc: ItemNotFound) -> JSONResponse:
                return JSONResponse({"error": "not_found"}, status_code=404)

            @app.exception_handler(418)
            async def teapot(exc): ...

        处理器在 handler 或依赖抛出匹配的异常时生成响应：类键按 ``type(exc).__mro__`` 找最近的
        匹配类（更具体的子类优先），``int`` 键匹配 ``HTTPException.status_code``。签名可以是
        ``handler(exc)`` 或 ``handler(exc, request)``，同步或 async；返回值走正常的响应转换
        （字典序列化为 JSON，``Response`` 对象按其内容构造）。没有匹配的处理器的异常原样抛出，
        由引擎按 500 处理。处理器本身抛出的异常向上传递。

        路由只能捕获**注册时**已存在的处理器：本方法把处理器快照到每条已有的路由上。
        """
        def deco(handler: Callable) -> Callable:
            self._exception_handlers[exc_type_or_status] = handler
            for r in self._routes:
                r.add_exception_handlers({exc_type_or_status: handler})
            return handler

        return deco

    def include(self, other: "App | Router", *, prefix: str = "", dependencies: Sequence[DependsMarker] = ()) -> None:
        """把另一个 App 或 Router 的路由合并进来，对应 ``include_router``。

        ``other.dependencies`` 与 ``dependencies`` 参数叠加到每条路由的路由级依赖上（去重，保持
        router 依赖 → 路由自身依赖 → include 参数依赖的顺序），与 ``prefix`` 叠加；在 handler 之前执行，
        抛出异常则短路。合并进来的路由也会带上本应用已注册的异常处理器。

        幂等：同一个 router 以相同的 ``prefix`` 重复 include 时不重复追加路由与依赖。
        """
        key = (id(other), prefix)
        if key in self._included:
            return
        for r in other.routes:
            combined = _merge_dependencies(r.dependencies, other.dependencies, dependencies)
            update: dict[str, Any] = {}
            if prefix:
                update["paths"] = [prefix + p for p in r.paths]
            if combined != list(r.dependencies):
                update["dependencies"] = combined
            if self._exception_handlers:
                handlers = {**(r.exception_handlers or {}), **self._exception_handlers}
                if handlers != (r.exception_handlers or {}):
                    update["exception_handlers"] = handlers
            if update:
                r = r.model_copy(update=update)
                if "dependencies" in update or "exception_handlers" in update:
                    # model_copy 不跑验证器：路由已解析过，这里重新合并进 upstream 并重新编译 handler。
                    r.rebind()
            self._routes.append(r)
        self._included.add(key)

    def _add(self, fn, path: str, methods: list[str], filters: list[Filter] | None, priority: int, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> None:
        self._routes.append(
            Route(
                path=path,
                methods=methods,
                filters=[*self.filters, *(filters or [])],
                priority=priority,
                status_code=status_code,
                response_model=response_model,
                name=name,
                dependencies=_merge_dependencies(self.dependencies, dependencies),
                exception_handlers=dict(self._exception_handlers) if self._exception_handlers else None,
                upstream=Upstream.local(handler=fn),
            )
        )

    def url_for(self, name: str, **path_params: Any) -> str:
        """按路由名反查路径：``app.url_for("user", id=42)`` -> ``"/users/42"``。

        对应 FastAPI 的 ``url_path_for``（返回路径，不含 scheme 与 host；需要完整 URL 时拼上
        ``req.base_url``）。``{id}`` 替换为 ``str(path_params["id"])``，通配 ``{*rest}`` 替换为
        各段的 ``/`` 连接（接受列表或字符串）。以 ``/*`` 结尾的路由（``app.mount`` 生成的、或手写的
        ``Route(path="/static/*")``）把 ``/*`` 当作 ``{*path}``：``app.url_for("static", path="css/app.css")``
        -> ``"/static/css/app.css"``。没有这个名字的路由、或缺少某个路径参数时抛 ``KeyError``。
        包含通过 ``include`` 合并进来的路由，查找的是合并后的路径（带 prefix）。
        """
        route = next((r for r in self._routes if r.name == name), None)
        if route is None:
            raise KeyError(f"no route named {name!r}")
        # 挂载的路由同时注册了 ``/static`` 与 ``/static/*``，反查时用带通配的那条才能填入 path。
        pattern = next((p for p in route.paths if p.endswith("/*")), route.paths[0])
        if pattern.endswith("/*"):
            pattern = pattern[:-1] + "{*path}"
        return _fill_path(pattern, path_params)

    def mount(self, prefix: str, app: StaticFiles, name: str | None = None) -> Route:
        """把一个静态文件目录挂到某个路径前缀下，对应 FastAPI 的 ``app.mount``。

        .. code-block:: python

            app.mount("/static", StaticFiles(directory="static"), name="static")
            app.url_for("static", path="css/app.css")   # "/static/css/app.css"

        生成一条 ``Route`` 追加到 ``routes``：路径是 ``prefix + "/*"``，引擎在注册时同时补上
        ``prefix/``（``/static/`` 返回目录的 ``index.html``）。Upstream 是
        ``Upstream.static(directory, strip_path=prefix)``：请求路径去掉前缀后对应目录中的文件。
        ``directory`` 相对配置文件目录解析，与 ``Upstream.static`` 一致。
        目前只支持挂载 :class:`StaticFiles`，其他对象抛 ``TypeError``。
        """
        if not isinstance(app, StaticFiles):
            raise TypeError(f"mount 目前只支持 StaticFiles，得到 {type(app).__name__}")
        prefix = "/" + prefix.strip("/")
        route = Route(path=prefix + "/*", upstream=Upstream.static(app.directory, strip_path=prefix), name=name)
        self._routes.append(route)
        return route

    def get(self, path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        """注册 GET（含 HEAD）路由。"""
        def deco(fn):
            self._add(fn, path, ["GET"], filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco

    def post(self, path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        def deco(fn):
            self._add(fn, path, ["POST"], filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco

    def put(self, path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        def deco(fn):
            self._add(fn, path, ["PUT"], filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco

    def patch(self, path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        def deco(fn):
            self._add(fn, path, ["PATCH"], filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco

    def delete(self, path: str, *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        def deco(fn):
            self._add(fn, path, ["DELETE"], filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco

    def websocket(self, path: str, *, name: str | None = None, dependencies: Sequence[DependsMarker] = ()) -> Callable[[F], F]:
        """注册 WebSocket 路由，对应 FastAPI 的 ``@app.websocket``。

        .. code-block:: python

            @app.websocket("/ws")
            async def ws(socket: WebSocket):
                await socket.accept()          # 可省略：握手已由引擎完成
                while True:
                    data = await socket.receive_text()
                    await socket.send_text(f"echo: {data}")

        handler 通过 ``socket: WebSocket`` 参数拿到连接：``receive_text`` / ``receive_bytes`` / ``receive_json``
        与 ``send_text`` / ``send_bytes`` / ``send_json``，对端关闭连接时 ``receive_*`` 抛 ``WebSocketDisconnect``。
        路径参数（``/ws/{room}``）、``Query`` 等参数标记与依赖都可以像普通 handler 一样声明。
        handler 返回时引擎发送 Close 帧（1000）。``filters`` 对 WebSocket 路由不生效（没有 HTTP 响应可以改写）。
        """
        def deco(fn: F) -> F:
            deps = _merge_dependencies(self.dependencies, dependencies)
            self._routes.append(
                Route(
                    path=path,
                    methods=["GET"],
                    filters=[],
                    name=name,
                    dependencies=deps,
                    exception_handlers=dict(self._exception_handlers) if self._exception_handlers else None,
                    upstream=Upstream.websocket(fn, deps),
                )
            )
            return fn
        return deco

    def route(self, path: str, methods: list[str], *, filters: list[Filter] | None = None, priority: int = 0, status_code: int = 200, response_model: Any = None, name: str | None = None, dependencies: Sequence[DependsMarker] = ()):
        """注册任意方法组合的路由。"""
        def deco(fn):
            self._add(fn, path, methods, filters, priority, status_code, response_model, name, dependencies)
            return fn
        return deco


class Router(App):
    """路由分组，对应 FastAPI 的 ``APIRouter``。``Router(dependencies=[...])`` 声明对组内全部路由
    生效的路由级依赖；用 ``app.include(router, prefix="/users")`` 合并到应用。"""
