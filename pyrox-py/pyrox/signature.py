"""基于函数签名的参数绑定：加载期解析签名，运行期按计划提取。

业务开发者按需在 async handler 的函数签名中声明参数，例如::

    class ChatRequest(BaseModel):
        model: str
        messages: list[dict]

    async def chat(
        req: Request,
        tenant_id: int,                 # 路径或查询参数，按注解转换
        body: ChatRequest,              # 请求体：await req.body.json() 后校验
        page: int = 1,                  # 查询参数，带默认值
        dry_run: bool = False,          # 布尔查询参数
        subject = auth_subject(),       # 依赖：extractor(req, context)
        fwd = header("X-Forwarded-For"),
    ):
        ...

:func:`compile_handler` 在**加载期**解析这个签名并生成一份提取计划，返回一个第一个参数
固定命名为 ``req`` 的包装函数（引擎据此把 Request 代理对象交给它）。运行期包装函数只做
计划里写明的查找、转换与调用，不做任何反射（不再调用 ``inspect``、``get_type_hints`` 等）。

参数来源的判定优先级（高者先）：

1. 注解为 :class:`Request` 或参数名为 ``req``：直接传入 Request 对象。最多一个。
2. 默认值是 :class:`pyrox.depends.DependsMarker`：调用 ``extractor(req, context)``。
   ``context`` 是引擎写入 ``pyrox_host.REQUEST_CONTEXT`` 的字典。
3. 参数名在路由的路径参数中：从 ``req.path_params`` 取值并按注解转换。由于加载期不知道
   路由模式，这一类与第 5 类在运行期合并判断：先查 ``req.path_params``，再查 ``req.query``。
4. 注解是 ``pydantic.BaseModel`` 的子类：``await req.body.json()`` 后 ``model_validate``。
   最多一个。校验失败抛出 :class:`ValidationError`。
5. 注解是 ``str`` / ``int`` / ``float`` / ``bool``，或没有注解但有默认值：取查询参数
   ``req.query.get(name, default)`` 并按注解转换；缺失抛出 :class:`MissingParameter`，
   转换失败抛出 :class:`InvalidParameter`。

不属于任何一类的参数（没有注解也没有默认值）在加载期报错，提示开发者无法推断来源。

包装函数不捕获这些异常，由上层用 :func:`error_response` 统一转换为 HTTP 响应。
"""

from __future__ import annotations

import importlib
import inspect
import pydantic
import types
import typing
from typing import TYPE_CHECKING, Any, Callable

from pyrox.depends import DependsMarker
from pyrox.http import JSONResponse, Response

__all__ = [
    "Request",
    "ParameterError",
    "ValidationError",
    "InvalidParameter",
    "MissingParameter",
    "SignatureError",
    "HTTPError",
    "compile_handler",
    "error_response",
]


class Headers:
    """请求头集合：``get(name, default=None)`` 名称大小写不敏感，支持 ``"Name" in headers``。"""

    def get(self, name: str, default: str | None = None) -> str | None: ...
    def __contains__(self, name: str) -> bool: ...


class Body:
    """请求体，按需读取。重复调用返回相同结果。"""

    async def json(self) -> Any: ...
    async def form(self) -> dict[str, str]: ...
    async def bytes(self) -> bytes: ...


class Request:
    """handler 的第一个参数：由 Rust 引擎提供的请求代理对象。

    这个类**只用于类型注解**，运行期并不会创建它的实例——引擎传入的是 Rust 实现的代理
    对象。下面的属性声明既是接口文档，也让 IDE 与类型检查器识别它们。
    """

    if TYPE_CHECKING:
        method: str                      # 请求方法，例如 "GET"
        path: str                        # 匹配到的请求路径
        query_string: str                # 原始查询字符串
        host: str | None                 # Host 头
        client_ip: str | None            # 客户端 IP
        content_type: str | None         # Content-Type 头
        query: dict[str, str]            # 已解析的查询参数
        headers: Headers                 # get(name, default=None)，名称大小写不敏感；支持 "Name" in headers
        path_params: dict[str, str]      # 路由模式中的路径参数，例如 {"tenant_id": "42"}
        body: Body                       # 按需读取：await body.json() / await body.form() / await body.bytes()


# ---------------------------------------------------------------------------
# 异常
# ---------------------------------------------------------------------------


class ParameterError(Exception):
    """参数提取失败的基类：请求本身有问题，应映射为 4xx，而不是 500。"""


