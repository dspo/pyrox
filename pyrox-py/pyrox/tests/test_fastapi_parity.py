"""对标 FastAPI 的第二批小项：路由级 dependencies、无标记 list[T]、异常处理器、CORSMiddleware。

测试环境里没有 Rust 引擎：handler 用 ``conftest``/``test_signature`` 里的 ``FakeRequest`` 直接调用；
过滤器（CORS）用与 Rust ``service.rs`` 中 ``filter_ctx`` 同形状的 ctx 字典模拟。
"""

from __future__ import annotations

import asyncio
import json
from typing import Annotated, Any

import pytest
from pydantic import ValidationError

from pyrox.http import Path as _PathMarker  # noqa: E402

from pyrox.http import (
    App,
    CORSMiddleware,
    Depends,
    Filter,
    Header,
    HTTPException,
    JSONResponse,
    Response,
    Router,
    Route,
    Upstream,
    apply_exception_handlers,
    compile_handler,
    delete,
    get,
    post,
)
from pyrox.tests.test_signature import FakeRequest, first_param_name, run


# ---------------------------------------------------------------------------
# 1. 路由级 dependencies
# ---------------------------------------------------------------------------


def _guard_calls() -> list[str]:
    return _guard_log


_guard_log: list[str] = []


async def _guard(token: Annotated[str | None, Header(alias="X-Token")] = None) -> None:
    """路由级依赖：校验请求头，不通过时短路。"""
    _guard_log.append("guard")
    if token != "secret":
        raise HTTPException(403, {"error": "forbidden"})


async def _touch() -> None:
    _guard_log.append("touch")


@pytest.fixture(autouse=True)
def _clear_log():
    _guard_log.clear()
    yield


def test_app_route_dependencies_short_circuit():
    """``@app.get("/x", dependencies=[Depends(guard)])``：guard 抛 HTTPException(403) 时 handler 不执行。"""
    app = App()
    ran = []

    @app.get("/x", dependencies=[Depends(_guard)])
    async def handler():
        ran.append(1)
        return {"ok": True}

    route = app.routes[0]
    wrapped = route.upstream.handler
    assert first_param_name(wrapped) == "req"
    with pytest.raises(HTTPException) as exc_info:
        run(wrapped(FakeRequest(headers={"X-Token": "wrong"})))
    assert exc_info.value.status_code == 403
    assert ran == [] and _guard_log == ["guard"]

    _guard_log.clear()
    assert run(wrapped(FakeRequest(headers={"X-Token": "secret"}))) == {"ok": True}
    assert _guard_log == ["guard"]  # 依赖的返回值被丢弃，handler 不接收它


def test_route_dependencies_run_before_handler_dependencies():
    """路由级依赖在 handler 自己的参数依赖之前执行，共享同一份缓存。"""
    app = App()

    async def handler(extra: Annotated[None, Depends(_touch)]) -> dict:
        return {"ran": True}

    app.get("/x", dependencies=[Depends(_guard)])(handler)
    wrapped = app.routes[0].upstream.handler
    run(wrapped(FakeRequest(headers={"X-Token": "secret"})))
    assert _guard_log == ["guard", "touch"]


def test_route_dependencies_field_and_upstream_merge():
    """Route.dependencies 合并进 upstream.dependencies；handler 用全部依赖重新编译。"""
    async def handler():
        return "ok"

    dep = Depends(_touch)
    route = Route(path="/x", dependencies=[dep], upstream=Upstream.local(handler))
    assert route.upstream.dependencies == [dep]
    assert route.service.targets[0].upstream is route.upstream
    assert route.upstream.handler.__pyrox_original__ is handler
    run(route.upstream.handler(FakeRequest()))
    assert _guard_log == ["touch"]


def test_route_dependencies_are_idempotent_on_revalidation():
    """重复 model_validate 同一实例不重复追加依赖，也不重复包装 handler。"""
    async def handler():
        return "ok"

    dep = Depends(_touch)
    route = Route(path="/x", dependencies=[dep], upstream=Upstream.local(handler))
    wrapped = route.upstream.handler
    for _ in range(3):
        route = Route.model_validate(route)
    assert route.dependencies == [dep]
    assert route.upstream.dependencies == [dep]
    assert route.upstream.handler is wrapped
    run(wrapped(FakeRequest()))
    assert _guard_log == ["touch"]


