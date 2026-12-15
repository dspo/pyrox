"""对标 FastAPI 的第三批小项：多值请求头、Cookie 响应、JSONResponse 的 media_type、Mount / StaticFiles。

测试环境里没有 Rust 引擎：handler 用 ``test_signature`` 里的 ``FakeRequest`` 直接调用；
``Headers.get_list`` / ``multi_items`` 的 Rust 实现用与它同样语义的 ``FakeHeaders`` 模拟，
端到端行为由起服务的测试覆盖。
"""

from __future__ import annotations

import asyncio
import datetime
from typing import Annotated, Any

import pytest

from pyrox.http import (
    App,
    Header,
    JSONResponse,
    Response,
    Route,
    Router,
    StaticFiles,
    Upstream,
    compile_handler,
)
from pyrox.tests.test_signature import FakeRequest, run

# ---------------------------------------------------------------------------
# 1. 多值请求头：Headers.get_list / multi_items，Header() 的 list[str]
# ---------------------------------------------------------------------------

async def _accept(accept: Annotated[list[str], Header()]) -> list[str]:
    return accept

async def _forwarded_for(x_forwarded_for: Annotated[list[str], Header()] = []) -> list[str]:
    return x_forwarded_for

async def _x_int(x_nums: Annotated[list[int], Header(alias="X-Nums")]) -> list[int]:
    return x_nums

async def _x_optional(x: Annotated[list[str] | None, Header()] = None) -> list[str] | None:
    return x

async def _x_tuple(x: Annotated[tuple[str, ...], Header()]) -> tuple[str, ...]:
    return x

def test_header_list_collects_repeated_headers_in_order():
    """同名头多次出现时 ``list[str]`` 取全部值，按出现顺序。"""
    wrapped = compile_handler(_accept)
    assert run(wrapped(FakeRequest(headers={"Accept": ["text/html", "application/json"]}))) == ["text/html", "application/json"]

def test_header_list_splits_comma_separated_value():
    """``X-Forwarded-For: a, b`` 这种在单个头里用逗号分隔的值拆开并 trim；与多个同名头混用时顺序保留。"""
    wrapped = compile_handler(_forwarded_for)
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": "203.0.113.7, 198.51.100.2"}))) == ["203.0.113.7", "198.51.100.2"]
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": ["203.0.113.7", "198.51.100.2 , 203.0.113.9"]}))) == ["203.0.113.7", "198.51.100.2", "203.0.113.9"]

def test_header_list_drops_empty_parts():
    """代理拼接时常见的空白片段不产生 ``\"\"`` 元素；头存在但没有值时为空列表。"""
    wrapped = compile_handler(_forwarded_for)
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": "a, ,b,"}))) == ["a", "b"]
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": ""}))) == []

def test_header_list_converts_element_types_and_applies_constraints():
    """元素类型由注解转换；约束（min_length 等）作用于元素个数，与查询参数的 list[T] 一致。"""
    wrapped = compile_handler(_x_int)
    assert run(wrapped(FakeRequest(headers={"X-Nums": "1, 2,3"}))) == [1, 2, 3]
    from pyrox._signature import InvalidParameter

    with pytest.raises(InvalidParameter):
        run(wrapped(FakeRequest(headers={"X-Nums": "1,x"})))

    async def at_least_two(x: Annotated[list[str], Header(min_length=2)]) -> list[str]:
        return x

    from pyrox._signature import ConstraintViolation

    wrapped = compile_handler(at_least_two)
    with pytest.raises(ConstraintViolation):
        run(wrapped(FakeRequest(headers={"X": "only-one"})))
    assert run(wrapped(FakeRequest(headers={"X": "a,b"}))) == ["a", "b"]

def test_header_list_missing_uses_default_or_raises():
    """没有该头时走默认值；必填时抛 MissingParameter（与其他参数一致）。"""
    from pyrox._signature import MissingParameter

    wrapped = compile_handler(_forwarded_for)
    assert run(wrapped(FakeRequest())) == []
    with pytest.raises(MissingParameter):
        run(compile_handler(_accept)(FakeRequest()))
    # 可选的 list[str] | None：缺失时为 None。
    wrapped = compile_handler(_x_optional)
    assert run(wrapped(FakeRequest())) is None
    assert run(wrapped(FakeRequest(headers={"X": "a"}))) == ["a"]

def test_header_list_other_sequence_annotations():
    """tuple 等序列注解同样支持。"""
    wrapped = compile_handler(_x_tuple)
    assert run(wrapped(FakeRequest(headers={"X": "a,b"}))) == ("a", "b")

