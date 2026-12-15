"""对标 FastAPI / Starlette 第六批：真实引擎上的验收测试。

需要已安装的 ``pyrox_core``；没有安装时整个文件跳过。用 ``pyrox.testing.Client`` 验证
``Request.auth``、``Router(dependencies=)``、``HTTPSRedirectLayer``、``TrustedHostLayer``；
再启动真实的 ``python -m pyrox`` 进程验证 WebSocketException 关闭码、转发到远程上游的
请求头修改、HTTPS 重定向与 Host 校验（curl / 真实 HTTP 客户端语义）。
"""

import base64
import json
import os
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Annotated

import pytest

pyrox_core = pytest.importorskip("pyrox_core")

from pyrox.http import (  # noqa: E402
    App,
    Depends,
    HTTPSRedirectLayer,
    Request,
    Router,
    TrustedHostLayer,
    WebSocket,
    WebSocketException,
    status,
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


# ---------------------------------------------------------------------------
# Client（进程内）测试
# ---------------------------------------------------------------------------


def _basic_header(username: str, password: str, scheme: str = "Basic") -> dict[str, str]:
    token = base64.b64encode(f"{username}:{password}".encode()).decode()
    return {"Authorization": f"{scheme} {token}"}


def test_request_auth_basic_via_client():
    app = App()

    @app.get("/auth")
    async def auth(req: Request):
        creds = req.auth
        return {"auth": list(creds) if creds is not None else None}

    client = Client(app)
    assert client.get("/auth", headers=_basic_header("user", "pass")).json() == {"auth": ["user", "pass"]}
    # scheme 大小写不敏感；密码里可以包含冒号。
    assert client.get("/auth", headers=_basic_header("user", "pa:ss", "basic")).json() == {"auth": ["user", "pa:ss"]}
    assert client.get("/auth").json() == {"auth": None}
    assert client.get("/auth", headers={"Authorization": "Bearer token"}).json() == {"auth": None}
    assert client.get("/auth", headers={"Authorization": "Basic !!!"}).json() == {"auth": None}
    no_colon = base64.b64encode(b"username").decode()
    assert client.get("/auth", headers={"Authorization": f"Basic {no_colon}"}).json() == {"auth": None}


def test_router_dependencies_via_client():
    events: list[str] = []

    async def guard():
        events.append("guard")

    async def own():
        events.append("own")

    async def outer():
        events.append("outer")

    async def param_dep() -> str:
        events.append("param")
        return "v"

    router = Router(dependencies=[Depends(guard)])

    @router.get("/users", dependencies=[Depends(own)])
    async def users(value: Annotated[str, Depends(param_dep)]):
        return {"events": list(events), "value": value}

    app = App()
    app.include(router, prefix="/api", dependencies=[Depends(outer)])
    client = Client(app)
    r = client.get("/api/users")
    assert r.status_code == 200, r.text
    assert r.json() == {"events": ["guard", "own", "outer", "param"], "value": "v"}

    # 重复 include 同一个 router（相同 prefix）不重复追加路由/依赖。
    app.include(router, prefix="/api", dependencies=[Depends(outer)])
    assert len(app.routes) == 1
    events.clear()
    assert client.get("/api/users").status_code == 200
    assert events == ["guard", "own", "outer", "param"]

    # App(dependencies=[...]) 对直接注册的路由生效。
    app2 = App(dependencies=[Depends(outer)])

    @app2.get("/x")
    async def x():
        return {"events": list(events)}

    client2 = Client(app2)
    events.clear()
    assert client2.get("/x").json() == {"events": ["outer"]}


def test_https_redirect_layer_via_client():
    app = App(https_redirect=HTTPSRedirectLayer())

    @app.get("/api/x")
    async def x(name: str = "world"):
        return {"message": f"hello, {name}"}

    client = Client(app)
    r = client.get("/api/x?name=pyrox")
    assert r.status_code == 301
    assert r.headers.get("location") == "https://testserver/api/x?name=pyrox"
    assert client.head("/api/x").status_code == 301

    r = client.get("/api/x", headers={"X-Forwarded-Proto": "https"})
    assert r.status_code == 200 and r.json() == {"message": "hello, world"}
    r = client.get("/api/x", headers={"X-Forwarded-Proto": "http"})
    assert r.status_code == 301
    # URI scheme 本身是 https 时也放行。
    assert Client(app, base_url="https://testserver").get("/api/x").status_code == 200

    # 不开启时行为不变。
    plain = App()

    @plain.get("/api/x")
    async def x2():
        return {"ok": True}

    assert Client(plain).get("/api/x").status_code == 200


def test_trusted_host_layer_via_client():
    def make_app(**kwargs):
        app = App(**kwargs)

        @app.get("/ping")
        async def ping():
            return {"pong": True}

        return app

    app = make_app(trusted_hosts=TrustedHostLayer(allowed_hosts=["api.example.com", "*.example.com"]))
    client = Client(app, base_url="http://api.example.com")
    assert client.get("/ping").status_code == 200
    assert client.get("/ping", headers={"Host": "api.example.com:8080"}).status_code == 200
    assert client.get("/ping", headers={"Host": "a.example.com"}).status_code == 200
    assert client.get("/ping", headers={"Host": "evil.com"}).status_code == 400
    assert client.get("/ping", headers={"Host": "example.com"}).status_code == 400
    assert client.get("/ping", headers={"Host": "a.b.example.com"}).status_code == 400

    # TrustedHostLayer() 默认 ["*"] 允许全部；不开启时也不校验。
    assert Client(make_app(trusted_hosts=TrustedHostLayer())).get("/ping", headers={"Host": "evil.com"}).status_code == 200
    assert Client(make_app()).get("/ping", headers={"Host": "evil.com"}).status_code == 200


def test_https_redirect_runs_before_trusted_host():
    app = App(
        https_redirect=HTTPSRedirectLayer(),
        trusted_hosts=TrustedHostLayer(allowed_hosts=["api.example.com"]),
    )

    @app.get("/p")
    async def p():
        return {"ok": True}

    client = Client(app, base_url="http://api.example.com")
    # 非 HTTPS：即使 Host 不在白名单也先重定向（重定向在外层）。
    r = client.get("/p", headers={"Host": "evil.com"})
    assert r.status_code == 301
    assert r.headers.get("location") == "https://evil.com/p"
    # 已是 HTTPS（X-Forwarded-Proto）才进入 Host 校验。
    r = client.get("/p", headers={"Host": "evil.com", "X-Forwarded-Proto": "https"})
    assert r.status_code == 400
    r = client.get("/p", headers={"Host": "api.example.com", "X-Forwarded-Proto": "https"})
    assert r.status_code == 200 and r.json() == {"ok": True}


# ---------------------------------------------------------------------------
# 真实服务端到端测试（python -m pyrox + 真实 HTTP / WebSocket 客户端）
# ---------------------------------------------------------------------------


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect())