def test_route_dependencies_via_model_validate():
    """``Route.model_validate({...})`` 与直接构造同样合并依赖。"""
    async def handler():
        return "ok"

    dep = Depends(_touch)
    route = Route.model_validate({"path": "/x", "dependencies": [dep], "upstream": {"kind": "local", "handler": handler}})
    assert route.upstream.dependencies == [dep]
    run(route.upstream.handler(FakeRequest()))
    assert _guard_log == ["touch"]


def test_upstream_local_dependencies_keyword():
    """``Upstream.local(handler, dependencies=[...])`` 直接带上路由级依赖。"""
    async def handler():
        return "ok"

    dep = Depends(_touch)
    up = Upstream.local(handler, dependencies=[dep])
    assert up.dependencies == [dep]
    run(up.handler(FakeRequest()))
    assert _guard_log == ["touch"]
    # 重新验证：从 __pyrox_original__ 重新编译，依赖不翻倍。
    again = Upstream.model_validate(up)
    assert again.dependencies == [dep]
    _guard_log.clear()
    run(again.handler(FakeRequest()))
    assert _guard_log == ["touch"]


def test_upstream_dependencies_rejected_when_not_depends_marker():
    async def handler():
        return "ok"

    with pytest.raises(ValidationError):
        Upstream.local(handler, dependencies=["not-a-marker"])


def test_decorator_dependencies_in_metadata_and_collect_routes():
    """装饰器的 dependencies 写进 ROUTE_ATTR 元数据，collect_routes 读到它。"""
    dep = Depends(_touch)

    @get("/a", dependencies=[dep])
    async def a(): ...

    @post("/b", dependencies=[dep])
    async def b(): ...

    @delete("/c")
    async def c(): ...

    assert getattr(a, "__pyrox_route__")["dependencies"] == [dep]
    assert getattr(c, "__pyrox_route__")["dependencies"] == []

    from pyrox.http import collect_routes

    routes = collect_routes(a, b, c)
    assert [r.upstream.dependencies for r in routes] == [[dep], [dep], []]
    assert [r.dependencies for r in routes] == [[dep], [dep], []]


def test_all_app_decorators_accept_dependencies():
    """App.get/post/put/patch/delete/route 都接受 dependencies。"""
    app = App()
    dep = Depends(_touch)
    for name, deco in (("get", app.get), ("post", app.post), ("put", app.put), ("patch", app.patch), ("delete", app.delete)):
        deco(f"/{name}", dependencies=[dep])(lambda: None)
    app.route("/route", ["GET", "POST"], dependencies=[dep])(lambda: None)
    assert all(r.dependencies == [dep] and r.upstream.dependencies == [dep] for r in app.routes)
    assert len(app.routes) == 6


def test_include_with_dependencies_applies_to_every_route():
    """``app.include(router, dependencies=[...])``：每条路由都带上依赖，与 prefix 叠加。"""
    router = Router()
    touch = Depends(_touch)

    @router.get("/me")
    async def me():
        return "me"

    @router.get("/other", dependencies=[touch])
    async def other():
        return "other"

    app = App()
    guard = Depends(_guard)
    app.include(router, prefix="/api", dependencies=[guard])
    assert [r.paths for r in app.routes] == [["/api/me"], ["/api/other"]]
    assert app.routes[0].dependencies == [guard]
    # 路由自己的依赖在前，include 的在后。
    assert app.routes[1].dependencies == [touch, guard]
    assert app.routes[1].upstream.dependencies == app.routes[1].dependencies

    # 原 Router 的路由不受影响。
    assert router.routes[0].dependencies == []
    assert router.routes[0].paths == ["/me"]

    with pytest.raises(HTTPException):
        run(app.routes[0].upstream.handler(FakeRequest(headers={"X-Token": "nope"})))
    assert run(app.routes[0].upstream.handler(FakeRequest(headers={"X-Token": "secret"}))) == "me"


