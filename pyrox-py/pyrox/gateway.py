"""网关拓扑：Route → Service → Upstream。

提供类似 APISIX / Spring Cloud Gateway 的配置体验::

    from pyrox.gateway import GatewayConfig, Route, Upstream
    CONFIG = GatewayConfig(
        routes=[Route(path="/api/*", upstream=Upstream.remote(nodes=[Node(addr="10.0.0.1:8080")]))],
        )

路由也可以在 ``pyrox.http`` 中用装饰器声明，由 ``collect_routes`` 收集后与这里的显式定义混用。
"""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any, Callable, Literal

from pydantic import BaseModel, Field, PrivateAttr, field_validator, model_validator
from pyrox._signature import compile_handler
from pyrox.http import Filter, ROUTE_ATTR  # 字段类型与装饰器元数据的契约；开发者从 pyrox.http 导入


__all__ = ["GatewayConfig", "Node", "Route", "Service", "Upstream", "WeightedTarget"]

# RFC 9110 §5.1：HTTP 方法名是一个 token，由 tchar 组成，区分大小写。
# 标准方法名全大写；这里只要求它是合法 token，不限定在已知方法之内，
# 以便网关能转发业务自定义的方法。
_TCHAR = r"[!#$%&'*+\-.^_`|~0-9A-Za-z]"
_METHOD_TOKEN_RE = re.compile(rf"^{_TCHAR}+$")


__all__ = [
    "GatewayConfig", "Route", "Service", "Upstream", "Node", "WeightedTarget", "collect_routes",
]


class Node(BaseModel):
    """远程 Upstream 的一个节点地址。"""

    addr: str  # 形如 "host:port"
    weight: int = Field(default=1, ge=0)  # 必须 >= 0
    priority: int = 0  # 数值越大越优先


class Upstream(BaseModel):
    """流量的最终去向。``remote`` 转发到远端集群，``local`` 调用进程内的 async 函数，
    ``static`` 提供磁盘上的静态文件。"""

    kind: Literal["remote", "local", "static"]

    # remote 专用
    nodes: list[Node] = []
    pass_host: Literal["pass", "node", "rewrite"] = "pass"
    upstream_host: str | None = None

    # local 专用
    handler: Callable | None = None  # 一个 async 函数

    # static 专用：目录的绝对路径
    directory: str | None = None

    @classmethod
    def remote(
        cls,
        nodes: list[Node],
        pass_host: Literal["pass", "node", "rewrite"] = "pass",
        upstream_host: str | None = None,
    ) -> Upstream:
        """构造一个远程 Upstream。``pass_host="rewrite"`` 时必须提供 ``upstream_host``。"""
        return cls(
            kind="remote",
            nodes=nodes,
            pass_host=pass_host,
            upstream_host=upstream_host,
        )

    @classmethod
    def local(cls, handler: Callable) -> Upstream:
        """构造一个本地 Upstream，``handler`` 是一个 async 函数。

        ``handler`` 会经 :func:`pyrox.signature.compile_handler` 处理（在验证器中，因此
        直接构造与 ``model_validate`` 也不例外）：按函数签名声明参数的 handler 被替换为
        一个第一个参数名为 ``req`` 的包装函数，引擎据此传入 Request 对象，包装函数再按
        加载期生成的计划提取参数；不需要绑定的 handler（第一个参数已经是 ``req`` 且只有
        这一个参数）原样保存。
        """
        return cls(kind="local", handler=handler)

    @classmethod
    def static(cls, directory: str | Path) -> Upstream:
        """构造一个静态文件 Upstream：请求路径对应 ``directory`` 下的文件。

        ``directory`` 相对于配置文件所在的目录解析。未命中的路径返回 404，不会落到其他路由。
        """
        return cls(kind="static", directory=str(directory))

    @model_validator(mode="after")
    def _check_kind(self) -> Upstream:
        if self.kind == "remote":
            if not self.nodes:
                raise ValueError("remote upstream must have at least one node")
        elif self.kind == "static":
            if not self.directory:
                raise ValueError("static upstream must have a directory")
        else:
            if self.handler is None:
                raise ValueError("local upstream must have a handler")
            if not callable(self.handler):
                raise ValueError("local upstream handler must be callable")
            # 把按签名声明参数的 handler 包装成第一个参数为 req 的函数。对已经是包装函数
            # （或本来就不需要绑定）的 handler，compile_handler 原样返回，因此重复验证
            # 不会重复包装。签名无法编译时抛 SignatureError，由 pydantic 包成 ValidationError。
            self.handler = compile_handler(self.handler)
        if self.pass_host == "rewrite" and not self.upstream_host:
            raise ValueError("upstream_host is required when pass_host is 'rewrite'")
        return self


