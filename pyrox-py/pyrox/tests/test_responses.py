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


def test_streaming_parts_expose_iterator_to_engine():
    """__pyrox_stream_parts__ 返回 (status, headers, iterator)：引擎逐块拉取，不等待读完。"""
    from pyrox.http import StreamingResponse

    chunks = [b"a", b"b"]
    resp = StreamingResponse(iter(chunks), media_type="text/plain")
    status, headers, iterator = resp.__pyrox_stream_parts__()
    assert status == 200
    assert ("Content-Type", "text/plain") in headers
    assert next(iterator) == b"a"  # 迭代器原样交给引擎，尚未消费


def test_streaming_sync_to_http_reads_all():
    """非引擎场景（测试）可用 to_http 一次性读完同步迭代器。"""
    from pyrox.http import StreamingResponse

    def gen():
        yield "line1\n"
        yield "line2\n"

    resp = StreamingResponse(gen(), headers={"Cache-Control": "no-store"})
    assert resp.to_http() == (200, [("Cache-Control", "no-store")], b"line1\nline2\n")


def test_streaming_without_media_type_has_no_content_type():
    from pyrox.http import StreamingResponse

    _, headers, _ = StreamingResponse(iter([b"x"])).__pyrox_stream_parts__()
    assert all(k.lower() != "content-type" for k, _ in headers)


def test_streaming_async_to_http_requires_engine():
    """异步迭代器只能在协程中消费：to_http 抛 RuntimeError，引擎走 __pyrox_stream_parts__。"""
    from pyrox.http import StreamingResponse

    async def gen():
        yield b"x"

    resp = StreamingResponse(gen())
    with pytest.raises(RuntimeError):
        resp.to_http()
    _, _, iterator = resp.__pyrox_stream_parts__()
    assert hasattr(iterator, "__anext__")


def test_streaming_is_empty_when_iterator_is_empty():
    from pyrox.http import StreamingResponse

    assert StreamingResponse(iter([])).to_http() == (200, [], b"")


def test_streaming_rejects_non_bytes_chunks():
    """产出的块必须是 bytes / str / memoryview：引擎按类型转换，其他类型在 Rust 侧报错。"""
    from pyrox.http import StreamingResponse

    with pytest.raises(TypeError):
        StreamingResponse(iter([123])).to_http()


def test_streaming_flags():
    from pyrox.http import StreamingResponse

    assert StreamingResponse(iter([])).streaming is True


def test_file_response_parts(tmp_path):
    """FileResponse 按块读取，带 Content-Length 与 Content-Disposition；media_type 按扩展名猜测。"""
    from pyrox.http import FileResponse

    path = tmp_path / "report.csv"
    path.write_bytes(b"a,b\n1,2\n")
    resp = FileResponse(path, chunk_size=3)
    status, headers, iterator = resp.__pyrox_stream_parts__()
    assert status == 200
    assert ("Content-Type", "text/csv; charset=utf-8") in headers
    assert ("Content-Disposition", 'attachment; filename="report.csv"') in headers
    assert ("Content-Length", str(path.stat().st_size)) in headers
    assert b"".join(iterator) == b"a,b\n1,2\n"  # 分块读，每块 ≤ 3 字节


def test_file_response_explicit_media_type_and_filename(tmp_path):
    from pyrox.http import FileResponse

    path = tmp_path / "data.bin"
    path.write_bytes(b"x")
    resp = FileResponse(path, media_type="application/x-custom", filename="download.bin")
    _, headers, _ = resp.__pyrox_stream_parts__()
    assert ("Content-Type", "application/x-custom") in headers
    assert ("Content-Disposition", 'attachment; filename="download.bin"') in headers


def test_file_response_missing_file():
    from pyrox.http import FileResponse

    with pytest.raises(FileNotFoundError):
        FileResponse("/nonexistent/file.txt").__pyrox_stream_parts__()
