"""handler 的请求上下文与响应对象。

handler 接收一个 ``ctx`` 字典，返回一个字典或一个 :class:`Response`。
"""
from __future__ import annotations

import json as _json
from typing import Any, Mapping

from pydantic import BaseModel, Field

__all__ = ["Response", "JSONResponse", "RedirectResponse"]


class Response(BaseModel):
    """handler 的自定义响应：状态码、响应头与响应体。

    引擎按类名识别这个类型；``body`` 是字符串时原样发送，``json_body`` 不为 ``None`` 时
    序列化为 JSON 并自动设置 ``Content-Type``。
    """

    status_code: int = Field(default=200, ge=100, le=599)
    headers: dict[str, str] = Field(default_factory=dict)
    body: str | bytes | None = None
    json_body: Any = None
    media_type: str | None = None

    def to_http(self) -> tuple[int, dict[str, str], bytes]:
        """转换为引擎可读取的 ``(status_code, headers, body_bytes)``。"""
        headers = dict(self.headers)
        if self.json_body is not None:
            payload = _json.dumps(self.json_body, ensure_ascii=False).encode("utf-8")
            headers.setdefault("Content-Type", "application/json; charset=utf-8")
            return self.status_code, headers, payload
        if isinstance(self.body, bytes):
            payload = self.body
        else:
            payload = (self.body or "").encode("utf-8")
        if self.media_type and "Content-Type" not in headers:
            headers["Content-Type"] = self.media_type
        return self.status_code, headers, payload


def JSONResponse(data: Any, status_code: int = 200, headers: Mapping[str, str] | None = None) -> Response:
    """返回 JSON 响应的快捷方式。"""
    return Response(status_code=status_code, headers=dict(headers or {}), json_body=data)


def RedirectResponse(location: str, status_code: int = 302) -> Response:
    """返回重定向响应的快捷方式。"""
    return Response(status_code=status_code, headers={"Location": location}, body="")
