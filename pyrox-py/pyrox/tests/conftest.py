"""pyrox 测试的公共 fixture。

单元测试的环境里没有 Rust 引擎，宿主模块 ``pyrox_host`` 也就不存在。这里提供两种
模拟方式：

- ``no_host``：让 ``import pyrox_host`` 失败，模拟引擎尚未注入（或独立脚本）的情形；
- ``fake_host``：向 ``sys.modules`` 注入一个假的 ``pyrox_host``，它带有与引擎源码
  （``crates/pyrox-rt/src/host_module.py``）相同形状的 ``REQUEST_CONTEXT`` 变量。

另外，如果安装了 ``opentelemetry-sdk``，会为整个测试会话设置一个带内存导出器的
tracer provider，用来校验 span 的父子关系。
"""

from __future__ import annotations

import contextvars
import sys
import types
from typing import Iterator

import pytest

TRACEPARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
PARENT_SPAN_ID = "00f067aa0ba902b7"


def _sdk():
    """返回 opentelemetry.sdk.trace；没有安装 SDK 时返回 None。"""
    try:
        import opentelemetry.sdk.trace  # noqa: F401
    except ImportError:
        return None
    import opentelemetry.sdk.trace as sdk_trace

    return sdk_trace


@pytest.fixture(scope="session")
def exporter():
    """会话级的内存导出器。需要 opentelemetry-sdk；没有安装时跳过相关测试。"""
    sdk_trace = _sdk()
    if sdk_trace is None:
        pytest.skip("需要 opentelemetry-sdk 才能校验导出的 span")
    from opentelemetry import trace
    from opentelemetry.sdk.trace.export import SimpleSpanProcessor
    from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

    memory = InMemorySpanExporter()
    if not isinstance(trace.get_tracer_provider(), sdk_trace.TracerProvider):
        # 全局 provider 只能设置一次；整个会话共用。
        provider = sdk_trace.TracerProvider()
        provider.add_span_processor(SimpleSpanProcessor(memory))
        trace.set_tracer_provider(provider)
    return memory


@pytest.fixture
def no_host(monkeypatch) -> Iterator[None]:
    """让 ``import pyrox_host`` 失败。"""
    monkeypatch.setitem(sys.modules, "pyrox_host", None)
    yield


@pytest.fixture
def fake_host(monkeypatch) -> Iterator[contextvars.ContextVar]:
    """注入一个假的 ``pyrox_host``，返回它的 ``REQUEST_CONTEXT`` 变量。测试结束后清除。"""
    host = types.ModuleType("pyrox_host")
    host.REQUEST_CONTEXT = contextvars.ContextVar("pyrox_request_context", default={})
    monkeypatch.setitem(sys.modules, "pyrox_host", host)
    yield host.REQUEST_CONTEXT


@pytest.fixture
def engine_context(fake_host) -> Iterator[contextvars.ContextVar]:
    """模拟引擎调用 handler 前的注入：在当前上下文里写入带 traceparent 的字典。"""
    token = fake_host.set({"traceparent": TRACEPARENT})
    try:
        yield fake_host
    finally:
        fake_host.reset(token)
