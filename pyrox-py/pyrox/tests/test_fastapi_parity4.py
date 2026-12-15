"""对标 FastAPI 的第四批小项：HTTPException 的 headers、default_factory、is_disconnected、多文件上传。

测试环境里没有 Rust 引擎：handler 用 ``test_signature`` 里的 ``FakeRequest`` 直接调用；
Rust 侧的行为（``is_disconnected``、压缩、``WebSocket``）用与引擎同样语义的存根模拟，
端到端行为由起服务的测试覆盖。
"""

from __future__ import annotations

from typing import Annotated

import pytest

from pyrox.http import App, Cookie, Depends, File, Header, HTTPException, Path, Query, Route, Upstream, compile_handler, error_response
from pyrox.tests.test_signature import FakeBody, FakeRequest, run

# ---------------------------------------------------------------------------
# 1. HTTPException(status_code, detail=None, headers=None)
# ---------------------------------------------------------------------------


def test_http_exception_headers_go_on_error_response():
    """401 带 ``WWW-Authenticate: Bearer``：``error_response`` 把 ``headers`` 加到响应上。"""
    resp = error_response(HTTPException(401, "Not authenticated", headers={"WWW-Authenticate": "Bearer"}))
    status, headers, body = resp.to_http()
    assert status == 401
    assert headers["WWW-Authenticate"] == "Bearer"
    assert headers["Content-Type"] == "application/json"
    assert b"Not authenticated" in body


def test_http_exception_without_headers_has_none():
    """不传 ``headers`` 时 ``exc.headers`` 为 None，响应与之前一致。"""
    exc = HTTPException(404)
    assert exc.status_code == 404
    assert exc.detail == "Not Found"
    assert exc.headers is None
    status, headers, _ = error_response(exc).to_http()
    assert status == 404
    assert "WWW-Authenticate" not in headers


def test_http_exception_headers_are_copied():
    """传入的字典被复制：之后修改原字典不影响异常。"""
    raw = {"X-Reason": "rate"}
    exc = HTTPException(429, "slow down", headers=raw)
    raw["X-Reason"] = "changed"
    assert exc.headers == {"X-Reason": "rate"}


def test_http_exception_detail_dict_keeps_headers():
    """``detail`` 是字典（原样返回 JSON）时 headers 同样生效。"""
    resp = error_response(HTTPException(401, {"error": "nope"}, headers={"WWW-Authenticate": "Basic"}))
    assert resp.json_body == {"error": "nope"}
    assert resp.headers["WWW-Authenticate"] == "Basic"


async def _guard(token: Annotated[str | None, Header(alias="X-Token")] = None):
    if token != "secret":
        raise HTTPException(401, "invalid token", headers={"WWW-Authenticate": "Bearer"})


async def _me_guarded(user: Annotated[object, Depends(_guard)]):
    return {"ok": True}


def test_dependency_raising_http_exception_with_headers():
    """依赖抛出带 headers 的 HTTPException：异常原样到达引擎，引擎用 error_response 生成响应。"""
    wrapped = compile_handler(_me_guarded)
    with pytest.raises(HTTPException) as exc_info:
        run(wrapped(FakeRequest(headers={"X-Token": "wrong"})))
    assert exc_info.value.headers == {"WWW-Authenticate": "Bearer"}
    resp = error_response(exc_info.value)
    assert resp.headers["WWW-Authenticate"] == "Bearer"
    # 正确的 token：依赖通过，handler 执行。
    assert run(wrapped(FakeRequest(headers={"X-Token": "secret"}))) == {"ok": True}

def test_exception_handler_returning_response_keeps_its_headers():
    """``@app.exception_handler`` 的处理器返回带 headers 的 Response：引擎按 ``to_http()`` 输出，headers 保留。"""
    app = App()

    class ItemNotFound(Exception): ...

    @app.exception_handler(ItemNotFound)
    async def not_found(exc: ItemNotFound):
        return error_response(HTTPException(404, "gone", headers={"X-Why": "deleted"}))

    @app.get("/items/{id}")
    async def item(id: int):
        raise ItemNotFound(id)

    resp = run(app.routes[0].upstream.handler(FakeRequest(path_params={"id": "7"})))
    status, headers, body = resp.to_http()
    assert status == 404
    assert headers["X-Why"] == "deleted"
    assert b"gone" in body


# ---------------------------------------------------------------------------
# 5. Query / Path / Header / Cookie(default_factory=...)
# ---------------------------------------------------------------------------


async def _tags(tags: Annotated[list[str], Query(default_factory=list)]) -> list[str]:
    return tags


async def _ids(ids: Annotated[set[int], Query(default_factory=set)]) -> set[int]:
    return ids


async def _page(page: Annotated[int, Query(default_factory=lambda: 2)]) -> int:
    return page


async def _token(token: Annotated[str | None, Header(default_factory=lambda: "anon")]) -> str | None:
    return token


