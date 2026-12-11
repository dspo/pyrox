"""Pyrox handler 的链路追踪辅助：基于引擎注入的 ``traceparent`` 创建 OpenTelemetry span。

Rust 引擎在调用每个 handler 之前，会把当前请求的 W3C ``traceparent`` 写进宿主模块
``pyrox_host`` 的 ``REQUEST_CONTEXT``（一个 :class:`contextvars.ContextVar`）。本模块据此
创建 span，并把它挂到 Rust 侧所创建的 span 之下，使 Python 与 Rust 两段链路出现在同一条
trace 中。

业务代码的典型用法::

    from pyrox import span, current_trace_id

    async def handler(request):
        with span("chat.completions", model=request["model"]):
            ...
        # 或者手动控制生命周期：
        sp = start_span("decode")
        try:
            ...
        finally:
            sp.end()

三点设计约束：

1. ``opentelemetry-api`` 是可选的。本模块顶层不导入它；没有安装时 :func:`start_span`
   返回一个不做任何事的空操作 span，:func:`current_traceparent` 仍然可用。
2. 当前 span 的存放位置是 OpenTelemetry 自己的 context，它基于 ``contextvars``。
   每个 asyncio Task 都持有独立的 context 副本，``await`` 之后 ``ContextVar`` 的值不会
   丢失，并发执行的 handler 之间也互不干扰。
3. :func:`start_span` 返回的 span 持有 ``use_span`` 的上下文管理器。这个对象必须与
   span 一起存活，否则它被回收时会立即把当前 span 重置回进入之前的状态。
   把它挂在 span 上（而不是放在模块级的变量里），嵌套的 span、直接调用 ``end()``
   的调用方以及并发任务都能正确地各管各的。
"""

from __future__ import annotations

import importlib
import logging
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:  # 仅为类型检查器提供提示；运行期不导入。
    from opentelemetry import trace
    from opentelemetry.trace import SpanContext

__all__ = [
    "current_span_id",
    "current_trace_id",
    "current_traceparent",
    "span",
    "start_span",
]

_logger = logging.getLogger(__name__)

# 创建 span 时使用的 tracer 名称，会出现在 instrumentation scope 的属性里。
_INSTRUMENTATION_NAME = "pyrox"

# 引擎写入请求上下文的宿主模块与变量名。模块由引擎在运行期注入 sys.modules。
_HOST_MODULE = "pyrox_host"
_REQUEST_CONTEXT_VAR = "REQUEST_CONTEXT"

# 除了 traceparent 之外，请求上下文里若有这些键，也一并交给传播器处理。
_PROPAGATION_KEYS = ("tracestate", "baggage")


# ---------------------------------------------------------------------------
# 读取引擎注入的请求上下文
# ---------------------------------------------------------------------------


def _request_context() -> Mapping[str, Any] | None:
    """返回引擎为当前请求写入的上下文字典；宿主模块不存在或没有设置时返回 None。"""
    try:
        host = importlib.import_module(_HOST_MODULE)
    except ImportError:
        # 单元测试、独立脚本，或引擎尚未注入宿主模块。
        return None

    var = getattr(host, _REQUEST_CONTEXT_VAR, None)
    if var is None:
        return None
    try:
        value = var.get()
    except LookupError:
        # ContextVar 既没有设置也没有默认值。
        return None
    return value if isinstance(value, Mapping) else None


def _traceparent_in(request_ctx: Mapping[str, Any] | None) -> str | None:
    """从请求上下文字典里取出 traceparent；缺失、为空或类型不对时返回 None。"""
    if not request_ctx:
        return None
    traceparent = request_ctx.get("traceparent")
    if isinstance(traceparent, str) and traceparent:
        return traceparent
    return None


def current_traceparent() -> str | None:
    """返回引擎为当前请求注入的 traceparent；不存在或为空时返回 None。"""
    return _traceparent_in(_request_context())


# ---------------------------------------------------------------------------
# OpenTelemetry 的可选依赖
# ---------------------------------------------------------------------------

# ``opentelemetry.trace`` 模块：首次成功导入后缓存。
_trace_module: Any = None
# 首次导入失败（没有安装 opentelemetry-api）后置为 True，不再重复尝试。
_trace_missing = False
# 由 _SpanMixin 与 opentelemetry.trace.Span 组合而成的类，确认依赖可用之后才创建。
_span_class: Any = None
# 名为 ``pyrox`` 的 tracer。代理 tracer 会在 SDK 设置 provider 之后自动转发。
_tracer: Any = None


def _otel_trace() -> Any:
    """返回 ``opentelemetry.trace`` 模块；没有安装时返回 None。

    导入放在函数内部，保证只把 pyrox 当作配置描述符使用、并不关心追踪的业务工程
    不必安装 OpenTelemetry。
    """
    global _trace_module, _trace_missing, _span_class
    if _trace_module is None and not _trace_missing:
        try:
            _trace_module = importlib.import_module("opentelemetry.trace")
        except ImportError:
            _trace_missing = True
            _logger.debug("未安装 opentelemetry-api，pyrox.tracing 的 span 为空操作")
        else:
            _span_class = type(
                "_PyroxSpan",
                (_SpanMixin, _trace_module.Span),
                {"__module__": __name__, "__doc__": _SpanMixin.__doc__},
            )
    return _trace_module


