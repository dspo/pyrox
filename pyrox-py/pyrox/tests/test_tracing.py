"""pyrox.tracing 的单元测试。

覆盖五类场景：

1. 没有 ``pyrox_host``、也没有上下文时，创建的是根 span；
2. 引擎注入 traceparent 后，新 span 与 Rust 侧的 span 在同一条 trace 中，并以它为父级；
3. ``span()`` 退出后 span 已结束、当前 span 已恢复；
4. ``async`` 函数里 ``await`` 之后当前 span 不会丢失，并发任务互不干扰；
5. ``current_trace_id`` / ``current_span_id`` 的格式。

需要 ``opentelemetry-sdk`` 才能校验的断言（真实的 trace_id、父子关系）用 ``exporter``
fixture 标出；没有安装 SDK 时这些测试会被跳过，其余测试只依赖 ``opentelemetry-api``。
"""

from __future__ import annotations

import asyncio
import contextvars
import pathlib
import re
import subprocess
import sys
import textwrap
import threading
import types
from contextlib import contextmanager

import pytest

import pyrox
from pyrox import (
    current_span_id,
    current_trace_id,
    current_traceparent,
    span,
    start_span,
)
from pyrox.tracing import _NoopSpan, _otel_trace

from .conftest import PARENT_SPAN_ID, TRACE_ID, TRACEPARENT

_HEX_32 = re.compile(r"^[0-9a-f]{32}$")
_HEX_16 = re.compile(r"^[0-9a-f]{16}$")
_MISSING = object()


@contextmanager
def injected_module(name, module):
    """临时向 sys.modules 注入一个模块，退出时恢复。"""
    previous = sys.modules.get(name, _MISSING)
    sys.modules[name] = module
    try:
        yield
    finally:
        if previous is _MISSING:
            sys.modules.pop(name, None)
        else:
            sys.modules[name] = previous


def _otel():
    """opentelemetry.trace；没有安装时为 None。"""
    try:
        import opentelemetry.trace as trace
    except ImportError:
        return None
    return trace


def _finished(exporter):
    """取出到目前为止导出的全部 span。"""
    return exporter.get_finished_spans()


class _SpyTracer:
    """记录 ``start_span`` 收到的 context，并像只有 opentelemetry-api 时那样返回不记录的 span。

    没有安装 SDK 时，用它校验 pyrox 传给 tracer 的父上下文是否正确。
    """

    def __init__(self, trace):
        self._trace = trace
        self.calls = []

    def start_span(self, name, context=None, kind=None, attributes=None, **kwargs):
        self.calls.append((name, context, kind, attributes))
        return self._trace.NonRecordingSpan(self._trace.INVALID_SPAN_CONTEXT)


@pytest.fixture
def spy_tracer(monkeypatch):
    """用间谍 tracer 替换 pyrox 的 tracer；返回它以供断言。"""
    trace = _otel()
    if trace is None:
        pytest.skip("需要 opentelemetry-api")
    spy = _SpyTracer(trace)
    monkeypatch.setattr(pyrox.tracing, "_tracer", spy)
    return spy


# ---------------------------------------------------------------------------
# 导出
# ---------------------------------------------------------------------------


def test_public_exports():
    """追踪函数可以从包顶层导入，并且都在 ``__all__`` 里。"""
    for name in ("current_traceparent", "start_span", "span", "current_trace_id", "current_span_id"):
        assert hasattr(pyrox, name)
        assert name in pyrox.__all__
    # 原有的配置模型保持不变。
    assert "GatewayConfig" in pyrox.__all__


# ---------------------------------------------------------------------------
# 1. 没有宿主模块、没有上下文
# ---------------------------------------------------------------------------


def test_no_traceparent_without_host(no_host):
    assert current_traceparent() is None


