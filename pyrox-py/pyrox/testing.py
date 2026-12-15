"""进程内测试客户端：把一个 HTTP 请求分发到 pyrox 引擎，不起端口、不起进程。

.. code-block:: python

    from pyrox.testing import Client
    from app.handlers import app

    client = Client(app)                                  # 当前进程加载拓扑，不开端口
    r = client.get("/api/goods?limit=5", cookies={"xmj_session": token})
    assert r.status_code == 200
    assert r.json()["items"][0]["name"] == "..."

    r = client.post("/api/login", json={"phone": "139000000", "password": "xmj123456"})
    assert "xmj_session" in r.cookies

它不是测试框架：断言用 pytest、unittest 或任何库都可以。客户端只负责在进程内走完与真实请求
相同的分发链路（Axum 路由匹配、过滤器、依赖注入、``BackgroundTasks``、``response_model``、
异常处理器、CORS 与压缩层），流式响应会被完整读完再返回。测试期间不开启热重载。

一个进程只使用一个后台 asyncio 事件循环：handler 的协程在线程中执行，测试线程同步等待。
"""
from __future__ import annotations

import asyncio
import datetime as _datetime
import json as _json
import mimetypes
import os
import re
import threading
import uuid
from collections.abc import Iterable, Mapping
from email.utils import parsedate_to_datetime
from typing import Any
from urllib.parse import quote, urlencode, urlsplit, urlunsplit

from pyrox._signature import Headers, dumps_json
from pyrox.http import App, GatewayConfig

__all__ = ["Client", "Response"]


def _engine() -> Any:
    """延迟导入 Rust 扩展：纯 Python 环境里 ``import pyrox.testing`` 本身不应失败。"""
    try:
        import pyrox_core  # type: ignore[import-not-found]
    except ImportError as exc:  # pragma: no cover - 取决于运行环境
        raise ImportError(
            "pyrox.testing.Client 需要 Rust 引擎 pyrox_core：请安装 pyrox-core 的 wheel"
            "（纯 Python 工程由 pyrox 命令使用的预编译宿主提供）"
        ) from exc
    return pyrox_core


class _LoopRunner:
    """整个进程共用的后台 asyncio 事件循环线程。

    一个进程只应有一个事件循环（引擎运行时按这个假设设计：反复创建事件循环会让 Python
    模块导入死锁），因此所有测试客户端共享它。handler 的协程在循环线程上执行，调用线程
    同步等待结果。
    """

    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        self._ready = threading.Event()
        self._thread = threading.Thread(target=self._run, name="pyrox-testing-loop", daemon=True)
        self._thread.start()
        self._ready.wait()

    def _run(self) -> None:
        asyncio.set_event_loop(self.loop)
        self.loop.call_soon(self._ready.set)
        self.loop.run_forever()

    def wait_for_background_tasks(self, timeout: float | None = None) -> None:
        async def drain() -> None:
            loop = asyncio.get_running_loop()
            current = asyncio.current_task()
            while True:
                pending = [task for task in asyncio.all_tasks(loop) if task is not current and not task.done()]
                if not pending:
                    return
                await asyncio.gather(*pending, return_exceptions=True)

        asyncio.run_coroutine_threadsafe(drain(), self.loop).result(timeout)


_loop_runner: _LoopRunner | None = None
_loop_lock = threading.Lock()


def _get_loop() -> _LoopRunner:
    global _loop_runner
    if _loop_runner is None:
        with _loop_lock:
            if _loop_runner is None:
                _loop_runner = _LoopRunner()
    return _loop_runner


# ---------------------------------------------------------------------------
# 请求头、查询参数与请求体编码
# ---------------------------------------------------------------------------


def _header_pairs(headers: Any) -> list[tuple[str, str]]:
    if headers is None:
        return []
    if isinstance(headers, Headers):
        return headers.multi_items()
    if isinstance(headers, Mapping):
        return [(str(k), str(v)) for k, v in headers.items() if v is not None]
    return [(str(k), str(v)) for k, v in headers if v is not None]