class HTTPError(ParameterError):
    """依赖或过滤器主动以某个状态码结束请求，例如未登录时 401。

    ``detail`` 可以是字符串，也可以是要原样返回 JSON 的字典。
    """

    def __init__(self, status_code: int, detail: Any = None) -> None:
        self.status_code = status_code
        self.detail = detail if detail is not None else http_status_phrase(status_code)
        super().__init__(str(self.detail))


def http_status_phrase(code: int) -> str:
    import http

    return http.HTTPStatus(code).phrase


class ValidationError(ParameterError):
    """请求体不符合 Pydantic 模型。``errors`` 是 Pydantic 的错误列表。"""

    def __init__(self, model: type, errors: list[dict[str, Any]]) -> None:
        self.model = model
        self.errors = errors
        super().__init__(f"request body does not match {model.__name__}")

    def __str__(self) -> str:
        return f"{super().__str__()}: {self.errors}"


class InvalidParameter(ParameterError):
    """参数值的类型转换失败，例如 ``int("abc")``。"""

    def __init__(self, name: str, value: Any, target: Any) -> None:
        self.name = name
        self.value = value
        self.target = target
        target_name = getattr(target, "__name__", repr(target))
        super().__init__(f"parameter {name!r} is not a valid {target_name}: {value!r}")


class MissingParameter(ParameterError):
    """必填的参数（路径或查询）没有提供。"""

    def __init__(self, name: str) -> None:
        self.name = name
        super().__init__(f"missing required parameter: {name!r}")


class SignatureError(TypeError):
    """handler 的签名无法编译：在加载期抛出，让配置在启动时即失败。"""


# ---------------------------------------------------------------------------
# 运行期的提取步骤
#
# 每个参数在加载期被编译为一个 step：``extract(req, context) -> awaitable[value]``。
# 这些 extract 都是小的闭包，生成时已经把类型、默认值等常量绑定进去，运行期不再做
# 任何判断。
# ---------------------------------------------------------------------------

_EMPTY = inspect.Signature.empty
_TRUE_VALUES = frozenset({"true", "1", "yes", "on"})
_FALSE_VALUES = frozenset({"false", "0", "no", "off", ""})
# 注解为这些基础类型时按"路径 / 查询参数"处理。
_PRIMITIVES = (str, int, float, bool)

Extractor = Callable[[Any, dict[str, Any]], Any]


def _convert_bool(name: str, raw: str) -> bool:
    lowered = raw.lower()
    if lowered in _TRUE_VALUES:
        return True
    if lowered in _FALSE_VALUES:
        return False
    raise InvalidParameter(name, raw, bool)


def _convert(name: str, raw: str, target: Any) -> Any:
    """把字符串 ``raw`` 转成 ``target`` 类型；``target`` 为 None 或 str 时原样返回。

    转换失败抛出 :class:`InvalidParameter`。
    """
    if target is None or target is str:
        return raw
    if target is bool:
        return _convert_bool(name, raw)
    try:
        return target(raw)
    except (TypeError, ValueError):
        raise InvalidParameter(name, raw, target) from None


def _step_request() -> Extractor:
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        return req

    return extract


def _step_depends(marker: DependsMarker) -> Extractor:
    extractor = marker.extractor

    async def extract(req: Any, context: dict[str, Any]) -> Any:
        value = extractor(req, context)
        if inspect.isawaitable(value):
            value = await value
        return value

    return extract


def _step_param(name: str, target: Any, has_default: bool, default: Any) -> Extractor:
    """路径参数与查询参数：先查 ``req.path_params``，再查 ``req.query``。"""
    if has_default:
        async def extract(req: Any, context: dict[str, Any]) -> Any:
            raw = req.path_params.get(name)
            if raw is None:
                raw = req.query.get(name)
            if raw is None:
                return default
            return _convert(name, raw, target)
    else:
        async def extract(req: Any, context: dict[str, Any]) -> Any:
            raw = req.path_params.get(name)
            if raw is None:
                raw = req.query.get(name)
            if raw is None:
                raise MissingParameter(name)
            return _convert(name, raw, target)

    return extract


def _step_body(model: Any) -> Extractor:
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        data = await req.body.json()
        try:
            return model.model_validate(data)
        except pydantic.ValidationError as exc:
            raise ValidationError(model, exc.errors()) from None

    return extract


# ---------------------------------------------------------------------------
# 加载期：解析签名
# ---------------------------------------------------------------------------