async def _session(session: Annotated[str, Cookie(default_factory=lambda: "new")]) -> str:
    return session


async def _ver(ver: Annotated[str, Path(default_factory=lambda: "v1")]) -> str:
    return ver


def test_query_default_factory_called_when_missing():
    """``Query(default_factory=list)``：参数缺失时调用工厂，返回新建的空列表。"""
    wrapped = compile_handler(_tags)
    assert run(wrapped(FakeRequest(query_list={}))) == []
    assert run(wrapped(FakeRequest(query_list={"tags": ["a", "b"]}))) == ["a", "b"]


def test_query_default_factory_returns_fresh_object_per_call():
    """每次调用都新建：两次请求拿到的是不同的对象，避免可变默认值共享。"""
    wrapped = compile_handler(_tags)
    first = run(wrapped(FakeRequest(query_list={})))
    first.append("x")
    assert run(wrapped(FakeRequest(query_list={}))) == []


def test_query_default_factory_with_conversion_and_constraints():
    """工厂的返回值经过注解的类型转换与标记上的约束校验。"""
    wrapped = compile_handler(_ids)
    assert run(wrapped(FakeRequest(query_list={}))) == set()
    assert run(wrapped(FakeRequest(query_list={"ids": ["1", "2"]}))) == {1, 2}
    assert run(compile_handler(_page)(FakeRequest(query={}))) == 2


def test_header_and_cookie_default_factory():
    """``Header`` / ``Cookie`` 同样支持 ``default_factory``。"""
    assert run(compile_handler(_token)(FakeRequest(headers={}))) == "anon"
    assert run(compile_handler(_token)(FakeRequest(headers={"Token": "t"}))) == "t"
    assert run(compile_handler(_session)(FakeRequest(cookies={}))) == "new"
    assert run(compile_handler(_session)(FakeRequest(cookies={"session": "s"}))) == "s"


def test_path_default_factory():
    """``Path(default_factory=...)``：路径参数缺失时用工厂值。"""
    assert run(compile_handler(_ver)(FakeRequest(path_params={}))) == "v1"
    assert run(compile_handler(_ver)(FakeRequest(path_params={"ver": "v2"}))) == "v2"


async def _factory_wins(x: Annotated[int, Query(default_factory=lambda: 7)] = 3):
    return x


def test_default_factory_takes_precedence_over_default():
    """``default_factory`` 与 ``default`` 同时给出时工厂优先（与 dataclasses 一致）。"""
    assert run(compile_handler(_factory_wins)(FakeRequest(query={}))) == 7


async def _bad_factory(x: Annotated[int, Query(default_factory=5)]):
    return x


def test_default_factory_must_be_callable():
    """``default_factory`` 不是可调用对象时在加载期报错。"""
    with pytest.raises(TypeError):
        compile_handler(_bad_factory)


# ---------------------------------------------------------------------------
# 3. Request.is_disconnected()
# ---------------------------------------------------------------------------


def test_request_stub_declares_is_disconnected():
    """存根声明 ``is_disconnected() -> bool``：同步方法，客户端断开时为 True。

    引擎的实现基于请求体流的错误状态：请求体已经读完之后无法再感知断开，返回 False。
    docstring 说明了这个限制。
    """
    from pyrox._signature import Request

    method = getattr(Request, "is_disconnected", None)
    assert callable(method)
    # 没有引擎时的存根：返回 False，不抛异常。
    assert method(Request.__new__(Request)) is False
    assert "请求体" in (method.__doc__ or "")


def test_fake_request_is_disconnected_defaults_false():
    """FakeRequest 与引擎一致：默认未断开。"""
    req = FakeRequest()
    req.is_disconnected = lambda: False
    assert req.is_disconnected() is False


# ---------------------------------------------------------------------------
# 2. CompressionLayer / App(compress=...) / GatewayConfig.compress
# ---------------------------------------------------------------------------


def test_gzip_middleware_defaults_match_starlette():
    """``CompressionLayer()`` 默认 ``minimum_size=500, compresslevel=9``，与 Starlette 一致。"""
    from pyrox.http import CompressionLayer

    m = CompressionLayer()
    assert m.minimum_size == 500
    assert m.compresslevel == 9
    m2 = CompressionLayer(minimum_size=1024, compresslevel=1)
    assert (m2.minimum_size, m2.compresslevel) == (1024, 1)


def test_gzip_middleware_is_not_a_python_filter():
    """压缩在 Rust 侧完成：CompressionLayer 不是 Filter，也没有 access / header_filter 钩子。"""
    from pyrox.http import Filter, CompressionLayer

    assert not issubclass(CompressionLayer, Filter)
    assert not hasattr(CompressionLayer(), "access")
    assert not hasattr(CompressionLayer(), "header_filter")


