"""``pyrox.testing.Client`` 在真实引擎上的测试。

需要已安装的 Rust 扩展 ``pyrox_core``（pyrox-core 的 wheel）；没有安装时整个文件跳过。
覆盖验收标准：基本请求、过滤器、依赖、response_model、异常处理器、Cookie 会话、multipart、
流式响应、静态文件、后台任务、WebSocket / remote 的 NotImplementedError、100 请求 < 1s，
以及与真实引擎（``python -m pyrox`` 启动的进程 + HTTP 请求）的响应一致性对照。
"""

import asyncio
import importlib.util
import os
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Annotated

import pytest

pyrox_core = pytest.importorskip("pyrox_core")

from pydantic import BaseModel  # noqa: E402

from pyrox.http import (  # noqa: E402
    App,
    BackgroundTasks,
    Cookie,
    Depends,
    File,
    FileResponse,
    Form,
    GatewayConfig,
    Header,
    HTTPException,
    JSONResponse,
    Node,
    Query,
    Route,
    StaticFiles,
    StreamingResponse,
    UploadFile,
    Upstream,
    WebSocket,
)
from pyrox.testing import Client  # noqa: E402

_MISSING = object()


@pytest.fixture(autouse=True)
def _restore_pyrox_host():
    """``Client`` 构造会向 ``sys.modules`` 注入宿主模块 ``pyrox_host``；测试结束后恢复，
    避免污染依赖“没有宿主模块”的其它单测（如 ``test_signature.py`` 里的部分用例）。"""
    previous = sys.modules.get("pyrox_host", _MISSING)
    yield
    if previous is _MISSING:
        sys.modules.pop("pyrox_host", None)
    else:
        sys.modules["pyrox_host"] = previous  # type: ignore[assignment]


EVENTS: list[str] = []


class ItemOut(BaseModel):
    name: str


def build_app(workdir: Path) -> App:
    class GateFilter:
        priority = 10

        async def access(self, ctx):
            if ctx["path"] == "/api/protected" and ctx["headers"].get("x-token") != "good":
                return JSONResponse({"error": "denied"}, status_code=401, headers={"X-Reason": "token"})

        async def header_filter(self, ctx):
            ctx["response_headers"]["X-Filtered"] = "yes"

    class NotFound(Exception):
        pass

    async def resource_dep():
        EVENTS.append("dep:open")
        try:
            yield {"id": 7}
        finally:
            EVENTS.append("dep:close")

    async def value_dep() -> str:
        return "value"

    app = App(filters=[GateFilter()])

    @app.get("/api/hello")
    async def hello(name: str = "world") -> dict:
        return {"message": f"hello, {name}"}

    @app.get("/api/protected")
    async def protected() -> dict:
        return {"ok": True}

    @app.get("/api/tags")
    async def tags(tags: Annotated[list[str], Query()] = []) -> dict:
        return {"tags": tags}

    @app.get("/api/headers")
    async def headers(
        x_token: Annotated[str | None, Header(alias="X-Token")] = None,
        x_tags: Annotated[list[str], Header()] = [],
    ) -> dict:
        return {"token": x_token, "tags": x_tags}

    @app.get("/api/items", response_model=ItemOut)
    async def items() -> dict:
        return {"name": "widget", "secret": "hidden"}

    @app.get("/api/dep", dependencies=[Depends(resource_dep)])
    async def dep_route(value: Annotated[str, Depends(value_dep)]) -> dict:
        return {"value": value}

    @app.exception_handler(NotFound)
    async def not_found_handler(exc: NotFound) -> JSONResponse:
        return JSONResponse({"error": "not_found", "detail": str(exc)}, status_code=404)

    @app.get("/api/boom")
    async def boom():
        raise NotFound("gone")

    @app.get("/api/auth")
    async def auth():
        raise HTTPException(401, "denied", headers={"WWW-Authenticate": "Bearer"})

    @app.post("/api/login")
    async def login() -> JSONResponse:
        resp = JSONResponse({"ok": True})
        resp.set_cookie("xmj_session", "tok-1", httponly=True)
        return resp

    @app.post("/api/logout")
    async def logout() -> JSONResponse:
        resp = JSONResponse({"ok": True})
        resp.delete_cookie("xmj_session")
        return resp

    @app.get("/api/me")
    async def me(
        session: Annotated[str, Cookie(alias="xmj_session")] = "",
    ) -> dict:
        return {"session": session}

    @app.post("/api/upload")
    async def upload(file: UploadFile = File(...), note: Annotated[str, Form()] = "") -> dict:
        data = await file.read()
        return {"filename": file.filename, "content": data.decode(), "note": note}

    @app.post("/api/uploads")
    async def uploads(photos: Annotated[list[UploadFile], File()] = []) -> dict:
        return {"files": [[photo.filename, (await photo.read()).decode()] for photo in photos]}

    @app.get("/api/stream")
    async def stream():
        async def gen():
            yield b"chunk-1"
            await asyncio.sleep(0.01)
            yield "chunk-2"

        return StreamingResponse(gen(), media_type="text/plain")

    @app.get("/api/file")
    async def file_route():
        return FileResponse(workdir / "hello.txt", filename="hello.txt")

    @app.post("/api/notify")
    async def notify(tasks: BackgroundTasks) -> dict:
        async def work():
            await asyncio.sleep(0.02)
            EVENTS.append("bg:done")

        tasks.add_task(work)
        return {"queued": True}

    app.mount("/static", StaticFiles(directory="static"), name="static")

    @app.websocket("/ws/{room}")
    async def ws(socket: WebSocket):
        pass

    return app