def test_header_scalar_still_reads_first_value():
    """标量 ``str`` 注解不受影响：取第一个值，不拆分。"""
    async def handler(x_forwarded_for: Annotated[str | None, Header()] = None) -> str | None:
        return x_forwarded_for

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": "a, b"}))) == "a, b"
    assert run(wrapped(FakeRequest(headers={"X-Forwarded-For": ["a", "b"]}))) == "a"

def test_header_name_underscores_become_hyphens():
    """参数名中的下划线转为连字符（FastAPI 的 convert_underscores）：``x_forwarded_for`` 读 ``X-Forwarded-For``。

    显式 alias 时按 alias 取；``convert_underscores=False`` 保留字面名称。
    """
    async def handler(x_token: Annotated[str | None, Header()] = None, x_custom: Annotated[str | None, Header(convert_underscores=False)] = None) -> dict:
        return {"token": x_token, "custom": x_custom}

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(headers={"X-Token": "t", "x_custom": "c"}))) == {"token": "t", "custom": "c"}
    assert run(wrapped(FakeRequest(headers={"x_token": "t", "X-Custom": "c"}))) == {"token": None, "custom": None}

    async def aliased(x_token: Annotated[str | None, Header(alias="x_token")]) -> str | None:
        return x_token

    assert run(compile_handler(aliased)(FakeRequest(headers={"x_token": "t"}))) == "t"

def test_fake_headers_mirrors_rust_semantics():
    """FakeHeaders 与 Rust 的 Headers 语义一致：get 取第一个值，get_list 取全部，multi_items 保留顺序。"""
    from pyrox.tests.test_signature import FakeHeaders

    h = FakeHeaders({"X-A": ["1", "2"], "x-b": "3"})
    assert h.get("x-a") == "1" and h.get("X-C", "d") == "d" and h.get("X-C") is None
    assert h.get_list("X-A") == ["1", "2"] and h.get_list("X-C") == []
    assert h.multi_items() == [("x-a", "1"), ("x-a", "2"), ("x-b", "3")]
    assert "x-a" in h and "X-C" not in h

def test_headers_stub_declares_new_methods():
    """``_signature.Headers`` 存根声明 get_list / multi_items，供类型检查器识别。"""
    import inspect

    from pyrox._signature import Headers

    assert [p.name for p in inspect.signature(Headers.get_list).parameters.values()] == ["self", "name"]
    assert list(inspect.signature(Headers.multi_items).parameters) == ["self"]

# ---------------------------------------------------------------------------
# 2. Response.set_cookie / delete_cookie
# ---------------------------------------------------------------------------

def test_set_cookie_defaults_match_starlette():
    """默认值与 Starlette 一致：path=/，不带 Max-Age / Expires / Domain / Secure / HttpOnly，SameSite=lax。"""
    resp = Response()
    resp.set_cookie("session", "abc")
    assert resp.headers["Set-Cookie"] == "session=abc; Path=/; SameSite=lax"

def test_set_cookie_all_attributes():
    """全部属性都输出；expires 可以是 datetime（格式化为 HTTP 日期）或数字秒数。"""
    resp = Response()
    resp.set_cookie(
        "session",
        "abc",
        max_age=3600,
        expires=datetime.datetime(2030, 1, 2, 3, 4, 5, tzinfo=datetime.timezone.utc),
        path="/admin",
        domain="example.com",
        secure=True,
        httponly=True,
        samesite="strict",
    )
    assert resp.headers["Set-Cookie"] == (
        "session=abc; Max-Age=3600; Expires=Wed, 02 Jan 2030 03:04:05 GMT; Path=/admin; "
        "Domain=example.com; Secure; HttpOnly; SameSite=strict"
    )
    # 数字 expires：按纪元秒数格式化。
    resp = Response()
    resp.set_cookie("k", "v", expires=0, samesite="none")
    assert resp.headers["Set-Cookie"] == "k=v; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/; SameSite=none"

def test_set_cookie_rejects_invalid_samesite():
    """samesite 只接受 lax / strict / none。"""
    resp = Response()
    with pytest.raises(ValueError):
        resp.set_cookie("k", "v", samesite="bogus")

def test_set_cookie_repeated_key_appends():
    """同一个 Set-Cookie 键多次设置时追加而不是覆盖：to_http() 的 headers 是 list[tuple]。"""
    resp = Response()
    resp.set_cookie("a", "1")
    resp.set_cookie("b", "2")
    resp.headers["X-Trace"] = "t1"
    status, headers, body = resp.to_http()
    assert status == 200 and body == b""
    assert headers == [("X-Trace", "t1"), ("Set-Cookie", "a=1; Path=/; SameSite=lax"), ("Set-Cookie", "b=2; Path=/; SameSite=lax")]