def _resolve_annotations(fn: types.FunctionType) -> dict[str, Any]:
    """返回参数名到注解对象的映射；解析不了的注解保留为字符串。

    模块使用 ``from __future__ import annotations`` 时注解是字符串，需要求值才能与
    ``Request``、``BaseModel`` 等类比较。``get_type_hints`` 能处理大多数情况；它对
    无法解析的前向引用会整体报错，这时退回到对单个注解求值。
    """
    try:
        # include_extras=True 保留 Annotated[T, ...] 中的 metadata：依赖通常写在 Annotated 里。
        return typing.get_type_hints(fn, include_extras=True)
    except Exception:
        pass
    resolved: dict[str, Any] = {}
    raw = getattr(fn, "__annotations__", {}) or {}
    globals_ = getattr(fn, "__globals__", {})
    for name, annotation in raw.items():
        if isinstance(annotation, str):
            try:
                annotation = eval(annotation, globals_)  # noqa: S307 - 加载期求值类型注解
            except Exception:
                pass  # 保留字符串，按"无法识别的注解"处理
        resolved[name] = annotation
    return resolved


def _is_request(annotation: Any) -> bool:
    """注解是 :class:`Request`，或者只是名称为 ``Request``（包括尚未解析的字符串注解）。"""
    if annotation is Request:
        return True
    if isinstance(annotation, str):
        return annotation.strip() == "Request"
    return getattr(annotation, "__name__", None) == "Request"


def _is_body(annotation: Any) -> bool:
    return isinstance(annotation, type) and issubclass(annotation, pydantic.BaseModel)


def _unwrap_annotated(annotation: Any) -> tuple[Any, list[Any]]:
    """拆开 ``Annotated[T, ...]``：返回 (T, metadata)。不是 Annotated 时 metadata 为空。

    依赖的推荐写法是 ``user: Annotated[User, require_user()]``——类型检查器据此知道
    ``user`` 是 ``User``，框架从 metadata 中找到 DependsMarker。
    """
    if typing.get_origin(annotation) is not typing.Annotated:
        return annotation, []
    args = typing.get_args(annotation)
    return args[0], list(args[1:])


def _is_primitive(annotation: Any) -> bool:
    return annotation in _PRIMITIVES


def _compile_parameter(fn_name: str, name: str, annotation: Any, default: Any) -> Extractor | None:
    """把一个参数编译为提取函数；返回 None 表示该参数就是 ``req``。

    抛出 :class:`SignatureError` 表示签名无法编译。
    """
    has_default = default is not _EMPTY
    # Annotated[T, marker, ...]：类型是 T，依赖在 metadata 中。
    annotation, metadata = _unwrap_annotated(annotation)

    # 1. 依赖标记：作为默认值，或作为 Annotated 的 metadata。
    #    值的类型由依赖保证，注解只用于类型检查；先于 Request 判断，Annotated[Request, dep] 也是依赖。
    if isinstance(default, DependsMarker):
        return _step_depends(default)
    for meta in metadata:
        if isinstance(meta, DependsMarker):
            return _step_depends(meta)

    # 2. Request 对象
    if _is_request(annotation) or name == "req":
        return None

    # 4. Pydantic 模型（请求体）
    if _is_body(annotation):
        return _step_body(annotation)

    # 3 / 5. 路径参数与查询参数：基础类型注解，或没有注解但有默认值
    if _is_primitive(annotation):
        return _step_param(name, annotation, has_default, default)
    if annotation is _EMPTY and has_default:
        return _step_param(name, None, True, default)

    # 不属于任何一类。
    if annotation is _EMPTY:
        raise SignatureError(
            f"cannot infer where parameter {name!r} of handler {fn_name!r} comes from: "
            f"annotate it with a pydantic model (request body) or str/int/float/bool "
            f"(path or query parameter), annotate it as Request, or give it a default value"
        )
    raise SignatureError(
        f"unsupported annotation {annotation!r} for parameter {name!r} of handler {fn_name!r}: "
        f"use Request, a pydantic BaseModel, str/int/float/bool, or a DependsMarker default"
    )