def _http_request(url: str, headers: dict[str, str] | None = None):
    """发一个不自动跟随重定向的 HTTP 请求；4xx/5xx 也作为返回值返回。"""
    request = urllib.request.Request(url, headers=headers or {})
    try:
        with _OPENER.open(request, timeout=5) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.headers, exc.read()


def _pyrox_env() -> dict[str, str]:
    env = os.environ.copy()
    paths = [p for p in sys.path if p]
    if env.get("PYTHONPATH"):
        paths.append(env["PYTHONPATH"])
    env["PYTHONPATH"] = os.pathsep.join(paths)
    return env


def _start_pyrox(project: Path, port: int) -> subprocess.Popen[str]:
    return subprocess.Popen(
        [sys.executable, "-m", "pyrox", str(project), "--listen", f"127.0.0.1:{port}"],
        env=_pyrox_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )


def _stop_process(proc: subprocess.Popen[str]) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    if proc.stdout:
        proc.stdout.close()


def _wait_ready(port: int, path: str, headers: dict[str, str] | None = None) -> None:
    deadline = time.time() + 10
    last: object = None
    while time.time() < deadline:
        try:
            code, _, _ = _http_request(f"http://127.0.0.1:{port}{path}", headers)
            last = code
            if code == 200:
                return
        except Exception as exc:  # 连接失败（服务还没起来）
            last = exc
        time.sleep(0.05)
    raise AssertionError(f"pyrox 服务未能在 10s 内就绪: {last}")