def _get_tracer() -> Any:
    global _tracer
    if _tracer is None:
        _tracer = _otel_trace().get_tracer(_INSTRUMENTATION_NAME)
    return _tracer


# ---------------------------------------------------------------------------
# 父上下文
# ---------------------------------------------------------------------------


def _parent_context(trace_module: Any) -> Any:
    """决定新 span 的父上下文。

    - 当前已经处于某个有效的 span 之中（例如嵌套调用）：返回 None，让 tracer 以当前
      span 作为父级；
    - 否则若引擎注入了 traceparent：从它提取父上下文，新 span 就成为 Rust 侧 span 的
      子 span；
    - 否则返回 None，新 span 是根 span。
    """
    current = trace_module.get_current_span().get_span_context()
    if current.is_valid:
        return None

    request_ctx = _request_context()
    traceparent = _traceparent_in(request_ctx)
    if traceparent is None:
        return None

    from opentelemetry import propagate  # 延迟导入：传播器与 trace 同属 opentelemetry-api

    carrier: dict[str, str] = {"traceparent": traceparent}
    for key in _PROPAGATION_KEYS:
        value = request_ctx.get(key) if request_ctx else None
        if isinstance(value, str) and value:
            carrier[key] = value
    return propagate.extract(carrier)


# ---------------------------------------------------------------------------
# span 对象
# ---------------------------------------------------------------------------


class _SpanMixin:
    """由 :func:`start_span` 返回的 span 所用的委托逻辑：在真实的 span 之上管理
    "当前 span"的生命周期。

    运行期的类 ``_PyroxSpan`` 由它与 ``opentelemetry.trace.Span`` 组合而成，因此
    ``isinstance(sp, opentelemetry.trace.Span)`` 成立。``opentelemetry.trace.Span``
    的方法全部原样转发，其余属性（例如 SDK span 的 ``end_time``）也转发给内部 span。
    与直接使用 SDK span 的唯一区别是：调用 :meth:`end` 时会同时退出 ``use_span``
    的上下文，把当前 span 恢复成进入之前的状态。
    """

    __slots__ = ("_inner", "_use_span")

    def __init__(self, inner: "trace.Span", use_span_cm: Any) -> None:
        self._inner = inner
        # use_span 的上下文管理器已经进入。必须一直持有它：一旦被回收，生成器会在
        # yield 处收到 GeneratorExit 并执行 finally 里的 detach，当前 span 随即被重置。
        self._use_span = use_span_cm

    # -- 生命周期 -------------------------------------------------------------

    def end(self) -> None:
        use_span_cm, self._use_span = self._use_span, None
        if use_span_cm is not None:
            # 退出上下文管理器：detach，恢复之前的当前 span。
            use_span_cm.__exit__(None, None, None)
        self._inner.end()

    def __enter__(self) -> Any:
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.end()

    # -- opentelemetry.trace.Span 的接口，全部转发 -----------------------------

    def get_span_context(self) -> "SpanContext":
        return self._inner.get_span_context()

    def set_attribute(self, key: str, value: Any) -> None:
        self._inner.set_attribute(key, value)

    def set_attributes(self, attributes: Mapping[str, Any]) -> None:
        self._inner.set_attributes(attributes)

    def add_event(self, name: str, attributes: Mapping[str, Any] | None = None) -> None:
        self._inner.add_event(name, attributes)

    def add_link(self, link: Any) -> None:
        self._inner.add_link(link)

    def update_name(self, name: str) -> None:
        self._inner.update_name(name)

    def is_recording(self) -> bool:
        return self._inner.is_recording()

    def record_exception(
        self, exception: BaseException, attributes: Mapping[str, Any] | None = None
    ) -> None:
        self._inner.record_exception(exception, attributes)

    def set_status(self, status: Any, description: str | None = None) -> None:
        self._inner.set_status(status, description)

    # -- 其余属性转发给内部 span ----------------------------------------------

    def __getattr__(self, name: str) -> Any:
        # 只有常规查找失败时才会调用到这里；_inner 在 __init__ 里一定已设置。
        inner = object.__getattribute__(self, "_inner")
        return getattr(inner, name)

    def __repr__(self) -> str:
        return f"<pyrox span {self.get_span_context()!r}>"


class _NoopSpanContext:
    """空操作 span 的上下文：全部无效，形状与 ``opentelemetry.trace.SpanContext`` 一致。"""

    __slots__ = ()

    trace_id = 0
    span_id = 0
    trace_flags = 0
    trace_state: tuple[Any, ...] = ()
    is_remote = False

    @property
    def is_valid(self) -> bool:
        return False

    def __repr__(self) -> str:
        return (
            "SpanContext(trace_id=0x00000000000000000000000000000000, "
            "span_id=0x0000000000000000, trace_flags=0x00, trace_state=[], is_remote=False)"
        )