def _has_header(pairs: list[tuple[str, str]], name: str) -> bool:
    lower = name.lower()
    return any(k.lower() == lower for k, _ in pairs)


def _set_default_header(pairs: list[tuple[str, str]], name: str, value: str) -> None:
    if not _has_header(pairs, name):
        pairs.append((name, value))


def _flatten_pairs(params: Any) -> list[tuple[str, str]]:
    """把查询参数 / 表单字典展平成 ``(name, value)`` 对；``None`` 值跳过，列表值展开。"""
    if isinstance(params, Mapping):
        raw = list(params.items())
    else:
        raw = list(params)
    pairs: list[tuple[str, str]] = []
    for name, value in raw:
        if value is None:
            continue
        if isinstance(value, (list, tuple)):
            for item in value:
                if item is not None:
                    pairs.append((str(name), str(item)))
        else:
            pairs.append((str(name), str(value)))
    return pairs


def _read_content(content: Any) -> bytes:
    if hasattr(content, "read"):
        content = content.read()
    if isinstance(content, str):
        return content.encode("utf-8")
    if isinstance(content, (bytes, bytearray, memoryview)):
        return bytes(content)
    raise TypeError(f"无法编码文件内容：{type(content).__name__}")


def _quote_disposition(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("\r", "").replace("\n", "")


def _multipart(data: Any, files: Any) -> tuple[bytes, str]:
    """手写 multipart/form-data 编码，不引入额外依赖。

    ``files`` 可以是 ``{name: (filename, content[, content_type])}`` 或 ``[(name, spec)]``；
    ``data`` 是随文件一起提交的普通表单字段。``content`` 可以是 ``bytes`` / ``str`` 或文件对象。
    """
    boundary = f"----pyrox{uuid.uuid4().hex}"
    out = bytearray()

    if data is not None:
        if isinstance(data, Mapping):
            field_items = list(data.items())
        elif isinstance(data, (list, tuple)):
            field_items = list(data)
        else:
            raise TypeError("files 与 data 同时给出时，data 必须是字典或 (name, value) 列表（作为表单字段）")
        for name, value in field_items:
            if value is None:
                continue
            values = value if isinstance(value, (list, tuple)) else [value]
            for item in values:
                text = item if isinstance(item, str) else str(item)
                out += f"--{boundary}\r\n".encode()
                out += f'Content-Disposition: form-data; name="{_quote_disposition(str(name))}"\r\n\r\n'.encode()
                out += text.encode("utf-8") + b"\r\n"

    raw_files = list(files.items()) if isinstance(files, Mapping) else list(files)
    for name, spec in raw_files:
        filename: str | None
        content: Any
        content_type: str | None
        if isinstance(spec, tuple):
            if len(spec) == 2:
                filename, content = spec
                content_type = None
            elif len(spec) >= 3:
                # (filename, content, content_type)；httpx 风格的第四项 headers 忽略。
                filename, content, content_type = spec[0], spec[1], spec[2]
            else:
                raise ValueError("files 的值应是 (filename, content) 或 (filename, content, content_type)")
        else:
            filename, content, content_type = name, spec, None
        payload = _read_content(content)
        if content_type is None and filename:
            content_type = mimetypes.guess_type(str(filename))[0]
        if content_type is None:
            content_type = "application/octet-stream"
        out += f"--{boundary}\r\n".encode()
        disposition = f'Content-Disposition: form-data; name="{_quote_disposition(str(name))}"'
        if filename is not None:
            disposition += f'; filename="{_quote_disposition(str(filename))}"'
        out += (disposition + "\r\n").encode()
        out += f"Content-Type: {content_type}\r\n\r\n".encode()
        out += payload + b"\r\n"

    out += f"--{boundary}--\r\n".encode()
    return bytes(out), f"multipart/form-data; boundary={boundary}"


# ---------------------------------------------------------------------------
# Cookie
# ---------------------------------------------------------------------------

_COOKIE_UNESCAPE = re.compile(r"\\(.)")


def _unquote_cookie(value: str) -> str:
    if len(value) >= 2 and value[0] == '"' and value[-1] == '"':
        return _COOKIE_UNESCAPE.sub(r"\1", value[1:-1])
    return value


def _parse_set_cookie(raw: str) -> tuple[str, str, dict[str, str]]:
    """解析一条 ``Set-Cookie``：返回 ``(name, value, attributes)``。"""
    parts = [part.strip() for part in raw.split(";") if part.strip()]
    if not parts:
        return "", "", {}
    name, sep, value = parts[0].partition("=")
    if not sep:
        return parts[0].strip(), "", {}
    attrs: dict[str, str] = {}
    for part in parts[1:]:
        key, has_value, attr_value = part.partition("=")
        attrs[key.strip().lower()] = attr_value.strip() if has_value else ""
    return name.strip(), _unquote_cookie(value.strip()), attrs


def _cookie_expired(attrs: dict[str, str]) -> bool:
    max_age = attrs.get("max-age")
    if max_age is not None:
        try:
            if int(max_age) <= 0:
                return True
        except ValueError:
            pass
    expires = attrs.get("expires")
    if expires:
        try:
            when = parsedate_to_datetime(expires)
            if when.tzinfo is None:
                when = when.replace(tzinfo=_datetime.timezone.utc)
            if when <= _datetime.datetime.now(_datetime.timezone.utc):
                return True
        except (TypeError, ValueError):
            pass
    return False


class Response:
    """测试客户端收到的响应对象。

    属性与 ``httpx.Response`` / ``requests.Response`` 的常用部分一致：``status_code``、
    ``headers``（复用 :class:`pyrox.http.Headers`，大小写不敏感、``get_list`` 取多值）、
    ``content``（全部响应字节，流式响应也读完）、``text``、``json()`` 与 ``cookies``。
    """

    def __init__(self, status_code: int, headers: Iterable[tuple[str, str]] = (), content: bytes = b"") -> None:
        self.status_code = status_code
        self.headers = Headers(list(headers))
        self.content = content

    @property
    def text(self) -> str:
        charset = "utf-8"
        content_type = self.headers.get("content-type") or ""
        match = re.search(r"charset=([\w.-]+)", content_type, re.IGNORECASE)
        if match:
            charset = match.group(1)
        try:
            return self.content.decode(charset, errors="replace")
        except LookupError:
            return self.content.decode("utf-8", errors="replace")

    def json(self) -> Any:
        return _json.loads(self.content)

    @property
    def cookies(self) -> dict[str, str]:
        """本响应 ``Set-Cookie`` 设置的 Cookie（``name -> value``）。"""
        out: dict[str, str] = {}
        for raw in self.headers.get_list("set-cookie"):
            name, value, _ = _parse_set_cookie(raw)
            if name:
                out[name] = value
        return out

    @property
    def ok(self) -> bool:
        return 200 <= self.status_code < 400

    def __repr__(self) -> str:
        return f"<pyrox.testing.Response [{self.status_code}]>"


def _quote_url(url: str) -> str:
    """编码路径与查询串中的非 ASCII、空格等字符；已有的 ``%XX`` 保持不变，去掉不发给服务端的 fragment。"""
    parts = urlsplit(url)
    path = quote(parts.path, safe="/%:@!$&'()*+,;=-._~")
    query = quote(parts.query, safe="=&%+/?:@!$'()*,;-._~")
    return urlunsplit((parts.scheme, parts.netloc, path, query, ""))


def _to_config(app_or_config: Any) -> GatewayConfig:
    if isinstance(app_or_config, GatewayConfig):
        return app_or_config
    if isinstance(app_or_config, App):
        # 与引擎从模块读取 app 变量时的转换一致：路由、压缩、CORS、重定向与 Host 校验进入
        # GatewayConfig；App.filters 已经合并到每条路由的 filters 上，不再作为全局过滤器重复传入。
        return GatewayConfig(
            routes=app_or_config.routes,
            compress=app_or_config.compress,
            cors=app_or_config.cors,
            https_redirect=getattr(app_or_config, "https_redirect", None),
            trusted_hosts=getattr(app_or_config, "trusted_hosts", None),
        )
    raise TypeError(f"Client 需要 pyrox.http.App 实例或 GatewayConfig，得到 {type(app_or_config).__name__}")


class Client:
    """进程内 HTTP 测试客户端，对标 FastAPI 的 ``TestClient``。

    ``Client(app)`` 从 ``App`` 实例（或 ``GatewayConfig``）读取路由构造拓扑，不经过配置文件、
    不开端口、不起进程、不注册热重载。每个请求走与真实请求完全相同的分发路径；会话 Cookie
    自动保存并随后续请求发送（与 ``requests.Session`` / ``httpx.Client`` 的语义一致）。

    参数：
        app_or_config: ``pyrox.http.App`` / ``Router`` 实例，或 ``GatewayConfig``。
        base_url: 请求 URL 的前缀与默认 ``Host``，默认 ``http://testserver``。
        config_dir: 解析静态目录相对路径的基准目录；缺省为当前工作目录。
    """

    def __init__(
        self,
        app_or_config: App | GatewayConfig,
        *,
        base_url: str = "http://testserver",
        config_dir: str | os.PathLike[str] | None = None,
    ) -> None:
        config = _to_config(app_or_config)
        core = _engine()
        loop_runner = _get_loop()
        directory = os.fspath(config_dir) if config_dir is not None else os.getcwd()
        self._engine = core.Client(config, directory, loop_runner.loop)
        self._loop = loop_runner
        self.base_url = base_url.rstrip("/")
        # 会话 Cookie：响应里的 Set-Cookie 自动写入，后续请求自动带上。
        self.cookies: dict[str, str] = {}

    # ------------------------------------------------------------------
    # 请求
    # ------------------------------------------------------------------

    def request(
        self,
        method: str,
        path: str,
        *,
        params: Any = None,
        headers: Any = None,
        cookies: Mapping[str, Any] | None = None,
        json: Any = None,
        data: Any = None,
        files: Any = None,
        content: Any = None,
    ) -> Response:
        """分发一个 HTTP 请求并返回 :class:`Response`。

        ``params`` 追加到查询字符串；``json`` 序列化为 JSON 请求体并设置 ``Content-Type``；
        ``data`` 可以是表单字典（urlencoded）或原始字节；``files`` 编码为
        ``multipart/form-data``（可与 ``data`` 的表单字段一起使用）；``content`` 是原始字节。
        ``cookies`` 覆盖本次请求中的同名会话 Cookie；``headers`` 接受字典或 ``(name, value)`` 列表。
        """
        method = method.upper()
        url = self._build_url(path, params)
        pairs = _header_pairs(headers)

        body = b""
        if content is not None:
            if json is not None or data is not None or files is not None:
                raise ValueError("content 不能与 json / data / files 同时使用")
            body = content.encode("utf-8") if isinstance(content, str) else bytes(content)
        elif json is not None:
            if data is not None or files is not None:
                raise ValueError("json 不能与 data / files 同时使用")
            body = dumps_json(json).encode("utf-8")
            _set_default_header(pairs, "Content-Type", "application/json")
        elif files is not None:
            body, content_type = _multipart(data, files)
            _set_default_header(pairs, "Content-Type", content_type)
        elif data is not None:
            if isinstance(data, (bytes, bytearray, memoryview)):
                body = bytes(data)
            elif isinstance(data, str):
                body = data.encode("utf-8")
            elif isinstance(data, Mapping) or isinstance(data, (list, tuple)):
                body = urlencode(_flatten_pairs(data)).encode("utf-8")
                _set_default_header(pairs, "Content-Type", "application/x-www-form-urlencoded")
            elif hasattr(data, "read"):
                chunk = data.read()
                body = chunk.encode("utf-8") if isinstance(chunk, str) else bytes(chunk)
            else:
                raise TypeError(f"无法编码 data：{type(data).__name__}")

        # Host / Content-Length 与真实 HTTP 客户端发出的请求保持一致。
        if not _has_header(pairs, "host"):
            authority = urlsplit(url).netloc
            if authority:
                pairs.append(("Host", authority))
        has_framing = _has_header(pairs, "content-length") or _has_header(pairs, "transfer-encoding")
        if not has_framing:
            if body:
                pairs.append(("Content-Length", str(len(body))))
            elif method in ("POST", "PUT", "PATCH"):
                pairs.append(("Content-Length", "0"))

        # Cookie：会话 Cookie → 本次请求的 cookies → 显式 Cookie 头（后者覆盖同名）。
        cookie_values: dict[str, str] = dict(self.cookies)
        if cookies:
            cookie_values.update({str(k): str(v) for k, v in cookies.items()})
        for raw_cookie in [v for k, v in pairs if k.lower() == "cookie"]:
            for part in raw_cookie.split(";"):
                name, sep, value = part.partition("=")
                if sep:
                    cookie_values[name.strip()] = value.strip()
        if cookie_values:
            pairs = [(k, v) for k, v in pairs if k.lower() != "cookie"]
            pairs.append(("Cookie", "; ".join(f"{k}={v}" for k, v in cookie_values.items())))

        status, response_pairs, body_bytes = self._engine.dispatch(method, url, pairs, body)
        response = Response(status, response_pairs, body_bytes)
        self._save_cookies(response)
        return response

    def get(self, path: str, **kw: Any) -> Response:
        return self.request("GET", path, **kw)

    def post(self, path: str, **kw: Any) -> Response:
        return self.request("POST", path, **kw)

    def put(self, path: str, **kw: Any) -> Response:
        return self.request("PUT", path, **kw)

    def patch(self, path: str, **kw: Any) -> Response:
        return self.request("PATCH", path, **kw)

    def delete(self, path: str, **kw: Any) -> Response:
        return self.request("DELETE", path, **kw)

    def head(self, path: str, **kw: Any) -> Response:
        return self.request("HEAD", path, **kw)

    def options(self, path: str, **kw: Any) -> Response:
        return self.request("OPTIONS", path, **kw)

    def wait_for_background_tasks(self, timeout: float | None = None) -> None:
        """等待 handler 通过 ``BackgroundTasks`` 提交的后台任务完成。

        后台任务在 ``request()`` 返回后继续在事件循环上执行；测试需要断言其副作用时调用本方法。
        ``timeout`` 为 ``None`` 时一直等到没有待处理任务。
        """
        self._loop.wait_for_background_tasks(timeout)

    def __enter__(self) -> "Client":
        return self

    def __exit__(self, *exc: Any) -> None:
        return None

    # ------------------------------------------------------------------
    # 内部
    # ------------------------------------------------------------------

    def _build_url(self, path: str, params: Any) -> str:
        if path.startswith(("http://", "https://")):
            url = path
        else:
            url = f"{self.base_url}/{path.lstrip('/')}"
        if params:
            query = urlencode(_flatten_pairs(params))
            if query:
                url = f"{url}&{query}" if "?" in url else f"{url}?{query}"
        return _quote_url(url)

    def _save_cookies(self, response: Response) -> None:
        for raw in response.headers.get_list("set-cookie"):
            name, value, attrs = _parse_set_cookie(raw)
            if not name:
                continue
            if _cookie_expired(attrs):
                self.cookies.pop(name, None)
            else:
                self.cookies[name] = value