@pytest.fixture(scope="module")
def workdir(tmp_path_factory):
    directory = tmp_path_factory.mktemp("pyrox-client")
    (directory / "static").mkdir()
    (directory / "static" / "a.txt").write_text("static-content", encoding="utf-8")
    (directory / "hello.txt").write_text("file-content", encoding="utf-8")
    return directory


@pytest.fixture(scope="module")
def test_app(workdir):
    return build_app(workdir)


@pytest.fixture
def client(test_app, workdir):
    return Client(test_app, config_dir=workdir)


# ---------------------------------------------------------------------------
# 验收标准
# ---------------------------------------------------------------------------


def test_hello_acceptance(client):
    r = client.get("/api/hello?name=x")
    assert r.status_code == 200, r.text
    assert r.json() == {"message": "hello, x"}
    assert r.headers.get("content-type") == "application/json"
    assert r.text == '{"message": "hello, x"}'
    assert r.headers.multi_items()


def test_filters_dependencies_response_model_and_exception_handlers(client):
    # 过滤器：header_filter 注入响应头；access 短路
    r = client.get("/api/hello")
    assert r.status_code == 200
    assert r.headers.get("X-Filtered") == "yes"
    assert r.headers.get("x-filtered") == "yes"

    r = client.get("/api/protected", headers={"X-Token": "bad"})
    assert r.status_code == 401
    assert r.json() == {"error": "denied"}
    assert r.headers.get("x-reason") == "token"

    r = client.get("/api/protected", headers={"X-Token": "good"})
    assert r.status_code == 200
    assert r.headers.get("X-Filtered") == "yes"

    # 查询参数列表与请求头列表
    r = client.get("/api/tags", params={"tags": ["a", "b"]})
    assert r.json() == {"tags": ["a", "b"]}
    r = client.get(
        "/api/headers",
        headers=[("X-Token", "tok"), ("X-Tags", "a"), ("X-Tags", "b, c")],
    )
    assert r.json() == {"token": "tok", "tags": ["a", "b", "c"]}

    # response_model 校验并过滤多余字段
    r = client.get("/api/items")
    assert r.status_code == 200
    assert r.json() == {"name": "widget"}

    # 依赖注入与 yield 依赖清理（路由级依赖在响应前清理）
    EVENTS.clear()
    r = client.get("/api/dep")
    assert r.status_code == 200
    assert r.json() == {"value": "value"}
    assert EVENTS == ["dep:open", "dep:close"]

    # 异常处理器（异常类）与 HTTPException(headers)
    r = client.get("/api/boom")
    assert r.status_code == 404
    assert r.json() == {"error": "not_found", "detail": "gone"}

    r = client.get("/api/auth")
    assert r.status_code == 401
    assert r.headers.get("WWW-Authenticate") == "Bearer"
    assert r.headers.get("content-type") == "application/json"