def test_include_without_dependencies_keeps_upstream_identity():
    """include 不带 dependencies 时不重新编译，路由仍共享原来的 upstream 实例。"""
    router = Router()

    @router.get("/me")
    async def me(): ...

    app = App()
    app.include(router)
    assert app.routes[0].upstream is router.routes[0].upstream


def test_resolved_route_with_dependencies_can_be_embedded():
    """带依赖的路由放进 GatewayConfig 后依赖仍在，且不重复追加。"""
    from pyrox.http import GatewayConfig

    async def handler():
        return "ok"

    dep = Depends(_touch)
    route = Route(path="/x", dependencies=[dep], upstream=Upstream.local(handler))
    cfg = GatewayConfig(routes=[route])
    again = GatewayConfig(routes=[route])
    assert cfg.routes[0].upstream.dependencies == [dep]
    assert again.routes[0].upstream.handler is cfg.routes[0].upstream.handler


def test_route_dependencies_with_yield_dependency_clean_up():
    """路由级依赖是生成器时，清理在响应前执行。"""
    events: list[str] = []

    async def get_db():
        events.append("open")
        try:
            yield {"conn": 1}
        finally:
            events.append("close")

    async def handler():
        events.append("handle")
        return "ok"

    route = Route(path="/x", dependencies=[Depends(get_db)], upstream=Upstream.local(handler))
    assert run(route.upstream.handler(FakeRequest())) == "ok"
    assert events == ["open", "handle", "close"]


# ---------------------------------------------------------------------------
# 2. 无标记的 list[T] 查询参数
# ---------------------------------------------------------------------------


async def _plain_tags(tags: list[str] = []) -> dict:
    return {"tags": tags}


async def _plain_ids(ids: list[int]) -> dict:
    return {"ids": ids}


async def _plain_opt(tags: list[str] | None = None) -> dict:
    return {"tags": tags}


async def _plain_tuple(tags: tuple[str, ...]) -> dict:
    return {"tags": list(tags)}


async def _plain_set(tags: set[int] = []) -> dict:
    return {"tags": sorted(tags)}


async def _plain_frozen(tags: frozenset[int]) -> dict:
    return {"tags": sorted(tags)}


def test_unmarked_list_query_param():
    """``tags: list[str] = []``（不写 Query()）按多值查询参数处理。"""
    wrapped = compile_handler(_plain_tags)
    assert run(wrapped(FakeRequest(query_list={"tags": ["a", "b"]}))) == {"tags": ["a", "b"]}
    assert run(wrapped(FakeRequest(query_list={}))) == {"tags": []}


def test_unmarked_list_converts_element_types():
    wrapped = compile_handler(_plain_ids)
    result = run(wrapped(FakeRequest(query_list={"ids": ["1", "2"]})))
    assert result == {"ids": [1, 2]} and all(isinstance(i, int) for i in result["ids"])
    from pyrox._signature import InvalidParameter

    with pytest.raises(InvalidParameter):
        run(wrapped(FakeRequest(query_list={"ids": ["x"]})))
    with pytest.raises(Exception):
        run(wrapped(FakeRequest(query_list={})))  # 没有默认值：缺失即报错


def test_unmarked_optional_list_is_none_when_absent():
    wrapped = compile_handler(_plain_opt)
    assert run(wrapped(FakeRequest(query_list={}))) == {"tags": None}
    assert run(wrapped(FakeRequest(query_list={"tags": ["a"]}))) == {"tags": ["a"]}


def test_unmarked_sequence_variants():
    """tuple / set / frozenset 同样支持，元素类型由注解转换。"""
    assert run(compile_handler(_plain_tuple)(FakeRequest(query_list={"tags": ["a", "b"]}))) == {"tags": ["a", "b"]}
    assert run(compile_handler(_plain_set)(FakeRequest(query_list={"tags": ["2", "1"]}))) == {"tags": [1, 2]}
    assert run(compile_handler(_plain_frozen)(FakeRequest(query_list={"tags": ["3", "1"]}))) == {"tags": [1, 3]}