def test_response_without_cookies_keeps_dict_headers():
    """没有 set_cookie 时 to_http() 的 headers 仍是 dict，与之前的行为一致。"""
    assert Response(json_body={"ok": True}).to_http()[1] == {"Content-Type": "application/json; charset=utf-8"}
    assert Response(headers={"X": "y"}, body="b").to_http()[1] == {"X": "y"}

def test_delete_cookie():
    """delete_cookie 让浏览器删除 cookie：max_age=0、expires=0、value 为空。"""
    resp = Response()
    resp.delete_cookie("session")
    assert resp.headers["Set-Cookie"] == 'session=""; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/; SameSite=lax'
    resp = Response()
    resp.delete_cookie("session", path="/admin", domain="example.com", secure=True, httponly=True, samesite="none")
    assert resp.headers["Set-Cookie"] == (
        'session=""; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/admin; '
        "Domain=example.com; Secure; HttpOnly; SameSite=none"
    )

def test_delete_cookie_appends_to_existing_cookies():
    resp = Response()
    resp.set_cookie("keep", "1")
    resp.delete_cookie("drop")
    assert [h for h in resp.to_http()[1] if h[0] == "Set-Cookie"] == [
        ("Set-Cookie", "keep=1; Path=/; SameSite=lax"),
        ("Set-Cookie", 'drop=""; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/; SameSite=lax'),
    ]

def test_set_cookie_on_json_response_and_shortcuts():
    """快捷方式返回的也是 Response，可以链式调用 set_cookie。"""
    resp = JSONResponse({"ok": True}, status_code=201)
    resp.set_cookie("session", "abc")
    status, headers, body = resp.to_http()
    assert status == 201 and body == b'{"ok": true}'
    # 只有一条 Set-Cookie：headers 仍是 dict。
    assert headers == {"Content-Type": "application/json", "Set-Cookie": "session=abc; Path=/; SameSite=lax"}

def test_set_cookie_injected_response_merges_cookies_into_dict_result():
    """handler 声明 ``res: Response`` 并调用 set_cookie，返回字典时 cookie 也带到响应上。"""
    async def handler(res: Response) -> dict:
        res.set_cookie("session", "abc")
        return {"ok": True}

    result = run(compile_handler(handler)(FakeRequest()))
    assert isinstance(result, Response)
    assert result.json_body == {"ok": True}
    # 只有一条 Set-Cookie 时 to_http() 的 headers 仍是 dict。
    assert result.to_http()[1] == {"Content-Type": "application/json; charset=utf-8", "Set-Cookie": "session=abc; Path=/; SameSite=lax"}

def test_set_cookie_injected_response_merges_multiple_cookies():
    """注入的 Response 上设置了多个 Cookie、返回字典时：to_http() 输出 list[tuple]，全部保留。"""
    async def handler(res: Response) -> dict:
        res.set_cookie("a", "1")
        res.set_cookie("b", "2")
        return {"ok": True}

    result = run(compile_handler(handler)(FakeRequest()))
    assert result.to_http()[1] == [
        ("Content-Type", "application/json; charset=utf-8"),
        ("Set-Cookie", "a=1; Path=/; SameSite=lax"),
        ("Set-Cookie", "b=2; Path=/; SameSite=lax"),
    ]

def test_set_cookie_quote_special_characters():
    """值中的特殊字符按 RFC 6265 加引号转义。"""
    resp = Response()
    resp.set_cookie("k", 'a"b;c')
    assert resp.headers["Set-Cookie"] == 'k="a\\"b;c"; Path=/; SameSite=lax'

# ---------------------------------------------------------------------------
# 3. JSONResponse(media_type=...)
# ---------------------------------------------------------------------------

def test_json_response_default_media_type():
    """默认 application/json，不带 charset（与 FastAPI 一致）。"""
    status, headers, body = JSONResponse({"a": 1}).to_http()
    assert status == 200 and headers == {"Content-Type": "application/json"} and body == b'{"a": 1}'

def test_json_response_custom_media_type():
    """``media_type="application/problem+json"`` 这类厂商类型；显式 headers 里的 Content-Type 优先。"""
    resp = JSONResponse({"detail": "x"}, status_code=422, media_type="application/problem+json")
    assert resp.media_type == "application/problem+json"
    assert resp.to_http() == (422, {"Content-Type": "application/problem+json"}, b'{"detail": "x"}')
    resp = JSONResponse({"a": 1}, headers={"Content-Type": "application/vnd.example+json"})
    assert resp.to_http()[1] == {"Content-Type": "application/vnd.example+json"}
    # 传入的 headers 字典不被修改。
    headers = {"X-Trace": "t"}
    JSONResponse({}, headers=headers)
    assert headers == {"X-Trace": "t"}