def test_session_cookies_saved_and_sent(client):
    r = client.post("/api/login", json={"phone": "139000000", "password": "xmj123456"})
    assert r.status_code == 200
    assert r.cookies == {"xmj_session": "tok-1"}
    assert client.cookies == {"xmj_session": "tok-1"}

    r = client.get("/api/me")
    assert r.json() == {"session": "tok-1"}

    # 本次请求的 cookies 覆盖同名会话 Cookie
    r = client.get("/api/me", cookies={"xmj_session": "override"})
    assert r.json() == {"session": "override"}

    # delete_cookie：从会话 Cookie 中移除
    r = client.post("/api/logout")
    assert r.status_code == 200
    assert "xmj_session" not in client.cookies
    r = client.get("/api/me")
    assert r.json() == {"session": ""}


def test_multiple_set_cookie_headers_are_preserved():
    """没有 header_filter 时多条 Set-Cookie 都保留，并全部进入会话 Cookie。"""
    app = App()

    @app.post("/login")
    async def login() -> JSONResponse:
        resp = JSONResponse({"ok": True})
        resp.set_cookie("a", "1")
        resp.set_cookie("b", "2")
        return resp

    client = Client(app)
    r = client.post("/login")
    assert r.cookies == {"a": "1", "b": "2"}
    assert len(r.headers.get_list("set-cookie")) == 2
    assert client.cookies == {"a": "1", "b": "2"}


def test_multipart_upload(client):
    r = client.post("/api/upload", files={"file": ("a.txt", b"abc")}, data={"note": "hello"})
    assert r.status_code == 200, r.text
    assert r.json() == {"filename": "a.txt", "content": "abc", "note": "hello"}

    # 同名字段多个文件
    r = client.post(
        "/api/uploads",
        files=[("photos", ("a.png", b"aaa")), ("photos", ("b.png", b"bbb"))],
    )
    assert r.status_code == 200, r.text
    assert r.json() == {"files": [["a.png", "aaa"], ["b.png", "bbb"]]}

    # 支持 (filename, content, content_type) 与文件对象
    import io

    r = client.post("/api/upload", files={"file": ("c.bin", io.BytesIO(b"ccc"), "application/octet-stream")})
    assert r.status_code == 200, r.text
    assert r.json() == {"filename": "c.bin", "content": "ccc", "note": ""}


def test_streaming_and_file_response(client):
    r = client.get("/api/stream")
    assert r.status_code == 200
    assert r.content == b"chunk-1chunk-2"
    assert r.text == "chunk-1chunk-2"
    assert r.headers.get("content-type") == "text/plain"

    r = client.get("/api/file")
    assert r.status_code == 200
    assert r.content == b"file-content"
    assert r.headers.get("content-disposition") == 'attachment; filename="hello.txt"'


def test_static_files(client):
    r = client.get("/static/a.txt")
    assert r.status_code == 200
    assert r.text == "static-content"
    assert client.get("/static/missing.txt").status_code == 404


def test_background_tasks_keep_running_after_response(client):
    EVENTS.clear()
    r = client.post("/api/notify")
    assert r.status_code == 200
    assert r.json() == {"queued": True}

    # 请求返回后任务继续在后台事件循环上执行。
    deadline = time.time() + 2
    while "bg:done" not in EVENTS and time.time() < deadline:
        time.sleep(0.01)
    assert "bg:done" in EVENTS

    EVENTS.clear()
    client.post("/api/notify")
    client.wait_for_background_tasks(timeout=2)
    assert "bg:done" in EVENTS


def test_not_found_and_method_not_allowed(client):
    assert client.get("/no/such/route").status_code == 404
    assert client.post("/api/hello").status_code == 405


def test_websocket_raises_not_implemented(client):
    with pytest.raises(NotImplementedError):
        client.get("/ws/room-1")


def test_remote_upstream_raises_not_implemented():
    config = GatewayConfig(
        routes=[Route(path="/remote", upstream=Upstream.remote(nodes=[Node(addr="127.0.0.1:9")]))]
    )
    client = Client(config)
    with pytest.raises(NotImplementedError):
        client.get("/remote")