class _UpstreamHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps(
            {
                "path": self.path,
                "host": self.headers.get("Host"),
                "x_request_id": self.headers.get("X-Request-Id"),
                "cookie": self.headers.get("Cookie"),
            }
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


PROJECT_A_CONFIG = '''\
from pyrox.http import Filter, GatewayConfig, Node, Request, Route, Upstream, WebSocket, WebSocketException, status


class SignFilter:
    async def rewrite(self, ctx):
        ctx["set_headers"]["X-Request-Id"] = "abc"
        ctx["set_headers"]["Host"] = "override.example"
        ctx["del_headers"].append("Cookie")


async def local_handler(req: Request):
    return {"path": req.path, "headers": req.headers.multi_items(), "cookie": req.headers.get("cookie")}


async def ws_ok(socket: WebSocket):
    await socket.accept()


async def ws_after(socket: WebSocket):
    await socket.accept()
    raise WebSocketException(status.WS_1008_POLICY_VIOLATION, "denied")


async def ws_before(socket: WebSocket):
    raise WebSocketException(status.WS_1008_POLICY_VIOLATION, "before")


CONFIG = GatewayConfig(routes=[
    Route(
        path="/api/remote",
        methods=["GET"],
        upstream=Upstream.remote(nodes=[Node(addr="127.0.0.1:__UPSTREAM_PORT__")]),
        filters=[Filter(obj=SignFilter())],
    ),
    Route(
        path="/api/local",
        methods=["GET"],
        upstream=Upstream.local(handler=local_handler),
        filters=[Filter(obj=SignFilter())],
    ),
    Route(path="/ws/ok", methods=["GET"], upstream=Upstream.websocket(ws_ok)),
    Route(path="/ws/after", methods=["GET"], upstream=Upstream.websocket(ws_after)),
    Route(path="/ws/before", methods=["GET"], upstream=Upstream.websocket(ws_before)),
])
'''

PROJECT_B_HANDLERS = '''\
from pyrox.http import App, HTTPSRedirectLayer, TrustedHostLayer

app = App(
    https_redirect=HTTPSRedirectLayer(),
    trusted_hosts=TrustedHostLayer(allowed_hosts=["api.example.com", "*.example.com"]),
)


@app.get("/api/hello")
async def hello(name: str = "world"):
    return {"message": f"hello, {name}"}
'''


def _recv_exact(sock: socket.socket, buf: bytes, n: int) -> tuple[bytes, bytes]:
    while len(buf) < n:
        chunk = sock.recv(4096)
        if not chunk:
            raise EOFError("connection closed")
        buf += chunk
    return buf[:n], buf[n:]


def _ws_close(port: int, path: str) -> tuple[str, int, int | None, str]:
    """最小 WebSocket 客户端：完成握手并读取第一帧（应为 Close），返回 (状态行, opcode, code, reason)。"""
    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    try:
        key = base64.b64encode(os.urandom(16)).decode()
        sock.sendall(
            (
                f"GET {path} HTTP/1.1\r\n"
                f"Host: 127.0.0.1:{port}\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Key: {key}\r\n"
                "Sec-WebSocket-Version: 13\r\n\r\n"
            ).encode()
        )
        data = b""
        while b"\r\n\r\n" not in data:
            chunk = sock.recv(4096)
            if not chunk:
                break
            data += chunk
        head, _, buf = data.partition(b"\r\n\r\n")
        status_line = head.split(b"\r\n")[0].decode()
        header, buf = _recv_exact(sock, buf, 2)
        opcode = header[0] & 0x0F
        length = header[1] & 0x7F
        if length == 126:
            ext, buf = _recv_exact(sock, buf, 2)
            length = struct.unpack("!H", ext)[0]
        elif length == 127:
            ext, buf = _recv_exact(sock, buf, 8)
            length = struct.unpack("!Q", ext)[0]
        payload, _ = _recv_exact(sock, buf, length)
        if len(payload) >= 2:
            code = struct.unpack("!H", payload[:2])[0]
            reason = payload[2:].decode()
        else:
            code, reason = None, ""
        return status_line, opcode, code, reason
    finally:
        sock.close()


@pytest.fixture(scope="module")
def e2e(tmp_path_factory):
    root = tmp_path_factory.mktemp("pyrox-batch6")

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), _UpstreamHandler)
    upstream_port = upstream.server_address[1]
    threading.Thread(target=upstream.serve_forever, daemon=True).start()

    project_a = root / "a"
    (project_a / "app" / "config").mkdir(parents=True)
    (project_a / "app" / "__init__.py").write_text("", encoding="utf-8")
    (project_a / "app" / "config" / "gateway_config.py").write_text(
        PROJECT_A_CONFIG.replace("__UPSTREAM_PORT__", str(upstream_port)), encoding="utf-8"
    )

    project_b = root / "b"
    (project_b / "app" / "handlers").mkdir(parents=True)
    (project_b / "app" / "__init__.py").write_text("", encoding="utf-8")
    (project_b / "app" / "handlers" / "__init__.py").write_text(PROJECT_B_HANDLERS, encoding="utf-8")

    port_a, port_b = _free_port(), _free_port()
    proc_a = _start_pyrox(project_a, port_a)
    proc_b = _start_pyrox(project_b, port_b)
    try:
        _wait_ready(port_a, "/api/local")
        _wait_ready(port_b, "/api/hello", {"Host": "api.example.com", "X-Forwarded-Proto": "https"})
        yield {"port_a": port_a, "port_b": port_b}
    finally:
        _stop_process(proc_a)
        _stop_process(proc_b)
        upstream.shutdown()
        upstream.server_close()