def compile_handler(fn: types.FunctionType) -> types.FunctionType:
    """分析 async handler 的签名，返回一个包装函数。

    包装函数的第一个参数固定命名为 ``req``，因此引擎会把 Request 对象交给它；它在运行期
    按加载期生成的计划提取参数，然后以关键字参数调用原函数。

    如果原函数的签名不需要任何绑定（第一个参数已经命名为 ``req``，且只有一个参数），
    直接返回原函数。
    """
    if not callable(fn):
        raise SignatureError(f"handler is not callable: {fn!r}")
    fn_name = getattr(fn, "__name__", repr(fn))

    try:
        parameters = list(inspect.signature(fn).parameters.values())
    except (TypeError, ValueError) as exc:
        raise SignatureError(f"cannot inspect handler signature: {exc}") from None

    for param in parameters:
        if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            raise SignatureError(
                f"handler {fn_name!r} must not declare *args or **kwargs: "
                f"parameter {param.name!r} cannot be bound from the request"
            )

    # 只有一个参数、就是 req、且不是仅关键字参数：引擎本来就会把 Request 交给它，无需包装。
    if (
        len(parameters) == 1
        and parameters[0].kind is inspect.Parameter.POSITIONAL_OR_KEYWORD
        and parameters[0].name == "req"
    ):
        return fn

    # 兼容写法：第一个参数命名为 ctx 之类的名称且注解为 dict 时，引擎会传入字典，
    # 不做任何参数绑定，原函数直接交给引擎。这样按签名声明与字典两种写法可以并存。
    # 需要注意，需要绑定的 handler 往往以业务参数开头（如 tenant_id: int），
    # 所以只凭参数名无法区分，这里以注解为准。
    if not parameters:
        # 无参数的 handler 也需要包装：引擎总会传入一个参数，由包装函数接收后不传给它。
        parameters = []
    else:
        first = parameters[0]
        first_annotation = _resolve_annotations(fn).get(first.name)
        if first.name != "req" and first_annotation is dict:
            return fn

    annotations = _resolve_annotations(fn)
    steps: list[tuple[str, Extractor]] = []
    has_request = False
    has_body = False

    for param in parameters:
        name = param.name
        annotation = annotations.get(name, param.annotation)
        extract = _compile_parameter(fn_name, name, annotation, param.default)

        if extract is None:
            if has_request:
                raise SignatureError(f"handler {fn_name!r} declares more than one Request parameter")
            has_request = True
            steps.append((name, _step_request()))
            continue

        if _is_body(annotation):
            if has_body:
                raise SignatureError(f"handler {fn_name!r} declares more than one request body parameter")
            has_body = True

        steps.append((name, extract))

    original = fn

    if not steps:
        # 无参数 handler：仍需包装，以吞掉引擎传入的 req。
        async def wrapper(req):  # noqa: ANN001 - 引擎按位置传入
            return await original()
    else:
        async def wrapper(req):  # noqa: ANN001 - 引擎按位置传入
            context = _request_context()
            kwargs = {}
            for step_name, extract in steps:
                kwargs[step_name] = await extract(req, context)
            return await original(**kwargs)

    wrapper.__name__ = fn_name
    wrapper.__qualname__ = f"pyrox_handler({getattr(fn, '__qualname__', fn_name)})"
    wrapper.__doc__ = getattr(fn, "__doc__", None)
    # 不设置 __wrapped__：inspect.signature 会跟随它而显示原函数的签名，掩盖包装函数
    # 实际的 ``(req)`` 形状。原函数通过 __pyrox_original__ 访问。
    wrapper.__pyrox_original__ = fn
    wrapper.__pyrox_steps__ = tuple(steps)
    return wrapper


def _request_context() -> dict[str, Any]:
    """引擎为当前请求写入 ``pyrox_host.REQUEST_CONTEXT`` 的字典；宿主模块不存在时为空。"""
    try:
        host = importlib.import_module("pyrox_host")
    except ImportError:
        return {}
    var = getattr(host, "REQUEST_CONTEXT", None)
    if var is None:
        return {}
    try:
        value = var.get()
    except LookupError:
        return {}
    return value if isinstance(value, dict) else {}


def error_response(exc: BaseException) -> Response:
    """把参数提取异常映射为 HTTP 响应，响应体为 ``{"error": ..., "detail": ...}``。

    - :class:`ValidationError` -> 422，``detail`` 为 Pydantic 的错误列表；
    - :class:`InvalidParameter` / :class:`MissingParameter` -> 400，``detail`` 为错误信息。

    其他异常原样抛出。
    """
    if isinstance(exc, HTTPError):
        body = exc.detail if isinstance(exc.detail, dict) else {"error": "http_error", "detail": str(exc.detail)}
        return JSONResponse(body, status_code=exc.status_code)
    if isinstance(exc, ValidationError):
        return JSONResponse({"error": "validation_error", "detail": exc.errors}, status_code=422)
    if isinstance(exc, InvalidParameter):
        return JSONResponse({"error": "invalid_parameter", "detail": str(exc)}, status_code=400)
    if isinstance(exc, MissingParameter):
        return JSONResponse({"error": "missing_parameter", "detail": str(exc)}, status_code=400)
    raise exc