_INVALID_SPAN_CONTEXT = _NoopSpanContext()


class _NoopSpan:
    """没有安装 ``opentelemetry-api`` 时 :func:`start_span` 返回的空操作 span。

    接口与 ``opentelemetry.trace.Span`` 保持一致，所有方法都不做任何事。
    """

    __slots__ = ("_name",)

    def __init__(self, name: str) -> None:
        self._name = name

    def get_span_context(self) -> _NoopSpanContext:
        return _INVALID_SPAN_CONTEXT

    def set_attribute(self, key: str, value: Any) -> None:
        pass

    def set_attributes(self, attributes: Mapping[str, Any]) -> None:
        pass

    def add_event(self, name: str, attributes: Mapping[str, Any] | None = None) -> None:
        pass

    def add_link(self, link: Any) -> None:
        pass

    def update_name(self, name: str) -> None:
        self._name = name

    def is_recording(self) -> bool:
        return False

    def record_exception(
        self, exception: BaseException, attributes: Mapping[str, Any] | None = None
    ) -> None:
        pass

    def set_status(self, status: Any, description: str | None = None) -> None:
        pass

    def end(self) -> None:
        pass

    def __enter__(self) -> "_NoopSpan":
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.end()

    def __repr__(self) -> str:
        return f"<pyrox noop span {self._name!r}>"


# ---------------------------------------------------------------------------
# 公开 API
# ---------------------------------------------------------------------------


def start_span(name: str, **attributes: Any) -> "trace.Span":
    """基于当前请求的 traceparent 创建一个 span，并把它设为当前 span。

    - 如果当前已处于某个 pyrox span 之中，新 span 是它的子 span；
    - 否则如果引擎注入了 traceparent：用它提取出父上下文，新 span 的 trace_id 与父级
      相同，parent_span_id 指向 Rust 侧的 span；
    - 否则（例如在单元测试或独立脚本中）：创建一个根 span。

    ``attributes`` 作为 span 的属性记录。返回的 span 已被 start；调用方用
    ``with start_span("name"):`` 或者在 finally 中调用 ``end()``。``end()`` 会同时把当前
    span 恢复成创建之前的状态。

    新 span 在返回的那一刻起就是当前 span：在 ``async`` 函数里紧跟在后面（任何 ``await``
    之前）调用 :func:`current_span_id` 读到的就是它。当前 span 保存在 OpenTelemetry 的
    context 里，它基于 ``contextvars``，因此 ``await`` 之后以及并发任务之间都各自独立。

    没有安装 ``opentelemetry-api`` 时返回一个不做任何事的空操作 span。
    """
    trace_module = _otel_trace()
    if trace_module is None:
        return _NoopSpan(name)

    context = _parent_context(trace_module)
    inner = _get_tracer().start_span(
        name,
        context=context,
        kind=trace_module.SpanKind.INTERNAL,
        attributes=attributes,
    )
    use_span_cm = trace_module.use_span(inner, end_on_exit=False)
    use_span_cm.__enter__()
    return _span_class(inner, use_span_cm)


@contextmanager
def span(name: str, **attributes: Any) -> Iterator["trace.Span"]:
    """``start_span`` 的上下文管理器形式，退出时自动 end，并恢复之前的当前 span。

    代码块抛出异常时，与 ``tracer.start_as_current_span`` 的约定一致：如果 span 正在
    记录，把异常记为事件并将状态置为 ERROR，然后异常继续向外抛出。
    """
    sp = start_span(name, **attributes)
    try:
        yield sp
    except Exception as exc:
        if sp.is_recording():
            trace_module = _otel_trace()
            sp.record_exception(exc)
            sp.set_status(
                trace_module.Status(
                    status_code=trace_module.StatusCode.ERROR,
                    description=f"{type(exc).__name__}: {exc}",
                )
            )
        raise
    finally:
        sp.end()


def _current_span_context() -> "SpanContext | None":
    """返回当前 span 的上下文；没有安装 opentelemetry-api 时返回 None。"""
    trace_module = _otel_trace()
    if trace_module is None:
        return None
    return trace_module.get_current_span().get_span_context()


def current_trace_id() -> str | None:
    """返回当前 span 的 trace_id，以 32 位十六进制字符串表示；没有 span 时返回 None。

    没有安装 ``opentelemetry-sdk`` 时 tracer 不会真正生成 span（上下文无效），此时同样
    返回 None；需要在日志里关联请求的话，可以改用 :func:`current_traceparent`。
    """
    ctx = _current_span_context()
    if ctx is None or ctx.trace_id == 0:
        return None
    return format(ctx.trace_id, "032x")


def current_span_id() -> str | None:
    """返回当前 span 的 span_id，以 16 位十六进制字符串表示；没有 span 时返回 None。"""
    ctx = _current_span_context()
    if ctx is None or ctx.span_id == 0:
        return None
    return format(ctx.span_id, "016x")
