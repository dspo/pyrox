"""装饰器语法糖：把 handler 与它的路由声明放在一起。

两种写法等价，装饰器只是 ``Route`` 的另一种表达：

.. code-block:: python

    # 显式定义
    Route(path="/api/users/{id}", methods=["GET"], upstream=Upstream.local(get_user))
    # 装饰器
    @get("/api/users/{id}")
    async def get_user(id: int): ...

装饰后的函数仍然是一个普通的 async 函数，可以直接调用、测试；路由信息挂在它的
``__pyrox_route__`` 属性上，由 :func:`collect_routes` 收集。
"""

from __future__ import annotations

from typing import Callable, TypeVar

from pyrox.config import Filter, Route, Upstream

F = TypeVar("F", bound=Callable)

ROUTE_ATTR = "__pyrox_route__"


def _route(path: str, methods: list[str], filters: list[Filter], priority: int, name: str | None) -> Callable[[F], F]:
    def decorate(fn: F) -> F:
        if hasattr(fn, ROUTE_ATTR):
            raise TypeError(f"{fn.__name__} 已经绑定了路由，一个 handler 只能绑定一条路由")
        setattr(fn, ROUTE_ATTR, dict(path=path, methods=methods, filters=filters, priority=priority, name=name))
        return fn

    return decorate


def get(path: str, *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    """GET（含 HEAD）路由。"""
    return _route(path, ["GET"], filters or [], priority, None)


def post(path: str, *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    return _route(path, ["POST"], filters or [], priority, None)


def put(path: str, *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    return _route(path, ["PUT"], filters or [], priority, None)


def patch(path: str, *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    return _route(path, ["PATCH"], filters or [], priority, None)


def delete(path: str, *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    return _route(path, ["DELETE"], filters or [], priority, None)


def route(path: str, methods: list[str], *, filters: list[Filter] | None = None, priority: int = 0) -> Callable[[F], F]:
    """任意方法的组合。"""
    return _route(path, methods, filters or [], priority, None)


def collect_routes(*modules_or_objs: object) -> list[Route]:
    """从模块或类中收集所有被装饰的 handler，转为 Route 列表。

    传入模块时扫描其顶层函数；传入对象时扫描其属性。顺序与源码中的定义顺序一致。
    """
    import inspect

    routes: list[Route] = []
    seen: set[int] = set()
    for target in modules_or_objs:
        members = inspect.getmembers(target) if inspect.ismodule(target) or inspect.isclass(target) else [(None, target)]
        for _, obj in members:
            if not callable(obj) or id(obj) in seen:
                continue
            meta = getattr(obj, ROUTE_ATTR, None)
            if meta is None:
                continue
            seen.add(id(obj))
            routes.append(
                Route(
                    path=meta["path"],
                    methods=meta["methods"],
                    filters=meta["filters"],
                    priority=meta["priority"],
                    upstream=Upstream.local(handler=obj),
                )
            )
    return routes