def test_unmarked_list_in_handler_with_other_params():
    """与其他参数混用时，list 参数走 query_list，标量参数走 query。"""

    async def handler(tenant_id: int, tags: list[str] = [], page: int = 1) -> dict:
        return {"tenant_id": tenant_id, "tags": tags, "page": page}

    wrapped = compile_handler(handler)
    req = FakeRequest(path_params={"tenant_id": "7"}, query={"page": "2"}, query_list={"page": ["2"], "tags": ["x", "y"]})
    assert run(wrapped(req)) == {"tenant_id": 7, "tags": ["x", "y"], "page": 2}


async def _path_marked_ids(ids: Annotated[list[int], _PathMarker()]) -> list[int]:
    """写了 Path() 标记的 list 参数：来源由标记决定（路径参数），不走 query_list。"""
    return ids


def test_unmarked_list_ignores_scalar_marker_semantics():
    from pyrox._signature import MissingParameter

    wrapped = compile_handler(_path_marked_ids)
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(query_list={"ids": ["1"]})))


# ---------------------------------------------------------------------------
# 3. 异常处理器
# ---------------------------------------------------------------------------


class ItemNotFound(Exception):
    pass


class SpecialItemNotFound(ItemNotFound):
    pass


async def _raise_not_found():
    raise ItemNotFound("item 42")


async def _raise_special():
    raise SpecialItemNotFound("special")


def test_exception_handler_maps_business_exception_to_response():
    """业务异常 -> 处理器生成的 4xx 响应；handler(exc) 一个参数的写法。"""
    app = App()

    @app.exception_handler(ItemNotFound)
    async def not_found(exc: ItemNotFound) -> Response:
        return JSONResponse({"error": "not_found", "detail": str(exc)}, status_code=404)

    app.get("/x")(_raise_not_found)
    result = run(app.routes[0].upstream.handler(FakeRequest()))
    # JSONResponse 的 Content-Type 与 FastAPI 一致：application/json，不带 charset。
    assert result.to_http() == (404, {"Content-Type": "application/json"}, b'{"error": "not_found", "detail": "item 42"}')


def test_exception_handler_sync_and_two_params():
    """处理器可以是同步函数，也可以声明第二个参数 request。"""
    app = App()
    seen = {}

    @app.exception_handler(ItemNotFound)
    def not_found(exc, request):  # 同步 + (exc, request)
        seen["path"] = request.path
        return {"error": str(exc)}  # 返回字典：按正常响应转换

    app.get("/x")(_raise_not_found)
    assert run(app.routes[0].upstream.handler(FakeRequest())) == {"error": "item 42"}
    assert seen["path"] == "/tenants/42/quota"


def test_exception_handler_subclass_caught_by_most_specific():
    """HTTPException 的子类被更具体的处理器捕获；没有更具体的时走父类的处理器。"""
    app = App()
    hits = []

    class NotModified(HTTPException):
        pass

    async def handler():
        raise SpecialItemNotFound("x")

    async def raise_http():
        raise HTTPException(409, "conflict")

    async def raise_sub():
        raise NotModified(304)

    @app.exception_handler(ItemNotFound)
    async def generic(exc):
        hits.append("generic")
        return JSONResponse({"handler": "generic"}, status_code=404)

    @app.exception_handler(SpecialItemNotFound)
    async def specific(exc):
        hits.append("specific")
        return JSONResponse({"handler": "specific"}, status_code=410)

    @app.exception_handler(304)
    async def not_modified(exc):
        hits.append("304")
        return Response(status_code=304)

    app.get("/a")(handler)
    app.get("/b")(raise_http)
    app.get("/c")(raise_sub)

    assert run(app.routes[0].upstream.handler(FakeRequest())).json_body == {"handler": "specific"}
    # 没有注册 HTTPException 的类处理器：409 原样抛出，由引擎的 error_response 处理。
    with pytest.raises(HTTPException):
        run(app.routes[1].upstream.handler(FakeRequest()))
    # NotModified 是 HTTPException 的子类，但类键 HTTPException 未注册；状态码 304 匹配。
    assert run(app.routes[2].upstream.handler(FakeRequest())).status_code == 304
    assert hits == ["specific", "304"]


