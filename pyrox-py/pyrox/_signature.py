"""引擎与 Python 之间的契约，由 Rust 引擎在加载期调用。业务代码不直接使用。

公开的符号是 ``compile_handler``、``apply_exception_handlers`` 与 ``error_response``，以及
``ParameterError`` 体系：Rust 侧在导入 handler 后调用 ``compile_handler`` 把它包装成接收 ``req`` 的函数，
在参数提取失败时用 ``error_response`` 生成 400 / 422 响应；``apply_exception_handlers`` 在已编译的
handler 之外包一层，让 ``@app.exception_handler`` 注册的处理器在 Python 包装层生效。
"""
from __future__ import annotations

import importlib
import contextvars
import uuid
import json
import enum
import decimal
import datetime
from collections.abc import Mapping, Sequence  # noqa: E402
import inspect
import types
import typing
from typing import TYPE_CHECKING, Any, Callable


from pyrox._depends import DependsMarker, Extractor  # noqa: F401
from pyrox._params import Body, Cookie, File, Form, Header, ParamMarker, Path, Query  # noqa: F401

import pydantic


__all__ = [
    "compile_handler", "compile_response_model", "ResponseValidationError", "BackgroundTasks",
    "apply_exception_handlers",
    "error_response",
    "ParameterError",
    "ValidationError",
    "InvalidParameter", "ConstraintViolation",
    "MissingParameter",
    "SignatureError",
    "HTTPException", "HTTPError",
    "WebSocketDisconnect", "WebSocketException",
]

# ---------------------------------------------------------------------------
# 异常
# ---------------------------------------------------------------------------


class Headers:
    """请求/响应头集合：``get(name, default=None)`` 名称大小写不敏感，支持 ``"Name" in headers``。

    同名头出现多次时用 :meth:`get_list` 取全部值；:meth:`multi_items` 返回全部 ``(name, value)`` 对。
    引擎传给 handler 的请求头是接口相同的 Rust 对象；``pyrox.testing.Response.headers`` 与测试
    客户端构造请求头时使用这个 Python 实现。
    """

    def __init__(self, items: Sequence[tuple[str, str]] = ()) -> None:
        self._items: list[tuple[str, str]] = [(str(name), str(value)) for name, value in items]

    def get(self, name: str, default: str | None = None) -> str | None:
        lower = name.lower()
        for key, value in self._items:
            if key.lower() == lower:
                return value
        return default

    def __contains__(self, name: str) -> bool:
        lower = name.lower()
        return any(key.lower() == lower for key, _ in self._items)

    def get_list(self, name: str) -> list[str]:
        lower = name.lower()
        return [value for key, value in self._items if key.lower() == lower]

    def multi_items(self) -> list[tuple[str, str]]:
        return list(self._items)

    def __getitem__(self, name: str) -> str:
        value = self.get(name)
        if value is None:
            raise KeyError(name)
        return value

    def __setitem__(self, name: str, value: str) -> None:
        lower = name.lower()
        self._items = [(key, val) for key, val in self._items if key.lower() != lower]
        self._items.append((str(name), str(value)))

    def add(self, name: str, value: str) -> None:
        """追加一个头；同名的已有值保留（与 ``set_cookie`` 的多值语义一致）。"""
        self._items.append((str(name), str(value)))

    def keys(self) -> list[str]:
        return [key for key, _ in self._items]

    def values(self) -> list[str]:
        return [value for _, value in self._items]

    def items(self) -> list[tuple[str, str]]:
        return list(self._items)

    def to_dict(self) -> dict[str, str]:
        """全部头转为字典（键为小写，同名的后者覆盖前者）。"""
        out: dict[str, str] = {}
        for key, value in self._items:
            out[key.lower()] = value
        return out

    def __iter__(self):
        return iter(self.keys())

    def __len__(self) -> int:
        return len(self._items)

    def __eq__(self, other: object) -> bool:
        if isinstance(other, Headers):
            return self.multi_items() == other.multi_items()
        if isinstance(other, Mapping):
            return self.to_dict() == {str(k).lower(): str(v) for k, v in other.items()}
        return NotImplemented

    def __repr__(self) -> str:
        return f"Headers({self._items!r})"


class BodyProxy:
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
        url: str                         # 完整的请求 URL：http://host/path?query
        base_url: str                    # http://host/，不含路径与查询串
        query_string: str                # 原始查询字符串
        host: str | None                 # Host 头
        client_ip: str | None            # 客户端 IP
        content_type: str | None         # Content-Type 头
        query: dict[str, str]            # 已解析的查询参数；同名参数只保留一个
        query_list: dict[str, list[str]] # 全部查询参数，保留重复的键：?tags=a&tags=b -> {"tags": ["a", "b"]}
        headers: Headers                 # get(name, default=None)，名称大小写不敏感；支持 "Name" in headers
                                          # get_list(name) 取同名头的全部值；multi_items() 取全部 (name, value) 对
        path_params: dict[str, str]      # 路由模式中的路径参数，例如 {"tenant_id": "42"}
        cookies: dict[str, str]           # 解析后的 Cookie
        body: BodyProxy                 # 按需读取：await body.json() / await body.form() / await body.bytes()

    def is_disconnected(self) -> bool:  # noqa: D102 - 存根，运行期由引擎提供
        """客户端是否已经断开连接；True 时应停止处理并尽快返回（与 Starlette 的 ``Request.is_disconnected`` 同名）。

        与 Starlette 一样是同步方法（不 ``await``）。引擎的实现基于请求体流的状态：客户端在请求体
        **尚未读完**时断开，读取请求体会失败，此后 ``is_disconnected()`` 返回 True；请求体已经读完
        （例如调用过 ``await req.body.json()``）之后连接状态不再可观测，一直返回 False。需要可靠的
        断开检测时，把长循环放在流式响应里（``StreamingResponse`` 的迭代器在断开时被引擎关闭）。
        """
        return False

    @property
    def auth(self) -> tuple[str, str] | None:  # noqa: D102 - 存根，运行期由引擎提供
        """``Authorization: Basic`` 解析出的 ``(username, password)`` 元组；没有或不是 Basic 时为 None。

        与 Starlette 的 ``Request.auth``（``HTTPBasicCredentials``）一致：只解析 HTTP Basic，
        不处理 Bearer（业务身份用 ``auth_subject()``）。引擎在 Rust 侧解析。
        """
        return None