def test_traceparent_empty_or_missing(fake_host):
    """引擎没有可用上下文时写入空字符串；默认值是空字典。两种情况都视为没有 traceparent。"""
    assert current_traceparent() is None  # 默认值 {}

    token = fake_host.set({"traceparent": ""})
    try:
        assert current_traceparent() is None
        fake_host.set({"request_id": "abc"})
        assert current_traceparent() is None
    finally:
        fake_host.reset(token)


def test_start_span_without_context_is_root(no_host, exporter):
    """没有 traceparent 时创建根 span：没有父级，trace id 是新生成的。"""
    before = len(_finished(exporter))
    with span("x") as sp:
        assert sp.get_span_context().is_valid
    (finished,) = _finished(exporter)[before:]
    assert finished.parent is None
    assert format(finished.context.trace_id, "032x") != TRACE_ID


def test_api_only_tracer_yields_non_recording_span():
    """只安装了 opentelemetry-api、没有 SDK 时，tracer 返回不记录的 span；pyrox 不能抛异常。

    SDK 的 tracer provider 一旦设置就无法撤销，所以这个场景放在子进程里验证。
    """
    if _otel() is None:
        pytest.skip("需要 opentelemetry-api")
    source_root = str(pathlib.Path(__file__).resolve().parents[2])  # python/
    code = textwrap.dedent(
        f"""
        import sys
        sys.path.insert(0, {source_root!r})
        from opentelemetry import trace
        from pyrox import span, start_span, current_trace_id, current_span_id

        sp = start_span("x")
        assert isinstance(sp, trace.Span)
        assert sp.get_span_context() == trace.INVALID_SPAN_CONTEXT
        assert not sp.is_recording()
        # span 不记录时上下文无效，不能返回 32 个 0 这样的假 trace_id。
        assert current_trace_id() is None and current_span_id() is None
        sp.end()
        with span("api-only"):
            assert current_trace_id() is None
        print("OK")
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert "OK" in result.stdout


# ---------------------------------------------------------------------------
# 2. 引擎注入 traceparent：成为 Rust 侧 span 的子 span
# ---------------------------------------------------------------------------


def test_child_span_follows_injected_traceparent(engine_context, spy_tracer):
    """traceparent 存在时，用它的上下文作为父级：新 span 的 trace_id 与 Rust 侧相同。"""
    assert current_traceparent() == TRACEPARENT

    sp = start_span("child")
    sp.end()

    [(name, context, kind, attributes)] = spy_tracer.calls
    assert name == "child" and kind is _otel().SpanKind.INTERNAL and attributes == {}
    parent = _otel().get_current_span(context).get_span_context()
    assert format(parent.trace_id, "032x") == TRACE_ID
    assert format(parent.span_id, "016x") == PARENT_SPAN_ID
    assert parent.is_remote is True


def test_child_span_parent_is_rust_span(engine_context, exporter):
    """安装了 SDK 时，还可以进一步校验父级就是 traceparent 里那个 Rust 侧的 span。"""
    before = len(_finished(exporter))
    with span("child", key="value") as sp:
        assert current_span_id() == format(sp.get_span_context().span_id, "016x")

    (finished,) = _finished(exporter)[before:]
    assert finished.name == "child"
    assert format(finished.context.trace_id, "032x") == TRACE_ID
    assert finished.parent is not None
    assert format(finished.parent.span_id, "016x") == PARENT_SPAN_ID
    assert finished.parent.is_remote is True
    assert dict(finished.attributes) == {"key": "value"}
    assert finished.kind is _otel().SpanKind.INTERNAL
    assert finished.instrumentation_scope.name == "pyrox"


def test_invalid_traceparent_falls_back_to_root(fake_host, spy_tracer):
    """格式非法的 traceparent 不会被采信，退化为根 span（没有父级）。"""
    token = fake_host.set({"traceparent": "not-a-traceparent"})
    try:
        assert current_traceparent() == "not-a-traceparent"
        start_span("child").end()
    finally:
        fake_host.reset(token)

    [(_, context, _, _)] = spy_tracer.calls
    assert not _otel().get_current_span(context).get_span_context().is_valid


def test_tracestate_is_forwarded_when_present(fake_host, exporter):
    """请求上下文里带有 tracestate 时，一并交给传播器。"""
    token = fake_host.set(
        {"traceparent": TRACEPARENT, "tracestate": "vendor=abc"}
    )
    try:
        with span("child"):
            pass
    finally:
        fake_host.reset(token)

    finished = _finished(exporter)[-1]
    assert finished.parent.trace_state.get("vendor") == "abc"


# ---------------------------------------------------------------------------
# 3. span() 退出后：span 已结束，当前 span 已恢复
# ---------------------------------------------------------------------------


def test_span_context_manager_ends_and_restores(no_host, exporter):
    before = len(_finished(exporter))
    assert current_trace_id() is None

    with span("op", key="value") as sp:
        assert sp.end_time is None  # 尚未结束
        assert current_span_id() is not None

    assert sp.end_time is not None
    assert current_trace_id() is None
    assert current_span_id() is None

    (finished,) = _finished(exporter)[before:]
    assert finished.name == "op"
    assert dict(finished.attributes) == {"key": "value"}
    assert finished.parent is None


def test_start_span_end_restores_current_span(engine_context, exporter):
    """直接调用 start_span / end 的调用方同样会恢复当前 span。"""
    sp = start_span("manual")
    assert current_trace_id() == TRACE_ID
    assert current_span_id() == format(sp.get_span_context().span_id, "016x")
    sp.end()
    assert current_trace_id() is None
    sp.end()  # 重复调用 end 是无害的
    assert current_trace_id() is None


def test_nested_spans_chain_and_restore(no_host, exporter):
    before = len(_finished(exporter))
    with span("outer") as outer:
        outer_id = format(outer.get_span_context().span_id, "016x")
        with span("inner") as inner:
            assert current_trace_id() == format(inner.get_span_context().trace_id, "032x")
            assert current_span_id() != outer_id
        # 内层退出后回到外层，而不是丢失。
        assert current_span_id() == outer_id
    assert current_span_id() is None

    inner, outer_finished = _finished(exporter)[before:]
    assert outer_finished.name == "outer" and inner.name == "inner"
    assert inner.parent is not None
    assert format(inner.parent.span_id, "016x") == outer_id
    assert inner.context.trace_id == outer_finished.context.trace_id


def test_span_records_exception_and_sets_error(no_host, exporter):
    before = len(_finished(exporter))
    with pytest.raises(RuntimeError), span("op") as sp:
        raise RuntimeError("boom")

    assert sp.end_time is not None
    assert current_trace_id() is None

    (finished,) = _finished(exporter)[before:]
    assert finished.status.status_code is _otel().StatusCode.ERROR
    assert "RuntimeError: boom" in finished.status.description
    assert [event.name for event in finished.events] == ["exception"]


def test_span_with_handled_exception_stays_ok(no_host, exporter):
    """在代码块内部处理掉的异常不算作 span 的错误。"""
    before = len(_finished(exporter))
    with span("op"):
        try:
            raise ValueError("handled")
        except ValueError:
            pass

    (finished,) = _finished(exporter)[before:]
    assert finished.status.status_code is _otel().StatusCode.UNSET
    assert finished.events == ()


# ---------------------------------------------------------------------------
# 4. async：await 之后当前 span 不丢失，并发任务互不干扰
# ---------------------------------------------------------------------------


def test_engine_submission_reads_new_span_immediately(exporter):
    """按引擎的真实提交方式运行 handler：进入 with 块后不需要 await，当前 span 就已经是新 span。

    引擎（pyo3-async-runtimes 的 ``into_future_with_locals``）并不是用
    ``create_task(coro, context=...)`` 创建任务，而是 ``call_soon_threadsafe(cb, context=ctx)``：
    回调在事件循环线程上、在按请求新建的 Context 里执行 ``asyncio.ensure_future(coro)``，
    Task 随后在这个 Context 的副本里运行。这里用后台线程上的事件循环复现同一条路径，
    并在 handler 的第一个同步片段里（任何 await 之前）读取当前 span：它必须已经是新建的
    span，而不是引擎传入的父 span。
    """
    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()

    request_context = contextvars.ContextVar("pyrox_request_context", default={})

    async def traced(ctx):
        before = current_span_id()
        with span("handlers.traced") as sp:
            own = format(sp.get_span_context().span_id, "016x")
            at_enter = current_span_id()  # 紧跟在进入之后，没有 await
            await asyncio.sleep(0)
            after_await = current_span_id()
        after_exit = current_span_id()
        return before, own, at_enter, after_await, after_exit

    def submit_like_engine(handler, traceparent):
        # 对应 python.rs 的 locals_with_values：在引擎线程上复制当前 Context 并写入 REQUEST_CONTEXT。
        per_call = contextvars.copy_context()
        per_call.run(request_context.set, {"traceparent": traceparent})
        done = threading.Event()
        box = {}

        def ensure_future():  # 对应 PyEnsureFuture.__call__：在 per_call 里执行
            task = asyncio.ensure_future(handler({"path": "/x"}))

            def finished(t):
                try:
                    box["result"] = t.result()
                except BaseException as exc:  # noqa: BLE001
                    box["error"] = exc
                done.set()

            task.add_done_callback(finished)

        loop.call_soon_threadsafe(ensure_future, context=per_call)
        assert done.wait(10), "handler 未在 10 秒内完成"
        if "error" in box:
            raise box["error"]
        return box["result"]

    host = types.ModuleType("pyrox_host")
    host.REQUEST_CONTEXT = request_context
    try:
        with injected_module("pyrox_host", host):
            before, own, at_enter, after_await, after_exit = submit_like_engine(traced, TRACEPARENT)
    finally:
        loop.call_soon_threadsafe(loop.stop)
        thread.join(10)
        loop.close()

    assert before is None
    assert at_enter == own
    assert after_await == own
    assert after_exit is None

    finished = exporter.get_finished_spans()[-1]
    assert finished.name == "handlers.traced"
    assert format(finished.context.trace_id, "032x") == TRACE_ID
    assert format(finished.parent.span_id, "016x") == PARENT_SPAN_ID


def test_current_span_survives_await(engine_context, exporter):
    """async 函数里 await 之后，当前 span 仍是 span() 上下文中的那一个。"""

    async def handler():
        with span("op") as sp:
            expected_trace = format(sp.get_span_context().trace_id, "032x")
            expected_span = format(sp.get_span_context().span_id, "016x")
            await asyncio.sleep(0)
            assert current_trace_id() == expected_trace == TRACE_ID
            assert current_span_id() == expected_span
            await asyncio.sleep(0.01)
            assert current_span_id() == expected_span
        assert current_trace_id() is None

    asyncio.run(handler())


def test_concurrent_handlers_keep_their_own_spans(no_host, exporter):
    """并发执行的 handler 各自有独立的当前 span，不会串到别的请求上。"""

    async def handler(name, barrier):
        with span(name) as sp:
            mine = format(sp.get_span_context().span_id, "016x")
            await barrier.wait()
            assert current_span_id() == mine, name
            await asyncio.sleep(0)
            assert current_span_id() == mine, name
        assert current_span_id() is None, name
        return mine

    async def main():
        barrier = asyncio.Barrier(3)
        return await asyncio.gather(
            handler("a", barrier), handler("b", barrier), handler("c", barrier)
        )

    before = len(_finished(exporter))
    span_ids = asyncio.run(main())

    assert len(set(span_ids)) == 3
    finished = _finished(exporter)[before:]
    assert sorted(s.name for s in finished) == ["a", "b", "c"]
    assert len({s.context.trace_id for s in finished}) == 3


# ---------------------------------------------------------------------------
# 5. current_trace_id / current_span_id 的格式
# ---------------------------------------------------------------------------


def test_current_ids_without_span(no_host):
    assert current_trace_id() is None
    assert current_span_id() is None


def test_current_ids_format(no_host, exporter):
    with span("op") as sp:
        trace_id, span_id = current_trace_id(), current_span_id()
        assert trace_id is not None and _HEX_32.match(trace_id)
        assert span_id is not None and _HEX_16.match(span_id)
        assert trace_id == format(sp.get_span_context().trace_id, "032x")
        assert span_id == format(sp.get_span_context().span_id, "016x")
    assert current_trace_id() is None and current_span_id() is None


# ---------------------------------------------------------------------------
# 没有安装 opentelemetry-api：空操作
# ---------------------------------------------------------------------------


@pytest.fixture
def without_opentelemetry(monkeypatch):
    """让模块以为 opentelemetry-api 没有安装。"""
    monkeypatch.setattr(pyrox.tracing, "_trace_module", None)
    monkeypatch.setattr(pyrox.tracing, "_trace_missing", True)
    monkeypatch.setattr(pyrox.tracing, "_tracer", None)
    yield
    monkeypatch.setattr(pyrox.tracing, "_tracer", None)


def test_noop_span_when_opentelemetry_is_missing(no_host, without_opentelemetry):
    assert _otel_trace() is None
    assert current_traceparent() is None

    sp = start_span("x", key="value")
    assert isinstance(sp, _NoopSpan)
    assert not sp.get_span_context().is_valid
    assert sp.get_span_context().trace_id == 0
    assert sp.get_span_context().span_id == 0
    assert sp.is_recording() is False
    # 这些方法都不做任何事，也不能抛异常。
    sp.set_attribute("k", "v")
    sp.set_attributes({"k": "v"})
    sp.add_event("e")
    sp.add_link(None)
    sp.update_name("y")
    sp.record_exception(ValueError("x"))
    sp.set_status(None)
    sp.end()

    assert current_trace_id() is None
    assert current_span_id() is None


def test_noop_span_context_manager(no_host, without_opentelemetry):
    with span("op", key="value") as sp:
        assert isinstance(sp, _NoopSpan)
    with pytest.raises(RuntimeError), span("boom"):
        raise RuntimeError("boom")
    with start_span("with") as sp2:
        assert isinstance(sp2, _NoopSpan)
    assert sp2 is not sp


def test_noop_span_still_reads_traceparent(fake_host, without_opentelemetry):
    """没有安装 opentelemetry-api 时，current_traceparent 仍然正常工作。"""
    token = fake_host.set({"traceparent": TRACEPARENT})
    try:
        assert current_traceparent() == TRACEPARENT
        with span("op"):
            pass
    finally:
        fake_host.reset(token)


def test_import_without_opentelemetry_installed():
    """在真正没有 opentelemetry 的解释器里，导入 pyrox 与调用追踪函数都不能失败。"""
    source_root = str(pathlib.Path(__file__).resolve().parents[2])  # python/
    code = textwrap.dedent(
        f"""
        import sys
        sys.path.insert(0, {source_root!r})  # 使用源码树，而不是 site-packages 里的安装副本
        sys.modules["opentelemetry"] = None  # 让 import opentelemetry 直接失败
        import pyrox
        assert pyrox.__file__.startswith({source_root!r})
        from pyrox import span, start_span, current_trace_id, current_span_id, current_traceparent
        assert current_traceparent() is None
        assert current_trace_id() is None and current_span_id() is None
        with span("x", key="value") as sp:
            sp.set_attribute("a", 1)
            sp.record_exception(ValueError("x"))
            sp.set_status(None)
            assert current_trace_id() is None
        sp = start_span("y")
        sp.end()
        print("OK")
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert "OK" in result.stdout