def test_exception_handler_status_code_matches_http_exception():
    """``@app.exception_handler(418)`` 匹配 ``HTTPException.status_code``。"""
    app = App()

    async def handler():
        raise HTTPException(418, "teapot")

    @app.exception_handler(418)
    async def teapot(exc: HTTPException) -> Response:
        return JSONResponse({"error": "teapot", "detail": exc.detail}, status_code=418)

    app.get("/x")(handler)
    result = run(app.routes[0].upstream.handler(FakeRequest()))
    assert result.status_code == 418
    assert result.json_body == {"error": "teapot", "detail": "teapot"}


def test_exception_handler_unregistered_exception_propagates():
    """未注册的异常原样抛出。"""
    app = App()

    async def handler():
        raise RuntimeError("boom")

    @app.exception_handler(ItemNotFound)
    async def not_found(exc):
        return JSONResponse({}, status_code=404)

    app.get("/x")(handler)
    with pytest.raises(RuntimeError, match="boom"):
        run(app.routes[0].upstream.handler(FakeRequest()))


def test_exception_handler_errors_propagate():
    """处理器本身抛异常时向上传递，不会再次进入处理器查找。"""
    app = App()

    @app.exception_handler(ItemNotFound)
    async def broken(exc):
        raise ItemNotFound("again")

    @app.exception_handler(RuntimeError)
    async def wrong(exc):
        raise AssertionError("should not be called")

    app.get("/x")(_raise_not_found)
    with pytest.raises(ItemNotFound, match="again"):
        run(app.routes[0].upstream.handler(FakeRequest()))


_dep_events: list[str] = []


async def _get_db_with_events() -> Any:
    _dep_events.append("open")
    try:
        yield {}
    finally:
        _dep_events.append("close")


async def _raise_in_dep() -> None:
    raise ItemNotFound("from dep")


async def _handler_with_failing_dep(db: Annotated[dict, Depends(_get_db_with_events)], x: Annotated[None, Depends(_raise_in_dep)]) -> str:
    return "unreachable"


def test_exception_handler_catches_dependency_errors():
    """依赖抛出的异常同样被处理器捕获；yield 依赖的清理照常执行。"""
    app = App()
    events = _dep_events
    events.clear()

    @app.exception_handler(ItemNotFound)
    async def not_found(exc):
        return JSONResponse({"detail": str(exc)}, status_code=404)

    app.get("/x")(_handler_with_failing_dep)
    result = run(app.routes[0].upstream.handler(FakeRequest()))
    assert result.status_code == 404 and result.json_body == {"detail": "from dep"}
    assert events == ["open", "close"]


def test_exception_handler_registered_after_routes_applies_to_existing():
    """先注册路由、后注册处理器：处理器快照到已有的路由上。"""
    app = App()
    app.get("/x")(_raise_not_found)

    @app.exception_handler(ItemNotFound)
    async def not_found(exc):
        return JSONResponse({"late": True}, status_code=404)

    assert app.routes[0].exception_handlers == {ItemNotFound: not_found}
    assert app.routes[0].upstream.exception_handlers == {ItemNotFound: not_found}
    assert run(app.routes[0].upstream.handler(FakeRequest())).status_code == 404


def test_exception_handler_include_merges_app_handlers():
    """include 时把本应用的异常处理器叠加到合并进来的路由上。"""
    router = Router()

    @router.get("/x")
    async def handler():
        raise ItemNotFound("x")

    app = App()

    @app.exception_handler(ItemNotFound)
    async def not_found(exc):
        return JSONResponse({"from": "app"}, status_code=404)

    app.include(router, prefix="/api")
    r = app.routes[0]
    assert r.paths == ["/api/x"] and r.exception_handlers == {ItemNotFound: not_found}
    assert run(r.upstream.handler(FakeRequest())).status_code == 404
    # 原 Router 的路由没有处理器。
    assert router.routes[0].exception_handlers is None
    with pytest.raises(ItemNotFound):
        run(router.routes[0].upstream.handler(FakeRequest()))