class ParameterError(Exception):
    """参数提取失败的基类：请求本身有问题，应映射为 4xx，而不是 500。"""


class HTTPException(ParameterError):
    """依赖或过滤器主动以某个状态码结束请求，例如未登录时 401。

    ``detail`` 可以是字符串，也可以是要原样返回 JSON 的字典。``headers`` 是随响应发出的
    请求头（与 FastAPI 同名同形），例如 401 时带上 ``{"WWW-Authenticate": "Bearer"}``。
    """

    def __init__(self, status_code: int, detail: Any = None, headers: Mapping[str, str] | None = None) -> None:
        self.status_code = status_code
        self.detail = detail if detail is not None else http_status_phrase(status_code)
        self.headers: dict[str, str] | None = dict(headers) if headers else None
        super().__init__(str(self.detail))


# 旧名，保留兼容。
HTTPError = HTTPException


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


class ConstraintViolation(InvalidParameter):
    """参数值的类型正确，但不满足 ``Query(ge=1)`` 之类的约束。``detail`` 是 Pydantic 的错误描述。"""

    def __init__(self, name: str, value: Any, message: str) -> None:
        self.name = name
        self.value = value
        self.target = None
        self.constraint = message
        super().__init__(name, value, None)
        # 覆盖基类的消息：说明违反了哪条约束，而不是"不是合法的 NoneType"。
        self.args = (f"parameter {name!r} violates constraint {message!r}: {value!r}",)


class MissingParameter(ParameterError):
    """必填的参数（路径或查询）没有提供。"""

    def __init__(self, name: str) -> None:
        self.name = name
        super().__init__(f"missing required parameter: {name!r}")


class SignatureError(TypeError):
    """handler 的签名无法编译：在加载期抛出，让配置在启动时即失败。"""


class WebSocketDisconnect(Exception):
    """WebSocket 连接已经关闭：``socket.receive_*()`` 在对端关闭连接时抛出，与 FastAPI / Starlette 同名。

    ``code`` 是对端 Close 帧中的状态码（正常关闭为 1000），对端直接断开而未发送 Close 帧时为 None。
    在 ``@app.websocket`` 的 handler 里捕获它可以做清理；不捕获时引擎把它当作正常结束。
    """

    def __init__(self, code: int | None = 1000, reason: str | None = None) -> None:
        self.code = code
        self.reason = reason
        super().__init__(f"WebSocket disconnected (code={code})")


class WebSocketException(Exception):
    """WebSocket handler 主动关闭连接：``raise WebSocketException(code=status.WS_1008_POLICY_VIOLATION)``。

    与 FastAPI 同名同形：``code`` 是关闭码（见 :mod:`pyrox.status` 的 ``WS_*`` 常量），
    ``reason`` 是可选的关闭原因。

    pyrox 的握手在 handler 运行前已由引擎完成（``await socket.accept()`` 只是兼容用的 no-op），
    因此无法在 accept 前拒绝握手：在 ``accept()`` 之前抛出时连接以 ``1002``（协议错误）关闭；
    ``accept()`` 之后抛出时以给定的 ``code`` / ``reason`` 发送 Close 帧。
    """

    def __init__(self, code: int, reason: str | None = None) -> None:
        self.code = int(code)
        self.reason = reason
        message = f"WebSocket exception (code={self.code})"
        if reason:
            message += f": {reason}"
        super().__init__(message)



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
    if target in _PRIMITIVES:  # int / float
        try:
            return target(raw)
        except (TypeError, ValueError):
            raise InvalidParameter(name, raw, target) from None
    # 其他类型（例如 str | None）交给标记上的 Pydantic 校验器转换；没有标记时无法推断。
    return raw


def _step_request() -> Extractor:
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        return req

    return extract