class WeightedTarget(BaseModel):
    """Service 分流的一个目标及其权重。"""

    upstream: Upstream
    weight: int = Field(default=1, gt=0)  # 必须 > 0



class Service(BaseModel):
    """把流量按权重分发到一个或多个 Upstream。"""

    targets: list[WeightedTarget] = []  # 构造后至少有一个元素
    filters: list[Filter] = []

    @model_validator(mode="after")
    def _check_targets(self) -> Service:
        if not self.targets:
            raise ValueError("service must have at least one target")
        return self


class Route(BaseModel):
    """一条请求匹配规则，只指向一个 Service。

    ``paths`` 与 ``path`` 至少提供一个，同时提供时合并。目标可以是一个已有的
    ``service``，或者内联一个 ``upstream``；后者（以及二者都不提供时）由框架
    生成一个匿名的 Service，保证 ``service`` 字段总能读到。
    """

    paths: list[str] = []
    path: str | None = None
    methods: list[str] = []  # 形如 ["GET", "POST"]，为空表示全部允许
    priority: int = 0

    service: Service | None = None
    upstream: Upstream | None = None
    filters: list[Filter] = []

    # 标记本实例是否已经完成过匿名 Service 的生成。
    #
    # pydantic 把一个已构造的模型嵌入父模型（例如放进 GatewayConfig.routes）时，
    # 会保留实例本身，但仍会重新执行 mode="after" 验证器。解析过的 Route 同时
    # 带有 service 与 upstream，若不区分就会误报「二者不能同时提供」。
    # 这个私有属性不参与序列化，Rust 侧看不到它。
    _resolved: bool = PrivateAttr(default=False)

    @field_validator("methods")
    @classmethod
    def _check_methods(cls, methods: list[str]) -> list[str]:
        normalized = []
        for method in methods:
            if not _METHOD_TOKEN_RE.match(method):
                raise ValueError(f"invalid HTTP method name: {method!r}")
            normalized.append(method.upper())
        return normalized

    @model_validator(mode="after")
    def _resolve(self) -> Route:
        if not self.paths and not self.path:
            raise ValueError("route must provide at least one of 'paths' or 'path'")

        if self._resolved:
            # 已经解析过：这是对既有实例的重新验证，保持原样。
            return self

        if self.service is not None and self.upstream is not None:
            # 二者同时出现有两种来源：
            #   1. 已经解析过的 Route 被 model_dump() 后重新加载（service 是由 upstream
            #      派生的匿名 Service），这是合法的往返，不能误报；
            #   2. 用户真的同时指定了一个独立的 service 和一个 upstream，这是冲突。
            # 匿名 Service 的形状是固定的：恰好一个目标，且该目标就是 upstream 本身。
            if not self._is_anonymous_service(self.service):
                raise ValueError("route cannot set both 'service' and 'upstream'")

        if self.service is None:
            # 匿名 Service。它是唯一允许 targets 为空的例外，所以绕过校验构造。
            targets = [WeightedTarget(upstream=self.upstream)] if self.upstream is not None else []
            self.service = Service.model_construct(targets=targets)

        if self.path is not None:
            # 合并 paths 与 path；合并后 path 不再单独保留，避免 Rust 侧重复读取。
            self.paths = [*self.paths, self.path]
            self.path = None

        self._resolved = True
        return self

    def _is_anonymous_service(self, service: Service) -> bool:
        """"service" 是否就是由 "self.upstream" 派生出来的匿名 Service。"""
        targets = service.targets
        return len(targets) == 1 and targets[0].upstream == self.upstream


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


class GatewayConfig(BaseModel):
    """一个网关实例的完整拓扑。"""

    routes: list[Route] = []
    filters: list[Filter] = []  # 全局过滤器，对所有路由生效
    filters: list[Filter] = []  # 全局过滤器，对所有路由生效
