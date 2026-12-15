"""装饰器语法糖：与显式定义 Route 等价。"""

import pytest

from pyrox.http import Route, collect_routes
from pyrox.http import Filter, get, post


class AuthFilter:
    async def access(self, ctx):
        return None


@get("/api/users/{id}")
async def get_user(id: int):
    return {"id": id}


@post("/api/users", filters=[Filter(obj=AuthFilter())])
async def create_user():
    return {"ok": True}


def test_decorator_keeps_function_callable():
    import asyncio

    assert asyncio.run(get_user(42)) == {"id": 42}


def test_collect_routes_builds_routes():
    routes = collect_routes(get_user, create_user)
    assert len(routes) == 2
    first, second = routes
    assert first.paths == ["/api/users/{id}"]
    assert first.methods == ["GET"]
    assert first.upstream.handler is not None
    assert second.paths == ["/api/users"]
    assert second.methods == ["POST"]
    assert len(second.filters) == 1
    assert second.filters[0].name == "AuthFilter"


def test_one_handler_one_route():
    with pytest.raises(TypeError):
        @get("/a")
        @get("/b")
        async def handler():
            ...


def test_app_collects_routes():
    """app = App()；@app.get 注册路由，app.routes 可交给 GatewayConfig。对应 FastAPI 的 app。"""
    from pyrox.http import App, GatewayConfig

    app = App()

    @app.get("/users/{id}")
    async def get_user(id: int): ...

    @app.post("/users", filters=[AuthFilter()])
    async def create_user(): ...

    routes = app.routes
    assert [r.paths for r in routes] == [["/users/{id}"], ["/users"]]
    assert [r.methods for r in routes] == [["GET"], ["POST"]]
    assert len(routes[1].filters) == 1
    # 可以直接组装为网关配置
    cfg = GatewayConfig(routes=app.routes)
    assert len(cfg.routes) == 2


def test_app_include_with_prefix():
    """Router 分组后 include 到 app，对应 include_router(prefix=...)。"""
    from pyrox.http import App, Router

    router = Router()

    @router.get("/me")
    async def me(): ...

    app = App()
    app.include(router, prefix="/api")
    assert app.routes[0].paths == ["/api/me"]


def test_response_model_validates_and_filters():
    """response_model 校验返回值、过滤多余字段、转换类型；校验失败抛 ResponseValidationError。"""
    from typing import Any

    from pydantic import BaseModel

    from pyrox.http import App, ResponseValidationError, Route

    class Item(BaseModel):
        name: str
        price: float = 0.0

    app = App()

    @app.get("/item", response_model=Item)
    async def item() -> dict:
        return {"name": "apple", "price": "3.5", "secret": "dropped"}

    route: Route = app.routes[0]
    validate = route.response_validator()
    assert validate is not None
    assert validate({"name": "apple", "price": "3.5", "secret": "dropped"}) == {"name": "apple", "price": 3.5}
    with pytest.raises(ResponseValidationError):
        validate({"price": 1.0})  # 缺少 name


def test_response_model_optional_for_list():
    """response_model 接受 TypeAdapter 支持的类型，例如 list[Item]。"""
    from pydantic import BaseModel

    from pyrox.http import App

    class Item(BaseModel):
        name: str

    app = App()

    @app.get("/items", response_model=list[Item])
    async def items() -> list[dict]:
        return [{"name": "a", "x": 1}, {"name": "b"}]

    validate = app.routes[0].response_validator()
    assert validate([{"name": "a", "x": 1}, {"name": "b"}]) == [{"name": "a"}, {"name": "b"}]


# ---------------------------------------------------------------------------
# 路由名与 url_for
# ---------------------------------------------------------------------------


def test_route_name_field_and_decorator_name():
    """Route 有 name 字段；装饰器的 name 参数写入 meta，collect_routes 读到它。"""
    from pyrox.http import Route

    assert Route(path="/x").name is None
    assert Route(path="/x", name="x").name == "x"

    @get("/api/users/{id}", name="user")
    async def named_user(id: int): ...

    meta = getattr(named_user, "__pyrox_route__")
    assert meta["name"] == "user"
    assert collect_routes(named_user)[0].name == "user"

    @get("/api/anonymous")
    async def anonymous(): ...

    assert collect_routes(anonymous)[0].name is None


def test_app_decorators_accept_name():
    """app.get / post / route 的 name 参数写入 Route.name。"""
    from pyrox.http import App

    app = App()

    @app.get("/users/{id}", name="user")
    async def user(id: int): ...

    @app.post("/users", name="create_user")
    async def create(): ...

    @app.route("/misc", ["GET", "POST"], name="misc")
    async def misc(): ...

    assert [r.name for r in app.routes] == ["user", "create_user", "misc"]


def test_url_for_fills_path_params():
    """app.url_for(name, **params)：{id} 替换为 str(params["id"])，多余参数忽略。"""
    from pyrox.http import App

    app = App()

    @app.get("/users/{id}/orders/{order_id}", name="order")
    async def order(id: int, order_id: int): ...

    assert app.url_for("order", id=42, order_id="7") == "/users/42/orders/7"
    assert app.url_for("order", id=1, order_id=2, unused="x") == "/users/1/orders/2"


def test_url_for_wildcard_joins_segments():
    """{*rest} 替换为各段的 / 连接：接受列表或字符串。"""
    from pyrox.http import App

    app = App()

    @app.get("/files/{*rest}", name="files")
    async def files(): ...

    assert app.url_for("files", rest=["a", "b", "c"]) == "/files/a/b/c"
    assert app.url_for("files", rest="a/b") == "/files/a/b"
    assert app.url_for("files", rest=["x"]) == "/files/x"


def test_url_for_unknown_name_and_missing_param_raise_key_error():
    from pyrox.http import App

    app = App()

    @app.get("/users/{id}", name="user")
    async def user(id: int): ...

    with pytest.raises(KeyError, match="no route named"):
        app.url_for("missing")
    with pytest.raises(KeyError):
        app.url_for("user")  # 缺少 id


def test_url_for_sees_included_routes_with_prefix():
    """include 合并进来的路由按合并后的路径（带 prefix）反查。"""
    from pyrox.http import App, Router

    router = Router()

    @router.get("/me", name="me")
    async def me(): ...

    app = App()
    app.include(router, prefix="/api")
    assert app.url_for("me") == "/api/me"
    # Router 自己也保留这条路由，只是没有 prefix。
    assert router.url_for("me") == "/me"


def test_url_for_matches_registered_axum_path():
    """url_for 生成的路径与引擎注册的 Axum 路由模式一致：带前导斜杠，不含通配花括号。"""
    from pyrox.http import App

    app = App()

    @app.get("/a/{x}/b/{y}", name="ab")
    async def ab(x: str, y: str): ...

    url = app.url_for("ab", x="1", y="2")
    assert url.startswith("/") and "{" not in url and url == "/a/1/b/2"