def test_client_from_gateway_config_and_cors_and_compression():
    app = App(compress=True)

    @app.get("/api/big")
    async def big() -> dict:
        return {"data": "x" * 5000}

    client = Client(GatewayConfig(routes=app.routes, compress=app.compress, cors=None))
    r = client.get("/api/big")
    assert r.status_code == 200
    assert "content-encoding" not in r.headers
    r = client.get("/api/big", headers={"Accept-Encoding": "gzip"})
    assert r.headers.get("content-encoding") == "gzip"
    import gzip

    assert b"x" * 5000 in gzip.decompress(r.content)

    from pyrox.http import CorsLayer

    cors_app = App(
        cors=CorsLayer(
            allow_origins=["https://example.com"],
            allow_credentials=True,
            allow_methods=["GET"],
            allow_headers=["X-Token"],
        )
    )

    @cors_app.get("/c")
    async def c_route() -> dict:
        return {"ok": True}

    c = Client(cors_app)
    r = c.options(
        "/c",
        headers={"Origin": "https://example.com", "Access-Control-Request-Method": "GET", "Access-Control-Request-Headers": "X-Token"},
    )
    assert r.status_code < 300
    assert r.headers.get("access-control-allow-origin") == "https://example.com"
    r = c.get("/c", headers={"Origin": "https://example.com"})
    assert r.headers.get("access-control-allow-origin") == "https://example.com"
    assert r.json() == {"ok": True}


def test_100_requests_under_one_second(client):
    started = time.perf_counter()
    for _ in range(100):
        r = client.get("/api/hello?name=x")
        assert r.status_code == 200
    elapsed = time.perf_counter() - started
    assert elapsed < 1.0, f"100 个请求耗时 {elapsed:.3f}s，超过 1s"


# ---------------------------------------------------------------------------
# 与真实引擎的一致性：同一组 handler，Client 与真实 HTTP 服务的结果相同
# ---------------------------------------------------------------------------