def test_exception_handler_route_without_handler_has_none():
    """没有注册处理器的路由，exception_handlers 为 None，handler 不被额外包装。"""
    async def handler():
        return 1

    app = App()
    app.get("/x")(handler)
    assert app.routes[0].exception_handlers is None
    assert app.routes[0].upstream.exception_handlers is None


def test_exception_handler_rejects_bad_keys_and_values():
    """键必须是异常类或 int 状态码，处理器必须可调用。"""
    from pyrox._signature import SignatureError

    with pytest.raises(SignatureError, match="exception class or an int"):
        apply_exception_handlers(compile_handler(_raise_not_found), {"nope": lambda exc: 1})
    with pytest.raises(SignatureError, match="must be callable"):
        apply_exception_handlers(compile_handler(_raise_not_found), {ItemNotFound: "no"})


def test_apply_exception_handlers_empty_is_identity():
    """handlers 为空时原样返回 wrapper。"""
    wrapped = compile_handler(_raise_not_found)
    assert apply_exception_handlers(wrapped, {}) is wrapped


def test_apply_exception_handlers_keeps_engine_contract():
    """包装后的函数仍满足引擎契约：第一个参数为 req，__pyrox_original__ 可读，compile_handler 幂等。"""
    wrapped = apply_exception_handlers(compile_handler(_raise_not_found), {ItemNotFound: lambda exc: {"e": 1}})
    assert inspect_is_function(wrapped)
    assert first_param_name(wrapped) == "req"
    assert wrapped.__pyrox_original__ is _raise_not_found
    assert compile_handler(wrapped) is wrapped


def inspect_is_function(fn) -> bool:
    import inspect

    return inspect.isfunction(fn)


def test_exception_handler_does_not_swallow_parameter_errors():
    """参数错误（ParameterError）没有注册处理器时原样抛出，由引擎的 error_response 处理。"""
    app = App()
    from pyrox._signature import MissingParameter

    async def handler(page: int):
        return page

    @app.exception_handler(ItemNotFound)
    async def not_found(exc):
        return JSONResponse({}, status_code=404)

    app.get("/x")(handler)
    with pytest.raises(MissingParameter):
        run(app.routes[0].upstream.handler(FakeRequest()))


def test_route_level_exception_handlers_field():
    """Route.exception_handlers 可以直接构造时给出。"""
    async def handler():
        raise ItemNotFound("x")

    async def not_found(exc):
        return JSONResponse({"direct": True}, status_code=404)

    route = Route(path="/x", exception_handlers={ItemNotFound: not_found}, upstream=Upstream.local(handler))
    assert route.upstream.exception_handlers == {ItemNotFound: not_found}
    assert run(route.upstream.handler(FakeRequest())).status_code == 404


# ---------------------------------------------------------------------------
# 4. CORSMiddleware
# ---------------------------------------------------------------------------


def _ctx(method: str = "GET", headers: dict[str, str] | None = None, state: dict | None = None, response_headers: dict[str, str] | None = None) -> dict:
    """与 Rust ``filter_ctx`` 同形状的 ctx：state 共享字典、method、headers（名称为小写）。"""
    ctx = {"state": state if state is not None else {}, "path": "/x", "query": "", "path_params": {}}
    if method is not None:
        ctx["method"] = method
        ctx["headers"] = {k.lower(): v for k, v in (headers or {}).items()}
    if response_headers is not None:
        ctx["response_status"] = 200
        ctx["response_headers"] = response_headers
    return ctx


def test_cors_preflight_short_circuits_with_204():
    """OPTIONS + Access-Control-Request-Method -> 204 + 全部 CORS 头，不进 handler。"""
    cors = CORSMiddleware(allow_origins=["https://x.com"], allow_headers=["X-Token"], max_age=300)
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "x-token"})))
    assert resp is not None
    status, headers, body = resp.to_http()
    assert status == 204 and body == b""
    assert headers["Access-Control-Allow-Origin"] == "https://x.com"
    assert headers["Vary"] == "Origin"
    assert headers["Access-Control-Allow-Methods"] == "GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS"
    assert headers["Access-Control-Allow-Headers"] == "x-token"
    assert headers["Access-Control-Max-Age"] == "300"
    # 预检响应没有 Content-Type。
    assert "Content-Type" not in headers