class BackgroundTasks:
    """响应发出之后执行的任务，与 FastAPI 的 ``BackgroundTasks`` 一致。

    .. code-block:: python

        @app.post("/notify")
        async def notify(tasks: BackgroundTasks, body: Notification) -> dict:
            save(body)
            tasks.add_task(send_email, body.email)   # 响应发出后执行，不阻塞响应
            return {"ok": True}

    任务在 handler 返回、响应已经发出之后才开始执行；handler 抛异常时不会执行。
    任务中的异常记录到 ``pyrox`` logger，不影响响应。同步函数与 async 函数都可以。
    """

    __slots__ = ("_jobs",)

    def __init__(self) -> None:
        self._jobs: list[tuple[Callable[..., Any], tuple[Any, ...], dict[str, Any]]] = []

    def add_task(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> None:
        """登记一个任务：``func(*args, **kwargs)``，在响应发出后执行。"""
        if not callable(func):
            raise TypeError(f"background task must be callable: {func!r}")
        self._jobs.append((func, args, kwargs))

    def __pyrox_submit__(self) -> int:
        """把登记的任务提交到事件循环；返回提交的数量。由 handler 的包装函数在响应前调用。"""
        import asyncio
        import logging

        submitted = 0
        for func, args, kwargs in self._jobs:
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                logging.getLogger("pyrox").error("background task skipped: no running event loop")
                break
            loop.create_task(self._run(func, args, kwargs))
            submitted += 1
        self._jobs.clear()
        return submitted

    @staticmethod
    async def _run(func: Callable[..., Any], args: tuple[Any, ...], kwargs: dict[str, Any]) -> None:
        import logging

        try:
            result = func(*args, **kwargs)
            if hasattr(result, "__await__"):
                await result
        except Exception:
            logging.getLogger("pyrox").exception("background task failed: %s", getattr(func, "__name__", func))


def _step_background(context_key: str = "__background__") -> Extractor:
    """注入 BackgroundTasks：同一请求中多个参数共享同一个实例，登记到 context 供包装函数提交。"""
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        tasks = context.get(context_key)
        if tasks is None:
            tasks = BackgroundTasks()
            context[context_key] = tasks
        return tasks

    return extract


def _step_context() -> Extractor:
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        return context

    return extract


def _step_response() -> Extractor:
    """注入一个空的 Response 对象：handler 可以设置 headers / status_code，返回字典时由包装函数合并。"""
    from pyrox.http import Response

    async def extract(req: Any, context: dict[str, Any]) -> Any:
        return Response()

    return extract


def _merge_response(result: Any, res: Any) -> Any:
    """handler 返回字典且修改过注入的 Response 时，把 status_code / headers 合并到响应上。

    返回值是 Response 对象时以返回值为准，不合并。用 ``res.set_cookie`` 设置的 Cookie 也一并带上
    （``headers`` 只能存一条 Set-Cookie，其余的在私有属性里）。
    """
    from pyrox.http import Response

    if not isinstance(res, Response) or isinstance(result, Response):
        return result
    if res.status_code == 200 and not res.headers:
        return result  # 没有修改，不必包装
    merged = Response(json_body=result, status_code=res.status_code, headers=dict(res.headers))
    merged._extra_cookies = list(res._extra_cookies)
    return merged


def _step_depends(marker: DependsMarker) -> Extractor:
    """依赖：用与 handler 相同的规则编译 extractor 的签名，因此依赖可以有自己的依赖。

    运行期：
    - 按 ``id(extractor)`` 缓存结果，同一请求中相同依赖只执行一次（``use_cache=False`` 除外）；
    - 生成器函数：``next()`` 取值，生成器登记到 ``context["__dep_cleanup__"]``，响应发出后再
      ``next()`` 一次让 ``finally`` 执行。
    """
    extractor = marker.extractor
    cache_key = id(extractor)
    is_generator = inspect.isgeneratorfunction(extractor) or inspect.isasyncgenfunction(extractor)
    compiled = _compile_callable(extractor, "dependency")

    async def extract(req: Any, context: dict[str, Any]) -> Any:
        cache = context.setdefault("__pyrox_dep_cache__", {})
        if marker.use_cache and cache_key in cache:
            return cache[cache_key]
        value = await compiled(req)
        if is_generator:
            # 生成器依赖：取第一个 yielded 值；清理在请求结束时进行。
            cleanup = context.setdefault("__dep_cleanup__", [])
            cleanup.append(value)
            value = value.__anext__() if inspect.isasyncgen(value) else next(value)
            if inspect.isawaitable(value):
                value = await value
        if marker.use_cache:
            cache[cache_key] = value
        return value

    # 嵌套依赖中的生成器：子 steps 有生成器时本步骤也标记为生成器，让 handler 知道需要清理。
    extract.__pyrox_generator__ = is_generator or _has_generator_dependency(getattr(compiled, "__pyrox_steps__", ()))
    return extract


async def _run_cleanup(context: dict[str, Any]) -> None:
    """按注册的逆序结束生成器依赖：再推进一次让 ``finally`` 执行。"""
    for gen in reversed(context.get("__dep_cleanup__", [])):
        try:
            step = gen.__anext__() if inspect.isasyncgen(gen) else next(gen, None)
            if inspect.isawaitable(step):
                await step
        except StopAsyncIteration:
            pass
        except StopIteration:
            pass
        except Exception:
            # 清理阶段的异常不能覆盖响应；记录后继续清理其他依赖。
            import logging

            logging.getLogger("pyrox").exception("dependency cleanup failed")


def _sequence_origin(target: Any) -> Any:
    """注解是 ``list[T]`` / ``tuple[...]`` / ``set[T]`` / ``frozenset[T]``（可带 ``| None``）时返回容器类型，否则 None。

    多值查询参数（``?tags=a&tags=b``）用它判断：这类注解要从 ``req.query_list`` 取出全部同名值。
    """
    if target is None:
        return None
    origin = typing.get_origin(target)
    if origin is typing.Union:
        args = [a for a in typing.get_args(target) if a is not type(None)]
        return _sequence_origin(args[0]) if len(args) == 1 else None
    return origin if origin in (list, tuple, set, frozenset) else None


def _split_header_values(values: Any) -> list[str] | None:
    """把 ``Headers.get_list`` 的结果整理成 ``list[str]``：每个值再按逗号拆分并去掉首尾空白。

    ``X-Forwarded-For: a, b`` 这种在一个头里用逗号分隔的列表与多个同名头等价（RFC 9110 §5.3）。
    拆分后为空的片段丢弃（代理拼接时常见的尾部逗号不产生 ``""`` 元素）。
    没有该头时返回 None，让调用方走默认值或缺失处理；头存在但没有值时为 ``[]``。
    """
    if not values:
        return None
    out: list[str] = []
    for value in values:
        if not isinstance(value, str):
            return list(values)
        out.extend(part for part in (piece.strip() for piece in value.split(",")) if part)
    return out


def _lookup_file(files: Any, key: str, multi: bool) -> Any:
    """从 ``req.body.multipart()`` 的 ``files`` 字典按字段名取文件。

    引擎对同名字段保留全部文件时 ``files[key]`` 是 ``list[UploadFile]``：单文件注解取第一个，
    ``list[UploadFile]`` 注解取全部。引擎只保留第一个同名文件时 ``files[key]`` 是单个 ``UploadFile``：
    单文件注解原样返回；``list[UploadFile]`` 注解无法得到被丢弃的其他文件，抛 ``NotImplementedError``。
    """
    value = files.get(key)
    if isinstance(value, list):
        return value if multi else (value[0] if value else None)
    if multi and value is not None:
        raise NotImplementedError(
            f"参数 {key!r} 注解为 list[UploadFile]，但引擎的 multipart() 对同名字段只保留第一个文件；"
            "多文件上传需要引擎支持（见 RFC 7.4 待办）"
        )
    return value


def _step_param(name: str, target: Any, has_default: bool, default: Any, marker: ParamMarker | None = None) -> Extractor:
    """按参数标记的来源取值：query / path / header / cookie / body。没有标记时合并 path 与 query。

    标记带 ``default_factory`` 时（``Query(default_factory=list)``），参数缺失的默认值在每次调用时
    由工厂新建，避免可变默认值在请求之间共享。
    """
    factory = marker.default_factory if marker is not None and marker.default_factory is not None else None
    source = marker.source if marker else "path_query"
    key = marker.alias if marker and marker.alias else name
    # Header 没有给 alias 时参数名中的下划线转为连字符（与 FastAPI 的 convert_underscores 一致）：
    # ``x_forwarded_for`` 读的是 ``X-Forwarded-For`` 头。
    if source == "header" and not marker.alias and marker.convert_underscores:
        key = key.replace("_", "-")
    # 多值查询参数：注解为 list[T] 等序列且来源是 query 时，取出全部同名值（``?tags=a&tags=b`` -> ["a", "b"]），
    # 整表交给标记上的 Pydantic 校验器转换元素类型并应用约束（``min_length`` 等作用于元素个数）。
    multi = source == "query" and _sequence_origin(target) is not None
    # 多值请求头：注解为 list[T] 且来源是 header 时，取同名头的全部值，并拆开逗号分隔的列表。
    multi_header = source == "header" and _sequence_origin(target) is not None
    # 多文件上传：注解为 ``list[UploadFile]`` 且来源是 file 时，取 ``files[key]`` 中的全部文件。
    multi_file = source == "file" and _sequence_origin(target) is list

    def lookup(req: Any, context: dict[str, Any]) -> Any:
        if multi:
            return req.query_list.get(key)
        if multi_header:
            return _split_header_values(req.headers.get_list(key))
        if source == "query":
            return req.query.get(key)
        if source == "path":
            return req.path_params.get(key)
        if source == "header":
            return req.headers.get(key)
        if source == "cookie":
            return req.cookies.get(key)
        if source == "body":
            return context["__body__"].get(key)
        if source == "form":
            return context["__form__"][0].get(key)
        if source == "file":
            return _lookup_file(context["__form__"][1], key, multi_file)
        # 没有标记：先查路径参数，再查查询参数。
        raw = req.path_params.get(name)
        return raw if raw is not None else req.query.get(name)

    def finish(raw: Any) -> Any:
        if marker is not None:
            # 约束在加载期已编译；原始值不是字符串时（例如 JSON 体里的数字、UploadFile）不做字符串转换。
            value = _convert(name, raw, target) if isinstance(raw, str) else raw
            return marker.validate(name, value)  # File 的 adapter 为 None，validate 原样返回
        return _convert(name, raw, target)

    if factory is not None:
        async def extract_with_factory(req: Any, context: dict[str, Any]) -> Any:
            raw = lookup(req, context)
            if raw is None:
                return factory()
            return finish(raw)

        return _SharedSourceStep(extract_with_factory, source) if source in ("body", "form", "file") else extract_with_factory
    if has_default:
        async def extract(req: Any, context: dict[str, Any]) -> Any:
            raw = lookup(req, context)
            if raw is None:
                return default
            return finish(raw)
    else:
        async def extract(req: Any, context: dict[str, Any]) -> Any:
            raw = lookup(req, context)
            if raw is None:
                raise MissingParameter(name)
            return finish(raw)

    return _SharedSourceStep(extract, source) if source in ("body", "form", "file") else extract


class _SharedSourceStep:
    """需要共享读取的提取步骤（Body / Form / File）：让 compile_handler 能识别并插入共享的读取步骤。"""

    __slots__ = ("extract", "source")

    def __init__(self, extract: Extractor, source: str) -> None:
        self.extract = extract
        self.source = source

    async def __call__(self, req: Any, context: dict[str, Any]) -> Any:
        return await self.extract(req, context)


def _step_body_fields(fields: list[tuple[str, ParamMarker, Any, bool, Any]]) -> Extractor:
    """读取一次 JSON 请求体，放到 ``context["__body__"]``，供各 Body 字段的提取步骤读取。"""
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        context["__body__"] = await req.body.json()
        return None

    return extract


def _step_form_fields() -> Extractor:
    """解析一次表单，放到 ``context["__form__"] = (fields, files)``，供 Form / File 参数读取。

    ``application/x-www-form-urlencoded`` 走 ``req.body.form()``；``multipart/form-data`` 走
    ``req.body.multipart()``。两者都没有文件，前者更快。
    """
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        content_type = getattr(req, "content_type", None) or ""
        if content_type.startswith("multipart/"):
            parsed = await req.body.multipart()
            context["__form__"] = (parsed["fields"], parsed["files"])
        else:
            context["__form__"] = (await req.body.form(), {})
        return None

    return extract


def _ensure_body_reader(steps: list[tuple[str, Extractor]]) -> None:
    """有 Body 字段但没有请求体模型时，在最前面插入一个读取请求体的步骤。"""
    if not any(name == "__body__" for name, _ in steps):
        steps.insert(0, ("__body__", _step_body_fields([])))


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


def _is_background_tasks(annotation: Any) -> bool:
    """注解是 :class:`BackgroundTasks`，或名称为 ``BackgroundTasks`` 的未解析字符串注解。"""
    if annotation is BackgroundTasks:
        return True
    if isinstance(annotation, str):
        return annotation.strip() == "BackgroundTasks"
    return getattr(annotation, "__name__", None) == "BackgroundTasks"


def _is_response(annotation: Any) -> bool:
    """注解是 :class:`pyrox.http.Response`，或名称为 ``Response`` 的未解析字符串注解。"""
    from pyrox.http import Response

    if annotation is Response:
        return True
    if isinstance(annotation, str):
        return annotation.strip() == "Response"
    return getattr(annotation, "__name__", None) == "Response"


def _is_websocket(annotation: Any) -> bool:
    """注解是 :class:`pyrox.http.WebSocket`，或名称为 ``WebSocket`` 的未解析字符串注解。"""
    from pyrox.http import WebSocket

    if annotation is WebSocket:
        return True
    if isinstance(annotation, str):
        return annotation.strip() == "WebSocket"
    return getattr(annotation, "__name__", None) == "WebSocket"


def _step_websocket() -> Extractor:
    """注入 WebSocket 对象：引擎在调用 handler 之前把它放进请求上下文的 ``__websocket__`` 键。"""
    async def extract(req: Any, context: dict[str, Any]) -> Any:
        socket = context.get("__websocket__")
        if socket is None:
            raise RuntimeError("WebSocket 对象不存在：``socket: WebSocket`` 参数只能用于 @app.websocket 路由的 handler")
        return socket

    return extract


def _is_body(annotation: Any) -> bool:
    """Pydantic 模型作为请求体；``Response`` 也继承 BaseModel，但它是注入的响应对象，不算请求体。"""
    return isinstance(annotation, type) and issubclass(annotation, pydantic.BaseModel) and not _is_response(annotation)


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

    # 1b. 参数标记：作为默认值，或作为 Annotated 的 metadata。来源由标记决定，类型来自注解。
    marker = None
    if isinstance(default, ParamMarker):
        marker = default
        has_default = False  # 标记本身不是默认值；有默认值要写成 Annotated[T, Query()] = 1
    else:
        for meta in metadata:
            if isinstance(meta, ParamMarker):
                marker = meta
                break
    if marker is not None:
        if marker.default_factory is not None and not callable(marker.default_factory):
            raise SignatureError(f"default_factory of parameter {name!r} in handler {fn_name!r} must be callable")
        target = annotation if annotation is not _EMPTY else None
        marker.bind(target)
        return _step_param(name, target, has_default, default, marker)

    # 2. Request 对象
    if _is_request(annotation) or name == "req":
        return None

    # 2a. 请求上下文：依赖的 ``context: dict`` 参数（``ctx["state"]`` 的载体），与 req 同样注入。
    if name in ("context", "ctx") and (annotation is _EMPTY or annotation is dict or typing.get_origin(annotation) is dict):
        return _step_context()

    # 2c. BackgroundTasks 注入：响应发出后执行的任务。
    if _is_background_tasks(annotation):
        return _step_background()

    # 2d. WebSocket 注入：``@app.websocket`` 的 handler 从请求上下文取 socket。
    if _is_websocket(annotation):
        return _step_websocket()

    # 2b. Response 对象注入：handler 设置响应头与状态码，返回字典时合并。
    if _is_response(annotation):
        return _step_response()

    # 4. Pydantic 模型（请求体）
    if _is_body(annotation):
        return _step_body(annotation)

    # 3 / 5. 路径参数与查询参数：基础类型注解，或没有注解但有默认值
    # 没有标记的序列注解（``tags: list[str] = []``）：按多值查询参数处理，与写了 ``Query()`` 一致。
    if _sequence_origin(annotation) is not None:
        marker = Query()
        marker.bind(annotation)
        return _step_param(name, annotation, has_default, default, marker)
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


def compile_handler(fn: types.FunctionType, dependencies: Sequence[DependsMarker] = ()) -> types.FunctionType:
    """分析 async handler 的签名，返回一个包装函数。

    包装函数的第一个参数固定命名为 ``req``，因此引擎会把 Request 对象交给它；它在运行期
    按加载期生成的计划提取参数，然后以关键字参数调用原函数。handler 返回后，结束所有
    ``yield`` 依赖（执行清理代码）。

    ``dependencies`` 是路由级的依赖（``@app.get(path, dependencies=[...])`` 与
    ``app.include(router, dependencies=[...])``）：在 handler 的参数之前执行，返回值被丢弃，
    抛出异常则短路。它们与参数中的依赖共享同一份缓存。

    如果原函数的签名不需要任何绑定（第一个参数已经命名为 ``req``，且只有一个参数），
    直接返回原函数。
    """
    if not dependencies:
        # 没有路由级依赖：已编译的 handler 原样返回（幂等）。
        if hasattr(fn, "__pyrox_original__"):
            return fn
        return _compile_callable(fn, "handler")
    # 路由级依赖追加在 handler 上：从原函数重新编译，带上全部依赖。
    original = getattr(fn, "__pyrox_original__", fn)
    wrapper = _compile_callable(original, "handler", route_dependencies=dependencies)
    # 只有存在 yield 依赖时才需要清理；否则直接返回，保持"只有 req 时不包装"的优化与幂等性。
    if not _has_generator_dependency(getattr(wrapper, "__pyrox_steps__", ())):
        return wrapper

    # 清理在包装层返回前执行：引擎拿到返回值时清理已完成，资源不会泄漏到下一次请求。
    original_wrapper = wrapper

    async def wrapper_with_cleanup(req):  # noqa: ANN001 - 引擎按位置传入
        try:
            return await original_wrapper(req)
        finally:
            context = _request_context()
            if context.get("__dep_cleanup__"):
                await _run_cleanup(context)

    wrapper_with_cleanup.__name__ = original_wrapper.__name__
    wrapper_with_cleanup.__qualname__ = original_wrapper.__qualname__
    wrapper_with_cleanup.__doc__ = original_wrapper.__doc__
    wrapper_with_cleanup.__pyrox_original__ = getattr(original_wrapper, "__pyrox_original__", fn)
    wrapper_with_cleanup.__pyrox_steps__ = getattr(original_wrapper, "__pyrox_steps__", ())
    return wrapper_with_cleanup


def _has_generator_dependency(steps: tuple) -> bool:
    """steps 中是否有生成器依赖（递归检查嵌套依赖）。"""
    for _, extract in steps:
        gen = getattr(extract, "__pyrox_generator__", False)
        if gen:
            return True
    return False


# ---------------------------------------------------------------------------
# 异常处理器
# ---------------------------------------------------------------------------


def _handler_takes_request(handler: Callable) -> bool:
    """异常处理器是否声明了第二个位置参数 ``request``：``handler(exc)`` 或 ``handler(exc, request)``。"""
    try:
        params = [
            p for p in inspect.signature(handler).parameters.values()
            if p.kind in (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
        ]
    except (TypeError, ValueError):
        return False
    return len(params) >= 2


def _build_exception_lookup(handlers: Mapping[Any, Callable]) -> tuple[tuple[Any, ...], ...]:
    """把 ``{异常类或状态码: handler}`` 在加载期整理成两张查找表。

    返回 ``(类处理器, 状态码处理器)``：前者按 MRO 匹配，后者按 ``HTTPException.status_code`` 匹配。
    每一项是 ``(键, handler, 是否接收 request)``。类处理器按 MRO 深度降序排，子类总在父类之前。
    键与处理器的合法性在这里检查，配置错误在启动时暴露。
    """
    by_type: list[tuple[type, Callable, bool]] = []
    by_status: list[tuple[int, Callable, bool]] = []
    for key, handler in handlers.items():
        if not callable(handler):
            raise SignatureError(f"exception handler for {key!r} must be callable, got {handler!r}")
        takes_request = _handler_takes_request(handler)
        if isinstance(key, int) and not isinstance(key, bool):
            by_status.append((key, handler, takes_request))
        elif isinstance(key, type) and issubclass(key, BaseException):
            by_type.append((key, handler, takes_request))
        else:
            raise SignatureError(f"exception handler key must be an exception class or an int status code, got {key!r}")
    by_type.sort(key=lambda item: len(item[0].__mro__), reverse=True)
    return tuple(by_type), tuple(by_status)


async def _call_exception_handler(handler: Callable, exc: BaseException, req: Any, takes_request: bool) -> Any:
    result = handler(exc, req) if takes_request else handler(exc)
    return await result if inspect.isawaitable(result) else result


def apply_exception_handlers(wrapper: types.FunctionType, handlers: Mapping[Any, Callable]) -> types.FunctionType:
    """在已编译的 handler 之外再包一层异常处理：``@app.exception_handler`` 注册的处理器在这里生效。

    ``handlers`` 是 ``{异常类或状态码: handler}``。包装函数在 ``await wrapper(req)`` 外捕获
    异常：

    - 类键按 ``type(exc).__mro__`` 找最近的匹配类（更具体的子类优先）；
    - ``int`` 键匹配 ``HTTPException.status_code``；
    - 处理器签名可以是 ``handler(exc)`` 或 ``handler(exc, request)``，同步或 async，返回值走
      正常的响应转换（字典序列化为 JSON，``Response`` 对象按其内容构造）；
    - 没有匹配的处理器时原样抛出，由引擎按 500 处理（``ParameterError`` 仍走 ``error_response``）。

    处理器本身抛出的异常向上传递，不会再次进入处理器查找（避免递归）。
    ``handlers`` 为空时原样返回 ``wrapper``。
    """
    if not handlers:
        return wrapper
    # 幂等：已经用同一组处理器包装过（重新验证已构造的模型时）则原样返回。
    if getattr(wrapper, "__pyrox_exception_handlers__", None) is not None and wrapper.__pyrox_exception_handlers__ == handlers:
        return wrapper
    by_type, by_status = _build_exception_lookup(handlers)

    async def wrapper_with_handlers(req):  # noqa: ANN001 - 引擎按位置传入
        try:
            return await wrapper(req)
        except BaseException as exc:  # noqa: BLE001 - 按注册的异常类匹配，包括业务异常的基类
            for cls, handler, takes_request in by_type:
                if isinstance(exc, cls):
                    return await _call_exception_handler(handler, exc, req, takes_request)
            status = getattr(exc, "status_code", None)
            if isinstance(status, int):
                for code, handler, takes_request in by_status:
                    if code == status:
                        return await _call_exception_handler(handler, exc, req, takes_request)
            raise

    wrapper_with_handlers.__name__ = getattr(wrapper, "__name__", "handler")
    wrapper_with_handlers.__qualname__ = getattr(wrapper, "__qualname__", "handler")
    wrapper_with_handlers.__doc__ = getattr(wrapper, "__doc__", None)
    # 保持引擎契约：原函数与 steps 仍可从包装函数上读到，compile_handler 对它幂等。
    wrapper_with_handlers.__pyrox_original__ = getattr(wrapper, "__pyrox_original__", wrapper)
    wrapper_with_handlers.__pyrox_steps__ = getattr(wrapper, "__pyrox_steps__", ())
    wrapper_with_handlers.__pyrox_exception_handlers__ = handlers
    return wrapper_with_handlers


def _compile_callable(fn: types.FunctionType, role: str, *, route_dependencies: Sequence[DependsMarker] = ()) -> types.FunctionType:
    """编译一个可调用对象的签名：handler 与依赖共用。

    返回的包装函数 ``async (req) -> result``，按加载期生成的计划提取参数并以关键字参数调用
    ``fn``。``role`` 只用于错误信息（"handler" / "dependency"）。``route_dependencies``
    是路由级依赖，在参数步骤之前执行。
    """
    if not callable(fn):
        raise SignatureError(f"{role} is not callable: {fn!r}")
    fn_name = getattr(fn, "__name__", repr(fn))

    try:
        parameters = list(inspect.signature(fn).parameters.values())
    except (TypeError, ValueError) as exc:
        raise SignatureError(f"cannot inspect handler signature: {exc}") from None

    for param in parameters:
        if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            raise SignatureError(
                f"{role} {fn_name!r} must not declare *args or **kwargs: "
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
    elif role == "handler":
        # 旧式 ctx 写法只对 handler 生效；依赖的第一个参数按通用规则编译。
        first = parameters[0]
        first_annotation = _resolve_annotations(fn).get(first.name)
        if first.name != "req" and (first_annotation is dict or typing.get_origin(first_annotation) is dict):
            return fn

    annotations = _resolve_annotations(fn)
    steps: list[tuple[str, Extractor]] = []
    has_request = False
    has_body = False
    shared_sources: set[str] = set()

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
        elif isinstance(extract, _SharedSourceStep):
            shared_sources.add(extract.source)

        steps.append((name, extract))

    # Body / Form / File 字段各共享一次读取：有字段而没有请求体模型时，在最前面插入读取步骤。
    if "body" in shared_sources and not has_body:
        steps.insert(0, ("__body__", _step_body_fields([])))
    if shared_sources & {"form", "file"}:
        steps.insert(0, ("__form__", _step_form_fields()))
    # 路由级依赖最先执行（在共享读取之后，因为依赖也可能读请求体）；返回值丢弃，名字用内部前缀。
    for i, dep in enumerate(reversed(list(route_dependencies))):
        steps.insert(0, (f"__route_dep_{i}", _step_depends(dep)))

    original = fn

    if not steps:
        # 无参数 handler：仍需包装，以吞掉引擎传入的 req。
        async def wrapper(req):  # noqa: ANN001 - 引擎按位置传入
            result = original()
            return await result if hasattr(result, "__await__") else result
    else:
        response_param = next((n for n, _ in steps if n in annotations and _is_response(annotations.get(n))), None)

        async def wrapper(req):  # noqa: ANN001 - 引擎按位置传入
            context = _request_context()
            kwargs = {}
            for step_name, extract in steps:
                value = await extract(req, context)
                if step_name not in ("__body__", "__form__") and not step_name.startswith("__route_dep_"):
                    kwargs[step_name] = value
            result = original(**kwargs)
            if hasattr(result, "__await__"):  # 协程或 Future；同步 handler 直接返回
                result = await result
            merged = _merge_response(result, kwargs.get(response_param)) if response_param else result
            tasks = context.get("__background__")
            if tasks is not None and tasks._jobs:
                tasks.__pyrox_submit__()
            return merged

    wrapper.__name__ = fn_name
    wrapper.__qualname__ = f"pyrox_{role}({getattr(fn, '__qualname__', fn_name)})"
    wrapper.__doc__ = getattr(fn, "__doc__", None)
    # 不设置 __wrapped__：inspect.signature 会跟随它而显示原函数的签名，掩盖包装函数
    # 实际的 ``(req)`` 形状。原函数通过 __pyrox_original__ 访问。
    wrapper.__pyrox_original__ = fn
    wrapper.__pyrox_steps__ = tuple(steps)
    return wrapper



# 没有引擎（纯 Python 测试、脚本）时的兜底上下文：按 asyncio 任务隔离，保证并发请求互不串扰。
_FALLBACK_CONTEXT: contextvars.ContextVar[dict[str, Any] | None] = contextvars.ContextVar("pyrox_fallback_context", default=None)


def _request_context() -> dict[str, Any]:
    """引擎为当前请求写入 ``pyrox_host.REQUEST_CONTEXT`` 的字典；宿主模块不存在时用模块级兜底。"""
    try:
        host = importlib.import_module("pyrox_host")
    except ImportError:
        host = None
    var = getattr(host, "REQUEST_CONTEXT", None) if host else None
    if var is None:
        ctx = _FALLBACK_CONTEXT.get()
        if ctx is None:
            ctx = {}
            _FALLBACK_CONTEXT.set(ctx)
        return ctx
    try:
        value = var.get()
    except LookupError:
        return {}
    return value if isinstance(value, dict) else {}


def error_response(exc: BaseException) -> "Response":
    from pyrox.http import JSONResponse
    """把参数提取异常映射为 HTTP 响应，响应体为 ``{"error": ..., "detail": ...}``。

    - :class:`ValidationError` -> 422，``detail`` 为 Pydantic 的错误列表；
    - :class:`InvalidParameter` / :class:`MissingParameter` -> 400，``detail`` 为错误信息。

    其他异常原样抛出。
    """
    if isinstance(exc, HTTPException):
        body = exc.detail if isinstance(exc.detail, dict) else {"error": "http_error", "detail": str(exc.detail)}
        # headers 原样带到响应上：401 的 WWW-Authenticate、405 的 Allow 等。
        return JSONResponse(body, status_code=exc.status_code, headers=exc.headers)
    if isinstance(exc, ValidationError):
        return JSONResponse({"error": "validation_error", "detail": exc.errors}, status_code=422)
    if isinstance(exc, InvalidParameter):
        return JSONResponse({"error": "invalid_parameter", "detail": str(exc)}, status_code=400)
    if isinstance(exc, MissingParameter):
        return JSONResponse({"error": "missing_parameter", "detail": str(exc)}, status_code=400)
    if isinstance(exc, ResponseValidationError):
        return JSONResponse({"error": "response_validation_error", "detail": exc.errors}, status_code=500)
    raise exc


# ---------------------------------------------------------------------------
# 响应模型：校验 handler 的返回值
# ---------------------------------------------------------------------------


class ResponseValidationError(Exception):
    """handler 的返回值不符合 ``response_model`` 的声明。"""

    def __init__(self, model: Any, errors: list[dict[str, Any]]) -> None:
        self.model = model
        self.errors = errors
        super().__init__(f"response does not match {getattr(model, '__name__', model)!r}: {errors[0] if errors else 'unknown'}")


def compile_response_model(model: Any) -> Callable[[Any], Any]:
    """把 ``response_model`` 编译成 ``validate(obj) -> dict``，在加载期调用。

    Pydantic 模型、TypedDict、``list[T]`` 等 ``TypeAdapter`` 接受的类型都可以。
    运行期：``validate_python(obj)`` 校验并过滤多余字段，``dump_python`` 转为可 JSON 序列化的字典。
    校验失败抛 :class:`ResponseValidationError`，框架转为 500——服务端返回了不符合声明的数据，
    是程序的 bug，不是客户端的错误。
    """
    adapter = pydantic.TypeAdapter(model)

    def validate(obj: Any) -> Any:
        try:
            return adapter.dump_python(adapter.validate_python(obj), mode="json")
        except pydantic.ValidationError as exc:
            raise ResponseValidationError(model, exc.errors()) from None

    validate.__name__ = f"response_model({getattr(model, '__name__', model)})"
    return validate


# ---------------------------------------------------------------------------
# JSON 序列化：把 Python 对象规范化为 JSON 原生类型
# ---------------------------------------------------------------------------

# json.dumps 直接支持的类型：快路径，不做任何转换。
_JSON_NATIVE = (str, int, float, bool, type(None))


def dumps_json(obj: Any) -> str:
    """把 handler 的返回值序列化为 JSON，与 FastAPI 的 ``jsonable_encoder`` 对应。

    ``datetime`` / ``date`` / ``time`` → ISO 8601 字符串；``UUID`` → str；``Decimal`` →
    float（与 ``jsonable_encoder`` 一致，``str`` 会失去数值语义）；``Enum`` → 值；
    ``set`` / ``frozenset`` / ``tuple`` → list；``bytes`` → 解码为 UTF-8 字符串；
    Pydantic 模型 → ``model_dump(mode="json")``；有 ``__dict__`` 的对象 → 属性字典。
    其他类型抛 ``TypeError``。

    已经是 JSON 原生类型的值直接走 ``json.dumps``，没有额外开销；只有容器里出现非原生
    类型时才递归转换。``ensure_ascii=False``：中文不转义。
    """
    try:
        return json.dumps(obj, ensure_ascii=False)
    except TypeError:
        pass
    return json.dumps(_normalize(obj), ensure_ascii=False)


def _normalize(value: Any) -> Any:
    if isinstance(value, _JSON_NATIVE):
        return value
    if isinstance(value, dict):
        return {str(k) if not isinstance(k, str) else k: _normalize(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_normalize(v) for v in value]
    if isinstance(value, (datetime.datetime, datetime.date, datetime.time)):
        return value.isoformat()
    if isinstance(value, uuid.UUID):
        return str(value)
    if isinstance(value, decimal.Decimal):
        return float(value)
    if isinstance(value, enum.Enum):
        return _normalize(value.value)
    if isinstance(value, (bytes, bytearray, memoryview)):
        return bytes(value).decode("utf-8", errors="replace")
    if isinstance(value, pydantic.BaseModel):
        return value.model_dump(mode="json")
    if hasattr(value, "model_dump") and callable(value.model_dump):  # Pydantic 的 TypeAdapter 风格对象
        return value.model_dump()
    if hasattr(value, "__dict__"):
        return {k: _normalize(v) for k, v in vars(value).items() if not k.startswith("_")}
    raise TypeError(f"Object of type {type(value).__name__} is not JSON serializable")

