"""响应快捷方式：HTMLResponse、PlainTextResponse、StreamingResponse。

引擎按类名含 ``Response`` 识别对象并调用 ``to_http()``；这里直接检查 ``to_http()`` 的输出。
``StreamingResponse`` 的异步迭代器由引擎通过 ``__pyrox_stream__`` 在协程里消费，单元测试里手动等待它。
"""

from __future__ import annotations

import asyncio

import pytest

from pyrox.http import HTMLResponse, PlainTextResponse, Response, StreamingResponse


def run(coro):
    return asyncio.run(coro)


# ---------------------------------------------------------------------------
# HTMLResponse / PlainTextResponse
# ---------------------------------------------------------------------------


def test_html_response_sets_media_type():
    resp = HTMLResponse("<h1>hi</h1>")
    assert isinstance(resp, Response)
    assert resp.to_http() == (200, {"Content-Type": "text/html; charset=utf-8"}, b"<h1>hi</h1>")


def test_plain_text_response_sets_media_type():
    resp = PlainTextResponse("hello")
    assert resp.to_http() == (200, {"Content-Type": "text/plain; charset=utf-8"}, b"hello")


def test_html_and_plain_text_accept_status_and_headers():
    resp = HTMLResponse("created", status_code=201, headers={"X-Trace": "t1"})
    assert resp.to_http() == (201, {"X-Trace": "t1", "Content-Type": "text/html; charset=utf-8"}, b"created")
    resp = PlainTextResponse("x", status_code=404, headers={"Content-Type": "text/x-custom"})
    # 显式给出的 Content-Type 优先于默认的 media_type
    assert resp.to_http()[1] == {"Content-Type": "text/x-custom"}


def test_class_names_identifiable_by_engine():
    """引擎按类名包含 "Response" 识别自定义响应。"""
    for cls in (HTMLResponse, PlainTextResponse, StreamingResponse):
        assert "Response" in cls.__name__


# ---------------------------------------------------------------------------
# StreamingResponse
# ---------------------------------------------------------------------------


def test_streaming_sync_iterator_is_drained_in_to_http():
    """同步迭代器：to_http() 直接读完，产出 bytes 与 str 都可以。"""
    resp = StreamingResponse(iter([b"a", "b", "c"]), media_type="text/plain")
    assert resp.to_http() == (200, {"Content-Type": "text/plain"}, b"abc")


def test_streaming_sync_generator():
    def chunks():
        yield "line1\n"
        yield "line2\n"

    resp = StreamingResponse(chunks(), headers={"Cache-Control": "no-store"})
    assert resp.to_http() == (200, {"Cache-Control": "no-store"}, b"line1\nline2\n")


def test_streaming_without_media_type_has_no_content_type():
    """media_type 缺省时不设置 Content-Type，与 FastAPI 一致。"""
    assert StreamingResponse(iter([b"x"])).to_http()[1] == {}


def test_streaming_async_iterator_requires_engine_to_drain():
    """异步迭代器不能在同步的 to_http() 里消费：直接调用抛 RuntimeError，等待 __pyrox_stream__ 后可读。"""

    async def gen():
        yield "x"
        yield b"y"

    resp = StreamingResponse(gen(), status_code=200, headers={"X-Trace": "t"})
    with pytest.raises(RuntimeError, match="异步迭代器"):
        resp.to_http()
    run(resp.__pyrox_stream__())
    assert resp.to_http() == (200, {"X-Trace": "t"}, b"xy")


def test_streaming_engine_drain_also_accepts_sync_iterator():
    """引擎调用 __pyrox_stream__ 时不区分迭代器类型：同步迭代器同样被读完。"""
    resp = StreamingResponse(iter(["a", "b"]))
    run(resp.__pyrox_stream__())
    assert resp.to_http() == (200, {}, b"ab")


def test_streaming_is_empty_when_iterator_is_empty():
    resp = StreamingResponse(iter([]))
    assert resp.to_http() == (200, {}, b"")


def test_streaming_rejects_non_bytes_chunks():
    with pytest.raises(TypeError, match="bytes 或 str"):
        StreamingResponse(iter([1, 2])).to_http()


def test_streaming_flags():
    """``streaming`` 标志位为 True；``content`` 是构造时传入的迭代器。"""
    it = iter([b"x"])
    resp = StreamingResponse(it)
    assert resp.streaming is True
    assert resp.content is it
    assert isinstance(resp, Response)