def test_cors_preflight_disallowed_origin_passes_through():
    cors = CORSMiddleware(allow_origins=["https://x.com"])
    assert run(cors.access(_ctx("OPTIONS", {"Origin": "https://evil.com", "Access-Control-Request-Method": "POST"}))) is None


def test_cors_preflight_disallowed_method_or_header_gets_no_allow_headers():
    """请求的方法或头不在允许列表内时不返回 Allow-Methods / Allow-Headers（浏览器据此拒绝）。"""
    cors = CORSMiddleware(allow_origins=["*"], allow_methods=["GET"], allow_headers=["X-Token"])
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "DELETE"})))
    assert resp is not None and "Access-Control-Allow-Methods" not in resp.headers
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "GET", "Access-Control-Request-Headers": "x-other"})))
    assert resp is not None and "Access-Control-Allow-Headers" not in resp.headers
    assert "Access-Control-Allow-Methods" not in resp.headers


def test_cors_preflight_echoes_headers_when_allow_headers_empty():
    """与 Starlette 一致：allow_headers 为空表示允许全部请求头，预检时回显请求的头；allow_methods=["*"] 同理。"""
    cors = CORSMiddleware(allow_origins=["*"], allow_methods=["*"])
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "PATCH, DELETE", "Access-Control-Request-Headers": "X-B, x-a"})))
    assert resp.headers["Access-Control-Allow-Methods"] == "DELETE, PATCH"
    assert resp.headers["Access-Control-Allow-Headers"] == "x-a, x-b"
    # 配置了 allow_headers 时返回配置的列表（小写）。
    cors = CORSMiddleware(allow_origins=["*"], allow_headers=["X-Token"])
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "GET", "Access-Control-Request-Headers": "x-token"})))
    assert resp.headers["Access-Control-Allow-Headers"] == "x-token"
    assert resp.headers["Access-Control-Allow-Methods"] == "GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS"


def test_cors_non_preflight_request_records_origin():
    """普通请求不在 access 短路，记下允许的 Origin 供 header_filter 使用。"""
    cors = CORSMiddleware(allow_origins=["https://x.com"])
    ctx = _ctx("GET", {"Origin": "https://x.com"})
    assert run(cors.access(ctx)) is None
    assert ctx["state"]["__cors_origin__"] == "https://x.com"
    ctx = _ctx("GET", {"Origin": "https://evil.com"})
    assert run(cors.access(ctx)) is None
    assert "__cors_origin__" not in ctx["state"]
    # 没有 Origin 的普通请求（同源 / curl）什么都不做。
    ctx = _ctx("GET", {})
    assert run(cors.access(ctx)) is None and ctx["state"] == {}


def test_cors_header_filter_adds_allow_origin():
    """header_filter 阶段加 Access-Control-Allow-Origin；非 * 时回显 Origin 并加 Vary。"""
    cors = CORSMiddleware(allow_origins=["https://x.com"], allow_credentials=True, expose_headers=["X-Total"])
    ctx = _ctx(response_headers={"content-type": "application/json"}, state={"__cors_origin__": "https://x.com"})
    assert run(cors.header_filter(ctx)) is None
    h = ctx["response_headers"]
    assert h["Access-Control-Allow-Origin"] == "https://x.com"
    assert h["Access-Control-Allow-Credentials"] == "true"
    assert h["Vary"] == "Origin"
    assert h["Access-Control-Expose-Headers"] == "X-Total"
    assert h["content-type"] == "application/json"  # 原有响应头保留


