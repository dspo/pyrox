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