# ---------------------------------------------------------------------------
# 4. Mount / StaticFiles
# ---------------------------------------------------------------------------

def test_mount_appends_static_route():
    """``app.mount("/static", StaticFiles(directory="static"), name="static")`` 生成一条静态路由。"""
    app = App()
    app.mount("/static", StaticFiles(directory="static"), name="static")
    assert len(app.routes) == 1
    route = app.routes[0]
    assert isinstance(route, Route)
    assert route.name == "static"
    assert route.paths == ["/static", "/static/*"]
    assert route.upstream.kind == "static" and route.upstream.directory == "static"
    assert route.methods == []

def test_mount_prefix_without_trailing_slash():
    """prefix 末尾的 ``/`` 被去掉，不会生成 ``//static`` 之类的路径。"""
    app = App()
    app.mount("/static/", StaticFiles(directory="static"))
    assert app.routes[0].paths == ["/static", "/static/*"]
    assert app.routes[0].name is None

def test_mount_url_for():
    """``app.url_for("static", path="css/app.css")`` -> ``/static/css/app.css``。"""
    app = App()
    app.mount("/static", StaticFiles(directory="static"), name="static")
    assert app.url_for("static", path="css/app.css") == "/static/css/app.css"
    assert app.url_for("static", path="css/app.css", other="ignored") == "/static/css/app.css"

def test_static_files_holds_directory():
    """StaticFiles 是只持有目录名的数据类；Upstream.static 的 directory 由它在加载期相对配置目录解析。"""
    files = StaticFiles(directory="static")
    assert files.directory == "static"
    assert StaticFiles(directory="/abs/static").directory == "/abs/static"
    assert repr(files) == "StaticFiles(directory='static')"

def test_mounted_route_is_resolved_and_serializable():
    """挂载的路由已经解析过：有匿名 Service，能放进 GatewayConfig 并 model_dump。"""
    from pyrox.http import GatewayConfig

    app = App()
    app.mount("/static", StaticFiles(directory="static"), name="static")
    cfg = GatewayConfig(routes=app.routes)
    route = cfg.routes[0]
    assert route.service is not None and route.service.targets[0].upstream.kind == "static"
    dumped = route.model_dump()
    assert dumped["paths"] == ["/static", "/static/*"] and dumped["name"] == "static"
    assert dumped["service"]["targets"][0]["upstream"]["directory"] == "static"

def test_mount_merges_with_include():
    """``app.include(router)`` 时挂载的路由与其他路由一样合并进来（带 prefix）。"""
    router = Router()
    router.mount("/static", StaticFiles(directory="static"), name="static")
    app = App()
    app.include(router, prefix="/v1")
    assert app.routes[0].paths == ["/v1/static", "/v1/static/*"]
    assert app.routes[0].upstream.kind == "static"

def test_mount_rejects_non_static_app():
    """目前只支持挂载 StaticFiles。"""
    app = App()
    with pytest.raises(TypeError):
        app.mount("/static", object())  # type: ignore[arg-type]

def test_mount_directory_is_resolved_like_upstream_static():
    """mount 生成的 upstream 与手写 ``Upstream.static(directory=...)`` 等价。"""
    app = App()
    app.mount("/static", StaticFiles(directory="static"))
    manual = Route(path="/static/*", upstream=Upstream.static(directory="static"), name=None)
    assert app.routes[0].upstream.kind == manual.upstream.kind
    assert app.routes[0].upstream.directory == manual.upstream.directory

def test_mount_registers_prefix_and_wildcard():
    """``/static`` 本身与 ``/static/*`` 都在 paths 里：``/*`` 由引擎按既有规则（Axum 的 ``{*rest}``）匹配。

    只注册 ``/static/*`` 时 ``/static`` 本身会落到别的路由或 404，因此挂载点本身也要能访问。
    """
    app = App()
    app.mount("/static", StaticFiles(directory="static"))
    assert app.routes[0].paths == ["/static", "/static/*"]

def test_mount_order_preserved():
    """mount 与普通路由按注册顺序排列。"""
    app = App()

    @app.get("/api")
    async def api(): ...

    app.mount("/static", StaticFiles(directory="static"), name="static")

    @app.get("/late")
    async def late(): ...

    assert [r.name for r in app.routes] == [None, "static", None]
    assert [r.paths[0] for r in app.routes] == ["/api", "/static", "/late"]