HANDLERS_SOURCE = '''\
import asyncio
from typing import Annotated

from pydantic import BaseModel

from pyrox.http import (
    App, Cookie, File, Form, HTTPException, JSONResponse, StreamingResponse, UploadFile,
)


class ItemOut(BaseModel):
    name: str


class NotFound(Exception):
    pass


class HeaderFilter:
    priority = 5

    async def access(self, ctx):
        if ctx["path"] == "/api/protected" and ctx["headers"].get("x-token") != "good":
            return JSONResponse({"error": "denied"}, status_code=401, headers={"X-Reason": "token"})

    async def header_filter(self, ctx):
        ctx["response_headers"]["X-Filtered"] = "yes"


app = App(filters=[HeaderFilter()])


@app.get("/api/hello")
async def hello(name: str = "world") -> dict:
    return {"message": f"hello, {name}"}


@app.get("/api/protected")
async def protected() -> dict:
    return {"ok": True}


@app.get("/api/items", response_model=ItemOut)
async def items() -> dict:
    return {"name": "widget", "secret": "hidden"}


@app.exception_handler(NotFound)
async def not_found(exc: NotFound) -> JSONResponse:
    return JSONResponse({"error": "not_found", "detail": str(exc)}, status_code=404)


@app.get("/api/boom")
async def boom():
    raise NotFound("gone")


@app.get("/api/missing")
async def missing():
    raise HTTPException(404, "nope", headers={"WWW-Authenticate": "Bearer"})


@app.post("/api/upload")
async def upload(file: UploadFile = File(...), note: Annotated[str, Form()] = "") -> dict:
    content = await file.read()
    return {"filename": file.filename, "content": content.decode(), "note": note}


@app.get("/api/stream")
async def stream():
    async def gen():
        yield b"part1-"
        await asyncio.sleep(0.01)
        yield b"part2"

    return StreamingResponse(gen(), media_type="text/plain")


@app.post("/api/login")
async def login() -> JSONResponse:
    resp = JSONResponse({"ok": True})
    resp.set_cookie("session", "abc123", httponly=True)
    return resp


@app.get("/api/me")
async def me(session: Annotated[str, Cookie()] = "") -> dict:
    return {"session": session}
'''


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _http_request(base_url: str, method: str, path: str, headers: dict[str, str] | None = None, body: bytes | None = None):
    request = urllib.request.Request(base_url + path, data=body, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.headers, exc.read()


@pytest.fixture(scope="module")
def parity(tmp_path_factory):
    root = tmp_path_factory.mktemp("pyrox-parity")
    handlers_dir = root / "app" / "handlers"
    handlers_dir.mkdir(parents=True)
    (root / "app" / "__init__.py").write_text("", encoding="utf-8")
    handlers_path = handlers_dir / "__init__.py"
    handlers_path.write_text(HANDLERS_SOURCE, encoding="utf-8")

    port = _free_port()
    env = os.environ.copy()
    paths = [p for p in sys.path if p]
    if env.get("PYTHONPATH"):
        paths.append(env["PYTHONPATH"])
    env["PYTHONPATH"] = os.pathsep.join(paths)
    process = subprocess.Popen(
        [sys.executable, "-m", "pyrox", str(root), "--listen", f"127.0.0.1:{port}"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    base_url = f"http://127.0.0.1:{port}"
    deadline = time.time() + 10
    ready = False
    while time.time() < deadline:
        if process.poll() is not None:
            break
        try:
            with urllib.request.urlopen(f"{base_url}/api/hello", timeout=0.5) as response:
                response.read()
            ready = True
            break
        except Exception:
            time.sleep(0.05)
    if not ready:
        process.kill()
        output = process.stdout.read() if process.stdout else ""
        pytest.fail(f"真实引擎未能在 10s 内就绪:\n{output}")

    spec = importlib.util.spec_from_file_location("pyrox_parity_handlers", handlers_path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)

    yield {"base_url": base_url, "app": module.app}
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)
    if process.stdout:
        process.stdout.close()


def test_client_matches_real_engine(parity):
    base_url = parity["base_url"]
    client = Client(parity["app"])

    import pyrox.testing as testing

    multipart_body, multipart_type = testing._multipart({"note": "parity"}, {"file": ("a.txt", b"abc")})
    requests = [
        ("GET", "/api/hello?name=pyrox", {}, None),
        ("GET", "/api/protected", {"X-Token": "bad"}, None),
        ("GET", "/api/protected", {"X-Token": "good"}, None),
        ("GET", "/api/items", {}, None),
        ("GET", "/api/boom", {}, None),
        ("GET", "/api/missing", {}, None),
        ("GET", "/api/stream", {}, None),
        ("POST", "/api/upload", {"Content-Type": multipart_type}, multipart_body),
        ("POST", "/api/hello", {}, None),
        ("GET", "/no/such/route", {}, None),
    ]
    watched = ("content-type", "x-filtered", "x-reason", "www-authenticate")
    for method, path, headers, body in requests:
        local = client.request(method, path, headers=headers, content=body)
        remote_status, remote_headers, remote_body = _http_request(base_url, method, path, headers, body)
        assert local.status_code == remote_status, (method, path)
        assert local.content == remote_body, (method, path, local.text, remote_body)
        for name in watched:
            assert local.headers.get(name) == remote_headers.get(name), (method, path, name, local.headers.multi_items(), list(remote_headers.items()))

    # Cookie：登录 → 会话 Cookie 自动带上，真实服务用显式 Cookie 头对比
    local_login = client.post("/api/login")
    remote_login_status, remote_login_headers, remote_login_body = _http_request(base_url, "POST", "/api/login")
    assert local_login.status_code == remote_login_status == 200
    assert local_login.content == remote_login_body
    assert "session=abc123" in (local_login.headers.get("set-cookie") or "")
    assert "session=abc123" in (remote_login_headers.get("set-cookie") or "")

    local_me = client.get("/api/me")
    remote_me_status, _, remote_me_body = _http_request(base_url, "GET", "/api/me", headers={"Cookie": "session=abc123"})
    assert local_me.status_code == remote_me_status == 200
    assert local_me.content == remote_me_body
    assert local_me.json() == {"session": "abc123"}