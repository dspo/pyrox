"""``pyrox.testing`` 的单元测试：不依赖 Rust 引擎。

用一个假的引擎对象记录 ``Client`` 编码出的请求（URL、头、请求体）并预先放入响应，
覆盖参数编码、Cookie 会话、multipart、Response 解析等 Python 侧逻辑。
真实引擎上的行为见 ``test_testing_client_engine.py``。
"""

from __future__ import annotations

import json
import sys
from typing import Any

import pytest

from pyrox.http import App, GatewayConfig, Headers
import pyrox.testing as testing
from pyrox.testing import Client, Response


def make_app() -> App:
    app = App()

    @app.get("/api/x")
    async def x() -> dict:
        return {"ok": True}

    return app


class FakeLoopRunner:
    def __init__(self) -> None:
        self.loop = object()
        self.wait_calls: list[float | None] = []

    def wait_for_background_tasks(self, timeout: float | None = None) -> None:
        self.wait_calls.append(timeout)


class FakeEngineModule:
    """假的 pyrox_core：记录构造参数与每次 dispatch 的请求。"""

    def __init__(self) -> None:
        self.clients: list[Any] = []
        outer = self

        class FakeClient:
            def __init__(self, config: Any, config_dir: str, event_loop: Any) -> None:
                self.config = config
                self.config_dir = config_dir
                self.event_loop = event_loop
                self.requests: list[tuple[str, str, list[tuple[str, str]], bytes]] = []
                self.responses: list[tuple[int, list[tuple[str, str]], bytes]] = []
                outer.clients.append(self)

            def dispatch(self, method: str, url: str, headers: list[tuple[str, str]], body: bytes):
                self.requests.append((method, url, list(headers), bytes(body)))
                if self.responses:
                    return self.responses.pop(0)
                return (200, [("content-type", "application/json")], b"{}")

        self.Client = FakeClient  # type: ignore[assignment]


@pytest.fixture
def fake_engine(monkeypatch: pytest.MonkeyPatch) -> FakeEngineModule:
    core = FakeEngineModule()
    loop = FakeLoopRunner()
    monkeypatch.setattr(testing, "_engine", lambda: core)
    monkeypatch.setattr(testing, "_get_loop", lambda: loop)
    core.loop = loop  # type: ignore[attr-defined]
    return core


def header_values(headers: list[tuple[str, str]], name: str) -> list[str]:
    return [value for key, value in headers if key.lower() == name.lower()]


def header_first(headers: list[tuple[str, str]], name: str) -> str | None:
    values = header_values(headers, name)
    return values[0] if values else None


# ---------------------------------------------------------------------------
# Headers / Response
# ---------------------------------------------------------------------------


def test_headers_are_case_insensitive_and_multi_valued():
    headers = Headers([("Set-Cookie", "a=1"), ("set-cookie", "b=2"), ("Content-Type", "application/json")])
    assert headers.get("set-cookie") == "a=1"
    assert headers.get_list("Set-Cookie") == ["a=1", "b=2"]
    assert headers.multi_items() == [("Set-Cookie", "a=1"), ("set-cookie", "b=2"), ("Content-Type", "application/json")]
    assert "content-type" in headers
    assert headers["CONTENT-TYPE"] == "application/json"
    assert headers.to_dict() == {"set-cookie": "b=2", "content-type": "application/json"}
    assert headers == {"content-type": "application/json", "set-cookie": "b=2"}
    with pytest.raises(KeyError):
        headers["missing"]


def test_response_text_json_cookies():
    resp = Response(
        201,
        [("content-type", "application/json; charset=utf-8"), ("set-cookie", 'sid="a b"; Path=/; HttpOnly')],
        json.dumps({"name": "张三"}, ensure_ascii=False).encode("utf-8"),
    )
    assert resp.status_code == 201
    assert resp.json() == {"name": "张三"}
    assert resp.text == '{"name": "张三"}'
    assert resp.cookies == {"sid": "a b"}
    assert isinstance(resp.headers, Headers)
    assert resp.ok

    latin = Response(200, [("content-type", "text/plain; charset=iso-8859-1")], "café".encode("iso-8859-1"))
    assert latin.text == "café"