def test_forwarded_request_headers_apply_only_to_remote_upstream(e2e):
    port = e2e["port_a"]
    code, _, body = _http_request(
        f"http://127.0.0.1:{port}/api/remote",
        {"Cookie": "sid=secret", "X-Internal": "keep"},
    )
    assert code == 200
    seen = json.loads(body)
    assert seen["host"] == "override.example"  # set_headers["Host"] 覆盖 pass_host 的设置
    assert seen["x_request_id"] == "abc"
    assert seen["cookie"] is None  # del_headers 删除了 Cookie

    # 本地 handler 看到的仍是原始请求头。
    code, _, body = _http_request(f"http://127.0.0.1:{port}/api/local", {"Cookie": "sid=secret"})
    assert code == 200
    local = json.loads(body)
    assert local["cookie"] == "sid=secret"
    headers = {k.lower(): v for k, v in local["headers"]}
    assert headers.get("host", "").startswith("127.0.0.1:")
    assert "x-request-id" not in headers


def test_websocket_exception_close_codes(e2e):
    port = e2e["port_a"]

    # handler 正常返回：发送 Close 1000。
    status_line, opcode, code, reason = _ws_close(port, "/ws/ok")
    assert "101" in status_line
    assert opcode == 8 and code == 1000 and reason == ""

    # accept() 之后抛出 WebSocketException(1008, "denied")：以给定 code/reason 关闭。
    status_line, opcode, code, reason = _ws_close(port, "/ws/after")
    assert "101" in status_line
    assert opcode == 8 and code == 1008 and reason == "denied"

    # accept() 之前抛出：pyrox 握手已在 handler 前完成，立即以 1002（协议错误）关闭。
    status_line, opcode, code, reason = _ws_close(port, "/ws/before")
    assert "101" in status_line
    assert opcode == 8 and code == 1002 and reason == ""


def test_real_server_https_redirect_and_trusted_host(e2e):
    port = e2e["port_b"]
    url = f"http://127.0.0.1:{port}/api/hello?name=x"

    code, headers, _ = _http_request(url, {"Host": "api.example.com"})
    assert code == 301
    assert headers.get("Location") == "https://api.example.com/api/hello?name=x"

    code, _, body = _http_request(url, {"Host": "api.example.com", "X-Forwarded-Proto": "https"})
    assert code == 200 and json.loads(body) == {"message": "hello, x"}

    # 已是 HTTPS（X-Forwarded-Proto）才校验 Host：不在白名单返回 400。
    code, _, _ = _http_request(
        f"http://127.0.0.1:{port}/api/hello",
        {"Host": "evil.com", "X-Forwarded-Proto": "https"},
    )
    assert code == 400
    code, _, _ = _http_request(
        f"http://127.0.0.1:{port}/api/hello",
        {"Host": "a.example.com", "X-Forwarded-Proto": "https"},
    )
    assert code == 200
    code, _, _ = _http_request(
        f"http://127.0.0.1:{port}/api/hello",
        {"Host": "a.b.example.com", "X-Forwarded-Proto": "https"},
    )
    assert code == 400