"""handler 的依赖标记：把"从请求的哪里取值"写成参数默认值。

业务开发者在 handler 的参数上写 ``subject = auth_subject()``、``tenant = header("X-Tenant")``，
:mod:`pyrox.signature` 在加载期识别出 :class:`DependsMarker`，运行期调用其中的提取函数。
提取函数统一接受 ``(req, context)`` 两个参数：

- ``req`` 是引擎传入的 :class:`pyrox.signature.Request` 代理对象；
- ``context`` 是引擎在调用 handler 之前写入宿主模块 ``pyrox_host.REQUEST_CONTEXT`` 的字典
  （目前只有 ``traceparent``，将来的 JWT 过滤器会写入 ``auth_subject``）。宿主模块不存在时
  是空字典。
"""

from __future__ import annotations

from typing import Any, Callable, Generic, TypeVar

__all__ = ["DependsMarker", "Depends", "auth_subject", "client_ip", "depends", "header", "trace_id"]


T = TypeVar("T")
T_co = TypeVar("T_co", covariant=True)

# 提取函数的类型：(req, context) -> 值，或返回 awaitable。
Extractor = Callable[[Any, dict[str, Any]], Any]

# W3C trace_id 的长度（十六进制字符数）。
_TRACE_ID_LEN = 32


class DependsMarker(Generic[T_co]):
    """声明该参数由 ``extractor`` 提供。

    ``extractor`` 的签名与 handler 用同一套规则编译：参数可以是 ``Request``、参数标记
    （``Annotated[str, Header()]``）、请求体模型，或者其他依赖（``Annotated[Session, Depends(get_db)]``），
    因此依赖可以嵌套。也接受生成器函数（``yield`` 一次）：``yield`` 之前的代码在请求开始时执行，
    之后的清理代码在响应发出后执行。

    ``use_cache=True``（默认）时，同一请求中相同 ``extractor`` 只执行一次，结果共享给所有
    引用它的参数；``use_cache=False`` 时每次引用都重新执行。
    """

    __slots__ = ("extractor", "use_cache")

    def __init__(self, extractor: Extractor, *, use_cache: bool = True) -> None:
        self.extractor = extractor
        self.use_cache = use_cache

    def __repr__(self) -> str:
        name = getattr(self.extractor, "__name__", repr(self.extractor))
        return f"DependsMarker({name})"


def Depends(extractor: Extractor, *, use_cache: bool = True) -> DependsMarker[Any]:  # noqa: N802 - 对齐 FastAPI 的命名
    """声明依赖：``user: Annotated[User, Depends(get_user)]``。"""
    return DependsMarker(extractor, use_cache=use_cache)


# 旧名，保留兼容。
depends = Depends


def _legacy_depends_removed(extractor: Extractor) -> DependsMarker[Any]:  # pragma: no cover
    raise NotImplementedError
    """通用构造：用自定义的 ``extractor(req, context)`` 提供参数值。

    要让类型检查器知道值的类型，在参数注解上声明：
    ``async def handler(user: User = depends(extract_user))``。
    """
    return DependsMarker(extractor)


def _extract_auth_subject(req: Any, context: dict[str, Any]) -> Any:
    try:
        return context["auth_subject"]
    except KeyError:
        raise RuntimeError(
            "auth_subject 在请求上下文中不可用：需要配置 jwt_auth 过滤器，"
            "并确认路由已应用该过滤器"
        ) from None


def auth_subject() -> DependsMarker:
    """从 Rust JWT 过滤器注入的上下文中取出 subject（已认证主体的标识）。

    过滤器尚未实现；上下文中没有 ``auth_subject`` 键时抛出 :class:`RuntimeError`，
    说明需要配置 ``jwt_auth`` 过滤器。
    """
    return DependsMarker(_extract_auth_subject)


def _extract_client_ip(req: Any, context: dict[str, Any]) -> str | None:
    return req.client_ip


def client_ip() -> DependsMarker:
    """返回发起请求的客户端 IP（``req.client_ip``），取不到时为 None。"""
    return DependsMarker(_extract_client_ip)


def _extract_trace_id(req: Any, context: dict[str, Any]) -> str | None:
    traceparent = context.get("traceparent")
    if not isinstance(traceparent, str) or not traceparent:
        return None
    # W3C 格式：version-trace_id-parent_id-trace_flags，取第二段。
    parts = traceparent.split("-")
    if len(parts) < 2 or len(parts[1]) != _TRACE_ID_LEN:
        return None
    return parts[1]


def trace_id() -> DependsMarker:
    """从上下文的 traceparent 中解析出 trace_id（32 位十六进制），没有时返回 None。"""
    return DependsMarker(_extract_trace_id)


def state(key: str, default: Any = None) -> DependsMarker:
    """读取过滤器在请求生命周期中写入的状态：``ctx["state"][key]``。

    过滤器在 rewrite / access 等阶段执行 ``ctx["state"]["user"] = ...``，
    handler 用 ``user = state("user")`` 取到同一个对象。
    """
    return DependsMarker(lambda req, context: context.get(key, default) if context else default)


def header(name: str, default: str | None = None) -> DependsMarker:
    """从请求头取值：``req.headers.get(name, default)``，名称大小写不敏感。"""
    return DependsMarker(lambda req, context: req.headers.get(name, default))