# ---------------------------------------------------------------------------
# Client 构造与请求编码
# ---------------------------------------------------------------------------


def test_client_builds_gateway_config_from_app(fake_engine: FakeEngineModule):
    app = make_app()
    client = Client(app, config_dir="/tmp/conf")
    assert len(fake_engine.clients) == 1
    engine = fake_engine.clients[-1]
    assert isinstance(engine.config, GatewayConfig)
    assert [r.paths for r in engine.config.routes] == [["/api/x"]]
    assert engine.config_dir == "/tmp/conf"
    assert engine.event_loop is fake_engine.loop.loop  # type: ignore[attr-defined]
    assert client.base_url == "http://testserver"


def test_client_accepts_gateway_config(fake_engine: FakeEngineModule):
    app = make_app()
    config = GatewayConfig(routes=app.routes)
    Client(config)
    assert fake_engine.clients[-1].config is config


def test_client_rejects_other_types():
    with pytest.raises(TypeError, match="App"):
        Client(object())


def test_client_missing_pyrox_core_raises_import_error(monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setitem(sys.modules, "pyrox_core", None)
    with pytest.raises(ImportError, match="pyrox-core"):
        testing._engine()


def test_get_builds_url_params_and_default_headers(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    client.get("/api/x?a=0&a=1", params={"q": [1, 2], "skip": None}, headers=[("X-Multi", "1"), ("X-Multi", "2")])
    method, url, headers, body = engine.requests[-1]
    assert method == "GET"
    assert url == "http://testserver/api/x?a=0&a=1&q=1&q=2"
    assert body == b""
    assert header_values(headers, "X-Multi") == ["1", "2"]
    assert header_first(headers, "Host") == "testserver"
    assert header_first(headers, "Content-Length") is None


def test_non_ascii_path_and_query_are_percent_encoded(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    client.get("/api/你好 世界?q=中国")
    assert engine.requests[-1][1] == "http://testserver/api/%E4%BD%A0%E5%A5%BD%20%E4%B8%96%E7%95%8C?q=%E4%B8%AD%E5%9B%BD"


def test_full_url_and_base_url_prefix(fake_engine: FakeEngineModule):
    client = Client(make_app(), base_url="http://host.test/prefix/")
    assert client.base_url == "http://host.test/prefix"
    engine = fake_engine.clients[-1]
    client.get("/api/x")
    method, url, headers, _ = engine.requests[-1]
    assert url == "http://host.test/prefix/api/x"
    assert header_first(headers, "Host") == "host.test"
    client.get("http://other.test/api/x")
    _, url, headers, _ = engine.requests[-1]
    assert url == "http://other.test/api/x"
    assert header_first(headers, "Host") == "other.test"


def test_json_body(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    client.post("/api/x", json={"name": "张三", "n": 2})
    method, _, headers, body = engine.requests[-1]
    assert method == "POST"
    assert header_first(headers, "Content-Type") == "application/json"
    assert header_first(headers, "Content-Length") == str(len(body))
    assert json.loads(body) == {"name": "张三", "n": 2}


def test_explicit_content_type_is_not_overridden(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    client.post("/api/x", json={"a": 1}, headers={"content-type": "application/vnd.api+json"})
    assert header_first(engine.requests[-1][2], "Content-Type") == "application/vnd.api+json"


def test_form_and_raw_body_encodings(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]

    client.post("/api/x", data={"name": "张三", "n": 2})
    _, _, headers, body = engine.requests[-1]
    assert header_first(headers, "Content-Type") == "application/x-www-form-urlencoded"
    assert body == "name=%E5%BC%A0%E4%B8%89&n=2".encode()

    client.post("/api/x", content=b"\x00binary")
    _, _, headers, body = engine.requests[-1]
    assert body == b"\x00binary"
    assert header_first(headers, "Content-Type") is None
    assert header_first(headers, "Content-Length") == str(len(body))

    client.post("/api/x", data=b"raw-bytes")
    assert engine.requests[-1][3] == b"raw-bytes"


def test_multipart_encoding(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    client.post(
        "/api/x",
        files=[("file", ("a.txt", b"abc")), ("file", ("b.bin", b"\x00\x01", "application/octet-stream"))],
        data={"note": "hello"},
    )
    _, _, headers, body = engine.requests[-1]
    content_type = header_first(headers, "Content-Type") or ""
    assert content_type.startswith("multipart/form-data; boundary=")
    boundary = content_type.split("boundary=", 1)[1]
    assert body.endswith(f"--{boundary}--\r\n".encode())
    assert b'name="note"\r\n\r\nhello\r\n' in body
    assert b'name="file"; filename="a.txt"\r\nContent-Type: text/plain\r\n\r\nabc\r\n' in body
    assert b'name="file"; filename="b.bin"\r\nContent-Type: application/octet-stream\r\n\r\n\x00\x01\r\n' in body


def test_body_argument_conflicts_raise(fake_engine: FakeEngineModule):
    client = Client(make_app())
    with pytest.raises(ValueError):
        client.post("/api/x", json={}, data={})
    with pytest.raises(ValueError):
        client.post("/api/x", content=b"x", json={})
    with pytest.raises(ValueError):
        client.post("/api/x", json={}, files={"f": ("a.txt", b"")})


# ---------------------------------------------------------------------------
# Cookie 会话
# ---------------------------------------------------------------------------


def test_session_cookies_saved_and_sent(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    engine.responses.append(
        (
            200,
            [
                ("set-cookie", "xmj_session=tok-1; Path=/; HttpOnly; SameSite=lax"),
                ("set-cookie", 'theme="dark"; Max-Age=3600'),
            ],
            b"{}",
        )
    )
    r = client.post("/api/x")
    assert r.cookies == {"xmj_session": "tok-1", "theme": "dark"}
    assert client.cookies == {"xmj_session": "tok-1", "theme": "dark"}

    client.get("/api/x")
    _, _, headers, _ = engine.requests[-1]
    raw_cookie = header_first(headers, "Cookie") or ""
    pairs = dict(part.strip().split("=", 1) for part in raw_cookie.split(";") if "=" in part)
    assert pairs == {"xmj_session": "tok-1", "theme": "dark"}


def test_per_request_cookies_and_explicit_cookie_header_override(fake_engine: FakeEngineModule):
    client = Client(make_app())
    client.cookies.update({"sid": "session", "keep": "1"})
    engine = fake_engine.clients[-1]
    client.get("/api/x", cookies={"sid": "request"}, headers={"Cookie": "extra=2"})
    raw = header_first(engine.requests[-1][2], "Cookie") or ""
    pairs = dict(part.strip().split("=", 1) for part in raw.split(";") if "=" in part)
    assert pairs == {"sid": "request", "keep": "1", "extra": "2"}


def test_expired_set_cookie_removes_session_cookie(fake_engine: FakeEngineModule):
    client = Client(make_app())
    client.cookies["xmj_session"] = "old"
    engine = fake_engine.clients[-1]
    engine.responses.append((200, [("set-cookie", "xmj_session=; Max-Age=0; Path=/")], b"{}"))
    r = client.post("/api/x")
    assert r.cookies["xmj_session"] == ""
    assert "xmj_session" not in client.cookies
    client.get("/api/x")
    assert header_first(engine.requests[-1][2], "Cookie") is None


def test_response_cookies_does_not_mutate_jar_on_plain_response(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]
    engine.responses.append((200, [("content-type", "text/plain")], b"ok"))
    r = client.get("/api/x")
    assert r.cookies == {}
    assert client.cookies == {}


# ---------------------------------------------------------------------------
# 其他
# ---------------------------------------------------------------------------


def test_not_implemented_from_engine_propagates(fake_engine: FakeEngineModule):
    client = Client(make_app())
    engine = fake_engine.clients[-1]

    def boom(*args):
        raise NotImplementedError("websocket")

    engine.dispatch = boom  # type: ignore[assignment]
    with pytest.raises(NotImplementedError):
        client.get("/ws")


def test_wait_for_background_tasks_delegates_to_loop(fake_engine: FakeEngineModule):
    client = Client(make_app())
    client.wait_for_background_tasks(1.25)
    client.wait_for_background_tasks()
    assert fake_engine.loop.wait_calls == [1.25, None]  # type: ignore[attr-defined]


def test_context_manager(fake_engine: FakeEngineModule):
    with Client(make_app()) as client:
        assert isinstance(client, Client)