def test_cors_wildcard_origin_without_credentials_echoes_star():
    """allow_origins=["*"] 且不带凭据：Allow-Origin 为 *，不加 Vary。"""
    cors = CORSMiddleware(allow_origins=["*"])
    ctx = _ctx(response_headers={}, state={"__cors_origin__": "https://anything.com"})
    run(cors.header_filter(ctx))
    assert ctx["response_headers"] == {"Access-Control-Allow-Origin": "*"}
    # 带凭据时 * 无效，必须回显 Origin。
    cors = CORSMiddleware(allow_origins=["*"], allow_credentials=True)
    ctx = _ctx(response_headers={"Vary": "Accept-Encoding"}, state={"__cors_origin__": "https://anything.com"})
    run(cors.header_filter(ctx))
    assert ctx["response_headers"]["Access-Control-Allow-Origin"] == "https://anything.com"
    assert ctx["response_headers"]["Access-Control-Allow-Credentials"] == "true"
    assert ctx["response_headers"]["Vary"] == "Accept-Encoding, Origin"


def test_cors_header_filter_without_origin_is_noop():
    cors = CORSMiddleware(allow_origins=["*"])
    ctx = _ctx(response_headers={"a": "b"}, state={})
    assert run(cors.header_filter(ctx)) is None
    assert ctx["response_headers"] == {"a": "b"}


def test_cors_origin_matching():
    """精确匹配、通配符 ``https://*.example.com``（与 FastAPI 一致：匹配任意深度的子域）、大小写不敏感。"""
    cors = CORSMiddleware(allow_origins=["https://x.com", "https://*.example.com"])
    assert cors.origin_allowed("https://x.com")
    assert cors.origin_allowed("https://x.com".upper())  # 比较时不区分大小写
    assert cors.origin_allowed("https://a.example.com")
    assert cors.origin_allowed("https://a.b.example.com")
    assert not cors.origin_allowed("https://example.com")
    assert not cors.origin_allowed("http://a.example.com")
    assert not cors.origin_allowed("https://evil.com")
    assert not cors.origin_allowed(None) and not cors.origin_allowed("")


def test_cors_is_a_filter_and_wraps_bare_instance():
    """CORSMiddleware 是裸对象：放进 filters 列表自动包装为 Filter，按阶段名被引擎读取。"""
    cors = CORSMiddleware(allow_origins=["*"])
    f = Filter(obj=cors)
    assert f.name == "CORSMiddleware"
    assert callable(cors.access) and callable(cors.header_filter)
    wrapped = Filter.model_validate(cors)
    assert wrapped.obj is cors
    route = Route(path="/x", filters=[cors], upstream=Upstream.local(lambda req: {"ok": True}))
    assert route.filters[0].name == "CORSMiddleware"
    app = App(filters=[cors])
    app.get("/y")(lambda: {"ok": 1})
    assert app.routes[0].filters[0].obj is cors


def test_cors_fastapi_defaults():
    """默认值与 FastAPI 一致：方法为常见七个，max_age=600，不允许凭据。"""
    cors = CORSMiddleware()
    assert cors.allow_methods == ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"]
    assert cors.max_age == 600 and cors.allow_credentials is False and cors.allow_origins == []
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "GET"})))
    assert resp is None  # 默认不允许任何 origin
    cors = CORSMiddleware(allow_origins=["*"], max_age=None)
    resp = run(cors.access(_ctx("OPTIONS", {"Origin": "https://x.com", "Access-Control-Request-Method": "GET"})))
    assert "Access-Control-Max-Age" not in resp.headers


def test_exception_handler_wrapper_is_idempotent_on_revalidation():
    """重新验证已带处理器的 Upstream 时不会重复包装。"""
    async def not_found(exc):
        return JSONResponse({}, status_code=404)

    up = Upstream.local(_raise_not_found, dependencies=[Depends(_touch)])
    up.exception_handlers = {ItemNotFound: not_found}
    wrapped = compile_handler(up.handler, up.dependencies)
    wrapped = apply_exception_handlers(wrapped, up.exception_handlers)
    assert apply_exception_handlers(wrapped, up.exception_handlers) is wrapped
    # 另一组处理器：重新包装。
    assert apply_exception_handlers(wrapped, {RuntimeError: not_found}) is not wrapped
