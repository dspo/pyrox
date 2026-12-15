"""装饰器语法糖：与显式定义 Route 等价。"""

import pytest

from pyrox.gateway import Route, collect_routes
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