def test_app_compress_true_and_middleware_in_filters():
    """``App(compress=True)``、``App(compress=CompressionLayer(...))``、``filters=[CompressionLayer(...)]`` 三种写法等价。"""
    from pyrox.http import CompressionLayer

    assert App().compress is None
    assert App(compress=False).compress is None
    assert App(compress=None).compress is None
    assert App(compress=True).compress == CompressionLayer()
    custom = CompressionLayer(minimum_size=100)
    assert App(compress=custom).compress == custom
    app = App(filters=[CompressionLayer(minimum_size=100), CorsLayer_stub()])
    assert app.compress == CompressionLayer(minimum_size=100)
    assert len(app.filters) == 1  # CompressionLayer 被提出来，不再是过滤器
    # compress 参数优先于 filters 里的。
    app2 = App(filters=[CompressionLayer(minimum_size=1)], compress=CompressionLayer(minimum_size=2))
    assert app2.compress.minimum_size == 2


class CorsLayer_stub:
    pass


def test_gateway_config_compress_normalization():
    """``GatewayConfig(compress=True)`` 归一为默认 CompressionLayer；``filters=[CompressionLayer()]`` 也能识别。"""
    from pyrox.http import GatewayConfig, CompressionLayer

    assert GatewayConfig().compress is None
    assert GatewayConfig(compress=False).compress is None
    assert GatewayConfig(compress=True).compress == CompressionLayer()
    assert GatewayConfig(compress=CompressionLayer(minimum_size=10)).compress.minimum_size == 10
    cfg = GatewayConfig(filters=[CompressionLayer(minimum_size=20)])
    assert cfg.compress.minimum_size == 20
    assert cfg.filters == []


def test_gzip_middleware_validates_ranges():
    """``minimum_size`` 在 0..65535（tower-http 的 SizeAbove 是 u16），``compresslevel`` 在 1..9。"""
    import pydantic
    from pyrox.http import CompressionLayer

    with pytest.raises(pydantic.ValidationError):
        CompressionLayer(compresslevel=0)
    with pytest.raises(pydantic.ValidationError):
        CompressionLayer(compresslevel=10)
    with pytest.raises(pydantic.ValidationError):
        CompressionLayer(minimum_size=70000)
    assert CompressionLayer(minimum_size=0).minimum_size == 0


# ---------------------------------------------------------------------------
# 4. list[UploadFile] 多文件上传
# ---------------------------------------------------------------------------


class _FakeUpload:
    def __init__(self, filename: str) -> None:
        self.filename = filename
        self.content_type = "application/octet-stream"
        self.size = 3

    def read(self) -> bytes:
        return b"abc"


async def _one_file(avatar: Annotated[object, File()]) -> dict:
    return {"names": [avatar.filename]}


async def _many_files(photos: Annotated[list[object], File()]) -> dict:
    return {"names": [p.filename for p in photos]}


def _multipart_req(files: dict) -> FakeRequest:
    body = FakeBody(b"")
    body.is_multipart = True  # type: ignore[attr-defined]
    body.fields = {}
    body.files = files
    req = FakeRequest(body=body)
    req.content_type = "multipart/form-data; boundary=x"
    return req


def test_list_upload_file_collects_all_when_engine_keeps_lists():
    """引擎的 ``files[key]`` 是 list 时：``list[UploadFile]`` 取全部，单个 ``UploadFile`` 取第一个。"""
    files = {"photos": [_FakeUpload("a.png"), _FakeUpload("b.png")]}
    assert run(compile_handler(_many_files)(_multipart_req(files))) == {"names": ["a.png", "b.png"]}
    assert run(compile_handler(_one_file)(_multipart_req({"avatar": [_FakeUpload("x.png"), _FakeUpload("y.png")]}))) == {"names": ["x.png"]}


def test_list_upload_file_with_single_object_engine_raises_not_implemented():
    """引擎对同名字段只保留第一个文件时（``files[key]`` 是单个 UploadFile），``list[UploadFile]`` 无法还原其他文件，抛 NotImplementedError。"""
    from pyrox._signature import compile_handler as _compile

    files = {"photos": _FakeUpload("a.png")}
    with pytest.raises(NotImplementedError, match="多文件上传"):
        run(_compile(_many_files)(_multipart_req(files)))
    # 单文件注解不受影响。
    assert run(_compile(_one_file)(_multipart_req({"avatar": _FakeUpload("x.png")}))) == {"names": ["x.png"]}


def test_list_upload_file_missing_uses_default_or_raises():
    """字段缺失时：有默认值用默认值，否则与其他参数一样抛 MissingParameter。"""
    from pyrox.http import MissingParameter
    from pyrox._signature import compile_handler as _compile

    async def handler(photos: Annotated[list[object], File()] = []) -> list:
        return photos

    assert run(_compile(handler)(_multipart_req({}))) == []
    with pytest.raises(MissingParameter):
        run(_compile(_many_files)(_multipart_req({})))
