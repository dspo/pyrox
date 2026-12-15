"""pyrox._signature 与 pyrox._depends 的单元测试。

测试环境里没有 Rust 引擎，这里用 :class:`FakeRequest` 模拟引擎传给 handler 的 Request
代理对象；宿主模块 ``pyrox_host`` 用 ``conftest.py`` 里的 fixture 模拟。
"""

from __future__ import annotations

from typing import Annotated

import asyncio
from typing import Any  # noqa: E402
from collections.abc import AsyncIterator  # noqa: E402
import inspect
import json

import pytest
from pydantic import BaseModel

from pyrox.http import (
    DependsMarker,
    InvalidParameter,
    MissingParameter,
    Request,
    SignatureError,
    ValidationError,
    auth_subject,
    client_ip,
    compile_handler,
    depends,
    error_response,
    header,
    trace_id,
)
from pyrox.tests.conftest import TRACE_ID, TRACEPARENT


# ---------------------------------------------------------------------------
# FakeRequest：模拟 crates/pyrox-core/src/request.rs 中由 Rust 实现的 Request
# ---------------------------------------------------------------------------


class FakeHeaders:
    """名称大小写不敏感的请求头。``items`` 的值可以是字符串，也可以是字符串列表（同名头多次出现）。"""

    def __init__(self, items: dict[str, str | list[str]] | None = None):
        # 与 Rust 侧的 HeaderMap 一致：按名称分组，组内保留出现顺序。
        self._items: dict[str, list[str]] = {}
        for k, v in (items or {}).items():
            self._items.setdefault(k.lower(), []).extend([v] if isinstance(v, str) else list(v))

    def get(self, name: str, default: str | None = None) -> str | None:
        values = self._items.get(name.lower())
        return values[0] if values else default

    def get_list(self, name: str) -> list[str]:
        return list(self._items.get(name.lower(), ()))

    def multi_items(self) -> list[tuple[str, str]]:
        return [(k, v) for k, values in self._items.items() for v in values]

    def __contains__(self, name: str) -> bool:
        return name.lower() in self._items


class FakeBody:
    def __init__(self, payload=None, raw: bytes | None = None, invalid_json: bool = False):
        self._payload = payload
        self._raw = raw
        self._invalid_json = invalid_json
        self.json_calls = 0

    async def json(self):
        self.json_calls += 1
        if self._invalid_json:
            raise ValueError("invalid JSON")
        return self._payload

    async def form(self):
        return {}

    async def bytes(self):
        return memoryview(self._raw or b"")

    async def multipart(self):
        if not getattr(self, "is_multipart", False):
            raise ValueError("请求体不是 multipart/form-data，缺少 boundary")
        return {"fields": self.fields, "files": self.files}


class FakeRequest:
    def __init__(
        self,
        query: dict[str, str] | None = None,
        path_params: dict[str, str] | None = None,
        headers: dict[str, str] | None = None,
        body=None,
        client_ip: str | None = "203.0.113.7",
        cookies: dict[str, str] | None = None,
        query_list: dict[str, list[str]] | None = None,
        host: str | None = "gateway.example",
    ):
        self.method = "POST"
        self.path = "/tenants/42/quota"
        self.host = host
        self.client_ip = client_ip
        self.content_type = "application/json"
        self.query = query or {}
        # 与 Rust 侧一致：query_list 保留重复的键；没有显式给出时按 query 的单值推导。
        self.query_list = query_list if query_list is not None else {k: [v] for k, v in self.query.items()}
        self.query_string = "&".join(f"{k}={v}" for k, v in self.query.items())
        self.headers = FakeHeaders(headers)
        self.path_params = path_params or {}
        self.body = FakeBody(body) if not isinstance(body, FakeBody) else body
        self.cookies = cookies or {}

    @property
    def url(self) -> str:
        # 与 Rust 侧同样的拼接规则，用于断言存根里声明的属性名。
        base = f"http://{self.host}" if self.host else "http://localhost"
        return f"{base}{self.path}" + (f"?{self.query_string}" if self.query_string else "")

    @property
    def base_url(self) -> str:
        return f"http://{self.host}/" if self.host else "http://localhost/"


class QuotaBody(BaseModel):
    limit: int
    unit: str = "tokens"


class OtherBody(BaseModel):
    name: str


def run(coro):
    """测试环境没有安装 pytest-asyncio，统一用 asyncio.run。"""
    return asyncio.run(coro)


def first_param_name(fn) -> str:
    """引擎（PyCallable::param_is_request）判断是否传入 Request 的方式。"""
    return fn.__code__.co_varnames[0]


# ---------------------------------------------------------------------------
# 无需绑定的情况：返回原函数
# ---------------------------------------------------------------------------


async def no_args():
    return "none"


async def only_req(req):
    return req


async def only_req_annotated(req: Request):
    return req


def test_handler_with_only_req_returns_original():
    """第一个参数命名为 req 且只有一个参数：原样返回，引擎直接传入 Request。"""
    assert compile_handler(only_req) is only_req
    assert compile_handler(only_req_annotated) is only_req_annotated


def test_no_arg_handler_is_wrapped_to_swallow_req():
    """无参数 handler 需要包装：引擎总会传入一个参数，包装函数把它吞掉。"""
    wrapped = compile_handler(no_args)
    assert wrapped is not no_args
    assert first_param_name(wrapped) == "req"
    assert run(wrapped(FakeRequest())) == "none"


def test_wrapper_shape_matches_engine_contract():
    """包装函数是一个真实的函数，第一个位置参数为 req，引擎据此传入 Request。"""
    async def handler(tenant_id: int):
        return tenant_id

    wrapped = compile_handler(handler)
    assert inspect.isfunction(wrapped)
    params = list(inspect.signature(wrapped).parameters.values())
    assert [p.name for p in params] == ["req"]
    assert params[0].kind is inspect.Parameter.POSITIONAL_OR_KEYWORD
    assert wrapped.__pyrox_original__ is handler
    assert wrapped.__name__ == "handler"


def test_compile_is_idempotent():
    """已经包装过的函数再编译一次仍得到同一个对象。"""
    async def handler(tenant_id: int):
        return tenant_id

    wrapped = compile_handler(handler)
    assert compile_handler(wrapped) is wrapped


def test_request_class_is_only_a_marker():
    """Request 只用于类型注解，不会在运行期实例化。"""
    assert Request.__module__ == "pyrox._signature"


# ---------------------------------------------------------------------------
# 路径参数
# ---------------------------------------------------------------------------


def test_path_param_str():
    async def handler(tenant_id: str):
        return tenant_id

    wrapped = compile_handler(handler)
    req = FakeRequest(path_params={"tenant_id": "42"})
    assert run(wrapped(req)) == "42"


def test_path_param_int_conversion():
    async def handler(tenant_id: int):
        return tenant_id

    wrapped = compile_handler(handler)
    result = run(wrapped(FakeRequest(path_params={"tenant_id": "42"})))
    assert result == 42 and isinstance(result, int)


def test_path_param_invalid_int_raises_invalid_parameter():
    async def handler(tenant_id: int):
        return tenant_id

    wrapped = compile_handler(handler)
    with pytest.raises(InvalidParameter) as exc_info:
        run(wrapped(FakeRequest(path_params={"tenant_id": "abc"})))
    assert "tenant_id" in str(exc_info.value)
    assert exc_info.value.name == "tenant_id"


def test_path_param_missing_raises_missing_parameter():
    """路径参数在运行期与查询参数合并判断：两处都没有时统一按 MissingParameter 处理。"""
    async def handler(tenant_id: str):
        return tenant_id

    wrapped = compile_handler(handler)
    with pytest.raises(MissingParameter) as exc_info:
        run(wrapped(FakeRequest(path_params={}, query={})))
    assert exc_info.value.name == "tenant_id"


# ---------------------------------------------------------------------------
# 查询参数
# ---------------------------------------------------------------------------


def test_query_param_with_default_uses_default_when_absent():
    async def handler(page: int = 1):
        return page

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={}))) == 1


def test_query_param_int_overrides_default():
    async def handler(page: int = 1):
        return page

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={"page": "7"}))) == 7


def test_query_param_without_default_missing():
    async def handler(q: str):
        return q

    wrapped = compile_handler(handler)
    with pytest.raises(MissingParameter) as exc_info:
        run(wrapped(FakeRequest(query={})))
    assert exc_info.value.name == "q"


def test_query_param_float_and_str():
    async def handler(ratio: float, q: str):
        return (ratio, q)

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={"ratio": "0.5", "q": "hello"}))) == (0.5, "hello")


def test_query_param_invalid_float():
    async def handler(ratio: float):
        return ratio

    wrapped = compile_handler(handler)
    with pytest.raises(InvalidParameter):
        run(wrapped(FakeRequest(query={"ratio": "x"})))


@pytest.mark.parametrize(
    "raw, expected",
    [
        ("true", True), ("True", True), ("TRUE", True), ("1", True), ("yes", True), ("Yes", True),
        ("on", True), ("ON", True),
        ("false", False), ("0", False), ("no", False), ("off", False), ("OFF", False), ("", False),
    ],
)
def test_bool_conversion(raw, expected):
    async def handler(dry_run: bool = False):
        return dry_run

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={"dry_run": raw}))) is expected


@pytest.mark.parametrize("raw", ["maybe", "2", "truee", " y"])
def test_bool_invalid_value_raises_invalid_parameter(raw):
    async def handler(dry_run: bool = False):
        return dry_run

    wrapped = compile_handler(handler)
    with pytest.raises(InvalidParameter) as exc_info:
        run(wrapped(FakeRequest(query={"dry_run": raw})))
    assert exc_info.value.name == "dry_run"
    assert exc_info.value.value == raw


def test_bool_default_is_not_converted():
    """查询参数缺失时原样返回默认值，不对默认值做字符串转换。"""
    async def handler(dry_run: bool = False):
        return dry_run

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={}))) is False


def test_unannotated_with_default_is_taken_from_query_as_string():
    """没有注解但有默认值的参数：从查询参数取值，不转换类型。"""
    async def handler(tag="x"):
        return tag

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={}))) == "x"
    assert run(wrapped(FakeRequest(query={"tag": "123"}))) == "123"


def test_path_param_takes_precedence_over_query():
    """同名时路径参数优先于查询参数。"""
    async def handler(tenant_id: str):
        return tenant_id

    wrapped = compile_handler(handler)
    req = FakeRequest(path_params={"tenant_id": "path"}, query={"tenant_id": "query"})
    assert run(wrapped(req)) == "path"


def test_query_param_can_supply_path_param():
    """路径里没有声明的参数也能从查询参数得到：两者在运行期合并判断。"""
    async def handler(tenant_id: str):
        return tenant_id

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(query={"tenant_id": "from-query"}))) == "from-query"


# ---------------------------------------------------------------------------
# Pydantic 请求体
# ---------------------------------------------------------------------------


def test_body_validation_success():
    async def handler(body: QuotaBody):
        return body

    wrapped = compile_handler(handler)
    result = run(wrapped(FakeRequest(body={"limit": 10})))
    assert isinstance(result, QuotaBody)
    assert result.limit == 10 and result.unit == "tokens"


def test_body_validation_failure_raises_validation_error():
    async def handler(body: QuotaBody):
        return body

    wrapped = compile_handler(handler)
    with pytest.raises(ValidationError) as exc_info:
        run(wrapped(FakeRequest(body={"unit": "x"})))
    error = exc_info.value
    assert error.model is QuotaBody
    assert any(e["loc"] == ("limit",) for e in error.errors)


def test_body_read_is_lazy_and_single():
    """只有声明了 body 参数时才读取请求体，且只读一次。"""
    reads = []

    class CountingBody(FakeBody):
        async def json(self):
            reads.append(1)
            return await super().json()

    async def no_body(page: int = 1):
        return page

    async def with_body(body: QuotaBody, page: int = 1):
        return body

    body = CountingBody({"limit": 1})
    run(compile_handler(no_body)(FakeRequest(body=body)))
    assert reads == []
    run(compile_handler(with_body)(FakeRequest(body=body)))
    assert reads == [1]


def test_body_invalid_json_propagates_value_error():
    """请求体不是合法 JSON 时，req.body.json() 抛出的 ValueError 原样向上传递。"""
    async def handler(body: QuotaBody):
        return body

    wrapped = compile_handler(handler)
    with pytest.raises(ValueError):
        run(wrapped(FakeRequest(body=FakeBody(invalid_json=True))))


# ---------------------------------------------------------------------------
# 依赖
# ---------------------------------------------------------------------------


def test_depends_markers_are_depends_marker_instances():
    assert isinstance(auth_subject(), DependsMarker)
    assert isinstance(client_ip(), DependsMarker)
    assert isinstance(trace_id(), DependsMarker)
    assert isinstance(header("X-Tenant"), DependsMarker)
    assert isinstance(depends(lambda req, ctx: 1), DependsMarker)


def test_depends_client_ip():
    async def handler(ip=client_ip()):
        return ip

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(client_ip="198.51.100.9"))) == "198.51.100.9"


def test_depends_client_ip_none():
    async def handler(ip=client_ip()):
        return ip

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(client_ip=None))) is None


def test_depends_header_case_insensitive_and_default():
    async def handler(tenant=header("X-Tenant"), missing=header("X-None", "fallback")):
        return (tenant, missing)

    wrapped = compile_handler(handler)
    req = FakeRequest(headers={"x-tenant": "acme"})
    assert run(wrapped(req)) == ("acme", "fallback")


def test_depends_trace_id_from_engine_context(engine_context):
    async def handler(tid=trace_id()):
        return tid

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest())) == TRACE_ID


def test_depends_trace_id_none_without_context(fake_host):
    """上下文里没有 traceparent（或宿主模块不存在）时返回 None。"""
    async def handler(tid=trace_id()):
        return tid

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest())) is None
    token = fake_host.set({"traceparent": ""})
    try:
        assert run(wrapped(FakeRequest())) is None
    finally:
        fake_host.reset(token)


def test_depends_work_without_host_module(no_host):
    """引擎未注入 pyrox_host 时上下文为空字典，不依赖上下文的依赖照常工作。"""
    async def handler(ip=client_ip(), tid=trace_id()):
        return (ip, tid)

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest(client_ip="10.0.0.1"))) == ("10.0.0.1", None)


def test_depends_receives_req_and_context(engine_context):
    """自定义提取函数收到 (req, context)，context 是引擎写入的字典。"""
    seen = {}

    def extractor(req, context):
        seen["path"] = req.path
        seen["context"] = context
        return context["traceparent"]

    async def handler(tp=depends(extractor)):
        return tp

    wrapped = compile_handler(handler)
    assert run(wrapped(FakeRequest())) == TRACEPARENT
    assert seen["path"] == "/tenants/42/quota"
    assert seen["context"]["traceparent"] == TRACEPARENT
    assert set(seen["context"]) <= {"traceparent", "__pyrox_dep_cache__"}  # 缓存是框架内部状态


def test_depends_supports_async_extractor(engine_context):
    async def extractor(req, context):
        await asyncio.sleep(0)
        return "async:" + context["traceparent"][:2]

    async def handler(v=depends(extractor)):
        return v

    assert run(compile_handler(handler)(FakeRequest())) == "async:00"


def test_auth_subject_missing_raises_runtime_error(engine_context):
    """过滤器尚未实现：上下文中没有 auth_subject 时抛出 RuntimeError。"""
    async def handler(subject=auth_subject()):
        return subject

    wrapped = compile_handler(handler)
    with pytest.raises(RuntimeError, match="jwt_auth"):
        run(wrapped(FakeRequest()))


def test_auth_subject_present_returns_value(fake_host):
    async def handler(subject=auth_subject()):
        return subject

    token = fake_host.set({"traceparent": "", "auth_subject": "user-123"})
    try:
        assert run(compile_handler(handler)(FakeRequest())) == "user-123"
    finally:
        fake_host.reset(token)


# ---------------------------------------------------------------------------
# 混合绑定
# ---------------------------------------------------------------------------


def test_mixed_handler_binds_everything(engine_context):
    """路径参数、查询参数、Pydantic body、依赖与 Request 一起声明时全部正确绑定。"""

    async def handler(
        req: Request,
        tenant_id: int,
        body: QuotaBody,
        page: int = 2,
        dry_run: bool = False,
        ip=client_ip(),
        tenant_header=header("X-Tenant"),
        tid=trace_id(),
    ):
        return {
            "req_is_request": req is not None and req.path == "/tenants/42/quota",
            "tenant_id": tenant_id,
            "body": (body.limit, body.unit),
            "page": page,
            "dry_run": dry_run,
            "ip": ip,
            "tenant_header": tenant_header,
            "tid": tid,
        }

    wrapped = compile_handler(handler)
    assert first_param_name(wrapped) == "req"
    req = FakeRequest(
        path_params={"tenant_id": "42"},
        query={"page": "7", "dry_run": "on"},
        headers={"X-Tenant": "acme"},
        body={"limit": 100, "unit": "requests"},
        client_ip="192.0.2.1",
    )
    assert run(wrapped(req)) == {
        "req_is_request": True,
        "tenant_id": 42,
        "body": (100, "requests"),
        "page": 7,
        "dry_run": True,
        "ip": "192.0.2.1",
        "tenant_header": "acme",
        "tid": TRACE_ID,
    }


def test_request_can_be_declared_in_any_position():
    """Request 不必是第一个参数；包装函数仍把它放在自己的第一个位置。"""
    async def handler(tenant_id: int, request: Request, page: int = 1):
        return (tenant_id, request.path, page)

    wrapped = compile_handler(handler)
    assert first_param_name(wrapped) == "req"
    req = FakeRequest(path_params={"tenant_id": "1"})
    assert run(wrapped(req)) == (1, "/tenants/42/quota", 1)


def test_request_by_name_without_annotation():
    """参数名为 req 时即使没有注解也按 Request 处理。"""
    async def handler(req, page: int = 1):
        return (req.path, page)

    wrapped = compile_handler(handler)
    assert first_param_name(wrapped) == "req"
    assert run(wrapped(FakeRequest())) == ("/tenants/42/quota", 1)


def test_keyword_only_parameters_are_bound():
    """仅关键字参数同样参与绑定，调用原函数时按关键字传入。"""
    async def handler(tenant_id: int, *, page: int = 1, body: QuotaBody):
        return (tenant_id, page, body.limit)

    wrapped = compile_handler(handler)
    req = FakeRequest(path_params={"tenant_id": "3"}, query={"page": "9"}, body={"limit": 5})
    assert run(wrapped(req)) == (3, 9, 5)


def test_no_runtime_reflection_in_wrapper():
    """运行期不使用反射：提取步骤是加载期生成的闭包，包装函数体只做循环与调用。"""
    async def handler(tenant_id: int, body: QuotaBody, page: int = 1):
        return tenant_id

    wrapped = compile_handler(handler)
    names = ("inspect", "get_type_hints", "signature", "eval")
    source = inspect.getsource(wrapped)
    assert not any(n in source for n in names)
    steps = wrapped.__pyrox_steps__
    assert [n for n, _ in steps] == ["tenant_id", "body", "page"]
    assert all(callable(extract) for _, extract in steps)


# ---------------------------------------------------------------------------
# error_response
# ---------------------------------------------------------------------------


def test_error_response_validation_error_is_422():
    async def handler(body: QuotaBody):
        return body

    wrapped = compile_handler(handler)
    with pytest.raises(ValidationError) as exc_info:
        run(wrapped(FakeRequest(body={})))

    response = error_response(exc_info.value)
    status, headers, payload = response.to_http()
    assert status == 422
    assert headers["Content-Type"].startswith("application/json")
    data = json.loads(payload)
    assert data["error"] == "validation_error"
    # JSON 往返后 Pydantic 的 loc 元组变成列表。
    assert any(tuple(e["loc"]) == ("limit",) for e in data["detail"])


def test_error_response_invalid_parameter_is_400():
    async def handler(page: int):
        return page

    wrapped = compile_handler(handler)
    with pytest.raises(InvalidParameter) as exc_info:
        run(wrapped(FakeRequest(query={"page": "x"})))

    response = error_response(exc_info.value)
    assert response.status_code == 400
    assert response.json_body == {
        "error": "invalid_parameter",
        "detail": "parameter 'page' is not a valid int: 'x'",
    }


def test_error_response_missing_parameter_is_400():
    async def handler(page: int):
        return page

    wrapped = compile_handler(handler)
    with pytest.raises(MissingParameter) as exc_info:
        run(wrapped(FakeRequest(query={})))

    response = error_response(exc_info.value)
    assert response.status_code == 400
    assert response.json_body == {"error": "missing_parameter", "detail": "missing required parameter: 'page'"}


def test_error_response_reraises_unrelated_exception():
    with pytest.raises(ValueError):
        error_response(ValueError("boom"))


def test_wrapper_does_not_catch_parameter_errors():
    """包装函数不自己捕获异常，参数错误原样抛出，由上层统一转换。"""
    async def handler(page: int):
        return page

    wrapped = compile_handler(handler)
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(query={})))


# ---------------------------------------------------------------------------
# 加载期错误
# ---------------------------------------------------------------------------


def test_two_request_parameters_rejected():
    async def handler(a: Request, b: Request):
        return a, b

    with pytest.raises(SignatureError, match="more than one Request"):
        compile_handler(handler)


def test_two_request_parameters_by_name_rejected():
    async def handler(req, other: Request):
        return req, other

    with pytest.raises(SignatureError, match="more than one Request"):
        compile_handler(handler)


def test_two_body_parameters_rejected():
    async def handler(a: QuotaBody, b: OtherBody):
        return a, b

    with pytest.raises(SignatureError, match="more than one request body"):
        compile_handler(handler)


def test_uninferrable_parameter_rejected():
    """没有注解也没有默认值的参数无法推断来源。"""
    async def handler(tenant_id):
        return tenant_id

    with pytest.raises(SignatureError, match="cannot infer.*tenant_id"):
        compile_handler(handler)


def test_unsupported_annotation_rejected():
    async def handler(req, extra: dict):  # dict 只在第一个参数上表示兼容写法，其他位置不支持
        return extra

    with pytest.raises(SignatureError, match="unsupported annotation"):
        compile_handler(handler)


def test_dict_annotated_first_parameter_is_legacy_style():
    """第一个参数注解为 dict 的兼容写法不做绑定，原函数原样交给引擎。"""
    async def legacy(ctx: dict):
        return ctx

    assert compile_handler(legacy) is legacy


def test_var_args_rejected():
    async def handler(req, *args, **kwargs):
        return req

    with pytest.raises(SignatureError, match=r"\*args or \*\*kwargs"):
        compile_handler(handler)


def test_non_callable_rejected():
    with pytest.raises(SignatureError, match="not callable"):
        compile_handler("not-a-function")


def test_signature_error_is_type_error():
    """SignatureError 是 TypeError 的子类，便于按"配置错误"归类。"""
    assert issubclass(SignatureError, TypeError)


def test_string_annotations_are_resolved():
    """使用 from __future__ import annotations 的模块中注解是字符串，仍能正确识别。"""
    namespace: dict[str, object] = {"Request": Request, "QuotaBody": QuotaBody}
    exec(
        "async def handler(req: Request, tenant_id: int, body: QuotaBody, page: int = 1):\n"
        "    return (req, tenant_id, body, page)\n",
        namespace,
    )
    handler = namespace["handler"]
    assert all(isinstance(a, str) for a in handler.__annotations__.values())

    wrapped = compile_handler(handler)
    req = FakeRequest(path_params={"tenant_id": "8"}, body={"limit": 1})
    result = run(wrapped(req))
    assert isinstance(result[0], FakeRequest)
    assert result[1] == 8 and isinstance(result[2], QuotaBody) and result[3] == 1


def test_annotation_named_request_from_other_module_is_treated_as_request():
    """注解的名称为 Request 时也按 Request 处理，即便它不是 pyrox.signature.Request。

    参数名不叫 req，所以仍需要包装：引擎把 Request 交给包装函数的第一个位置参数，
    再由包装函数按参数名传给原函数。
    """
    namespace: dict[str, object] = {"Request": type("Request", (), {})}
    exec("async def handler(r: Request):\n    return r\n", namespace)
    handler = namespace["handler"]

    wrapped = compile_handler(handler)
    assert wrapped is not handler
    assert first_param_name(wrapped) == "req"
    req = FakeRequest()
    assert run(wrapped(req)) is req


def test_unresolved_string_annotation_named_request_is_treated_as_request():
    """字符串注解 "Request" 即使在加载期无法解析（全局命名空间里没有 Request），
    也按 Request 处理，而不是报 "unsupported annotation"。"""
    namespace: dict[str, object] = {}
    exec("async def handler(r: 'Request', page: int = 1):\n    return (r, page)\n", namespace)
    handler = namespace["handler"]

    wrapped = compile_handler(handler)
    assert first_param_name(wrapped) == "req"
    req = FakeRequest(query={"page": "3"})
    result = run(wrapped(req))
    assert result[0] is req and result[1] == 3


def test_contextvar_context_is_read_per_call(fake_host):
    """每次调用读取当时的上下文：不同请求之间互不干扰。"""
    async def handler(tp=depends(lambda req, ctx: ctx.get("traceparent"))):
        return tp

    wrapped = compile_handler(handler)
    token = fake_host.set({"traceparent": "a"})
    try:
        assert run(wrapped(FakeRequest())) == "a"
    finally:
        fake_host.reset(token)
    # reset 之后回到 ContextVar 的默认值 {}，此时没有 traceparent。
    assert run(wrapped(FakeRequest())) is None


def test_contextvar_isolated_between_concurrent_requests(fake_host):
    """并发请求各自读到自己的上下文（contextvars 随 Task 独立）。"""

    async def extractor(req, context):
        await asyncio.sleep(0.01)
        return context["traceparent"]

    async def handler(tp=depends(extractor)):
        return tp

    wrapped = compile_handler(handler)

    async def one(value):
        token = fake_host.set({"traceparent": value})
        try:
            return await wrapped(FakeRequest())
        finally:
            fake_host.reset(token)

    async def main():
        return await asyncio.gather(one("x"), one("y"), one("z"))

    assert run(main()) == ["x", "y", "z"]


def test_ctx_style_handler_is_left_untouched():
    """以业务参数开头的 handler 必须走绑定，与兼容写法区分开。"""
    from pyrox.signature import compile_handler


    async def typed_ctx(ctx: dict, page: int = 1):  # 多余的参数在兼容写法下也不绑定
        return ctx

    assert compile_handler(typed_ctx) is typed_ctx

    async def business_first(tenant_id: int):  # 以业务参数开头的 handler 必须走绑定
        return tenant_id

    assert compile_handler(business_first) is not business_first




def _extract_who(req, context):
    """模块级依赖函数：Annotated 中的引用必须对模块可见，才能被 get_type_hints 求值。"""
    return {"id": context["who"]}


def test_annotated_dependency_is_recognized():
    """``user: Annotated[User, depends(fn)]``：依赖在 Annotated 的 metadata 中，类型检查器能识别 user 的类型。"""
    from pyrox import depends

    async def handler(user: Annotated[dict, depends(_extract_who)]):
        return user

    # 能编译通过即说明识别了 Annotated 中的依赖；未识别时会因 dict 注解无法归类而抛错。
    compile_handler(handler)
# 参数标记：与 FastAPI 同名同形。
# handler 定义在模块级：``from __future__ import annotations`` 下局部函数的注解是字符串，
# 加载期无法解析局部名字，这也是业务 handler 必须定义在模块顶层的原因。
from typing import Annotated as _Annotated  # noqa: E402

from pyrox.http import Body as _Body  # noqa: E402
from pyrox.http import Body as _Body2  # noqa: E402
from pyrox.http import Cookie as _Cookie  # noqa: E402
from pyrox.http import Header as _Header  # noqa: E402
from pyrox.http import Path as _Path  # noqa: E402
from pyrox.http import Query as _Query  # noqa: E402


async def _q_handler(page: _Annotated[int, _Query(ge=1, le=100)] = 1) -> dict:
    return {"page": page}


async def _p_handler(id: _Annotated[int, _Path(ge=1)]) -> dict:
    return {"id": id}


async def _hc_handler(
    token: _Annotated[str | None, _Header(alias="X-Token")] = None,
    session: _Annotated[str | None, _Cookie()] = None,
) -> dict:
    return {"token": token, "session": session}


async def _b_handler(name: _Annotated[str, _Body()], count: _Annotated[int, _Body()] = 1) -> dict:
    return {"name": name, "count": count}


def test_query_marker_applies_constraint():
    """Annotated[int, Query(ge=1, le=100)]：来源是查询字符串，约束在加载期编译。"""
    from pyrox._signature import InvalidParameter, compile_handler

    wrapped = compile_handler(_q_handler)
    assert run(wrapped(FakeRequest(query={"page": "50"}))) == {"page": 50}
    assert run(wrapped(FakeRequest())) == {"page": 1}  # 默认值
    with pytest.raises(InvalidParameter):
        run(wrapped(FakeRequest(query={"page": "0"})))  # ge=1


def test_path_marker_only_reads_path():
    """Path 标记不从查询字符串取值：同名查询参数被忽略。"""
    from pyrox._signature import MissingParameter, compile_handler

    wrapped = compile_handler(_p_handler)
    assert run(wrapped(FakeRequest(path_params={"id": "7"}, query={"id": "99"}))) == {"id": 7}
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(query={"id": "99"})))


def test_header_marker_alias_and_cookie_marker():
    """Header(alias=...) 指定请求头名，名称大小写不敏感；Cookie() 按参数名取。"""
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_hc_handler)
    req = FakeRequest(headers={"x-token": "abc"}, cookies={"session": "s1"})
    assert run(wrapped(req)) == {"token": "abc", "session": "s1"}
    assert run(wrapped(FakeRequest())) == {"token": None, "session": None}


def test_body_marker_reads_json_fields():
    """Body() 按 JSON 请求体中的字段名取值；多个 Body 参数共享一次读取。"""
    from pyrox._signature import MissingParameter, compile_handler

    wrapped = compile_handler(_b_handler)
    assert run(wrapped(FakeRequest(body={"name": "x", "count": 3}))) == {"name": "x", "count": 3}
    assert run(wrapped(FakeRequest(body={"name": "x"}))) == {"name": "x", "count": 1}
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(body={})))


def test_depends_and_http_exception_aliases():
    """Depends 与 HTTPException 与 FastAPI 同名；旧名保留为别名。"""
    from pyrox import http

    assert http.Depends is http.depends
    assert http.HTTPException is http.HTTPError
    assert issubclass(http.HTTPException, Exception)



# ---------------------------------------------------------------------------
# Response 注入、Form、File
# ---------------------------------------------------------------------------

from pyrox.http import File as _File  # noqa: E402
from pyrox.http import Form as _Form  # noqa: E402
from pyrox.http import Response as _Response  # noqa: E402


async def _res_handler(res: _Response, name: str = "x") -> dict:
    res.headers["X-Trace"] = "t1"
    res.status_code = 201
    return {"name": name}


async def _form_handler(title: _Annotated[str, _Form()], tag: _Annotated[str, _Form()] = "none") -> dict:
    return {"title": title, "tag": tag}


async def _upload_handler(avatar: _Annotated[object, _File()], note: _Annotated[str, _Form()]) -> dict:
    return {"filename": avatar.filename, "size": avatar.size, "note": note}


class _FakeUpload:
    filename = "a.png"
    content_type = "image/png"
    size = 3

    def read(self):
        return b"abc"


def test_response_injection_merges_headers_and_status():
    """handler 声明 res: Response 时注入空对象；返回字典时合并 headers 与 status_code。"""
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_res_handler)
    result = run(wrapped(FakeRequest()))
    assert result.to_http() == (201, {"X-Trace": "t1", "Content-Type": "application/json; charset=utf-8"}, b'{"name": "x"}')


def test_form_marker_reads_urlencoded():
    """Form() 从 application/x-www-form-urlencoded 取值。"""
    from pyrox._signature import compile_handler

    body = FakeBody(b"title=hi")

    async def _form():
        return {"title": "hi"}

    body.form = _form  # type: ignore[method-assign]
    wrapped = compile_handler(_form_handler)
    req = FakeRequest(body=body)
    req.content_type = "application/x-www-form-urlencoded"
    assert run(wrapped(req)) == {"title": "hi", "tag": "none"}


def test_file_and_form_share_multipart_parse():
    """File() 与 Form() 共享一次 multipart 解析：文件部分进 files，文本部分进 fields。"""
    from pyrox._signature import compile_handler

    body = FakeBody(b"")
    body.is_multipart = True  # type: ignore[attr-defined]
    body.fields = {"note": "hello"}  # type: ignore[attr-defined]
    body.files = {"avatar": _FakeUpload()}  # type: ignore[attr-defined]
    wrapped = compile_handler(_upload_handler)
    req = FakeRequest(body=body)
    req.content_type = "multipart/form-data; boundary=x"
    assert run(wrapped(req)) == {"filename": "a.png", "size": 3, "note": "hello"}


# ---------------------------------------------------------------------------
# 依赖注入系统：嵌套、参数标记、缓存、yield 清理
# ---------------------------------------------------------------------------

from typing import Annotated as _Annotated2  # noqa: E402

from pyrox._depends import Depends as _Depends  # noqa: E402
from pyrox.http import Header as _Header2  # noqa: E402
from pyrox.http import Query as _Query2  # noqa: E402
from pyrox.http import Request as _Request2  # noqa: E402

_calls: list[str] = []


async def _get_token(token: _Annotated2[str | None, _Header2(alias="X-Token")] = None) -> str | None:
    """依赖使用参数标记：与 handler 同一套规则。"""
    _calls.append("get_token")
    return token


async def _get_user(token: _Annotated2[str | None, _Depends(_get_token)] = None, page: _Annotated2[int, _Query2(ge=1)] = 1) -> dict:
    """嵌套依赖：依赖声明自己的依赖，也用参数标记。"""
    _calls.append("get_user")
    return {"token": token, "page": page}


async def _nested_handler(user: _Annotated2[dict, _Depends(_get_user)], again: _Annotated2[dict, _Depends(_get_user)]) -> dict:
    return {"user": user, "same": user is again}


def test_nested_dependency_with_param_markers():
    """依赖可以声明自己的依赖并使用参数标记；同一依赖在同一请求中只执行一次，结果共享。"""
    from pyrox._signature import compile_handler

    _calls.clear()
    wrapped = compile_handler(_nested_handler)
    req = FakeRequest(headers={"x-token": "t1"}, query={"page": "3"})
    result = run(wrapped(req))
    assert result == {"user": {"token": "t1", "page": 3}, "same": True}
    assert _calls == ["get_token", "get_user"]  # 第二次引用走缓存


_counter = {"n": 0}


async def _uncached() -> int:
    _counter["n"] += 1
    return _counter["n"]


async def _uncached_handler(a: _Annotated2[int, _Depends(_uncached, use_cache=False)], b: _Annotated2[int, _Depends(_uncached, use_cache=False)]) -> dict:
    return {"a": a, "b": b}


def test_use_cache_false_reruns_dependency():
    """use_cache=False 时每次引用都重新执行。"""
    from pyrox._signature import compile_handler

    _counter["n"] = 0
    assert run(compile_handler(_uncached_handler)(FakeRequest())) == {"a": 1, "b": 2}


_events: list[str] = []


async def _get_db() -> AsyncIterator[dict]:
    """yield 依赖：yield 之前在请求开始时执行，之后的清理在响应前执行。"""
    _events.append("open")
    try:
        yield {"conn": "db"}
    finally:
        _events.append("close")


async def _db_handler(db: _Annotated2[dict, _Depends(_get_db)]) -> dict:
    _events.append("handle")
    return {"db": db["conn"]}


def test_yield_dependency_cleans_up():
    """生成器依赖在 handler 返回后执行清理，即使 handler 抛异常。"""
    from pyrox._signature import compile_handler

    _events.clear()
    assert run(compile_handler(_db_handler)(FakeRequest())) == {"db": "db"}
    assert _events == ["open", "handle", "close"]

    _events.clear()

    async def failing(db: _Annotated2[dict, _Depends(_get_db)]) -> dict:
        _events.append("fail")
        raise RuntimeError("boom")

    with pytest.raises(RuntimeError):
        run(compile_handler(failing)(FakeRequest()))
    assert _events == ["open", "fail", "close"]  # 异常时也清理


async def _ctx_dependency(req: _Request2, context: dict) -> dict:
    """依赖仍可用 (req, context) 旧签名：req 注入，context 注入。"""
    context.setdefault("state", {})["from_dep"] = True
    return {"path": req.path}


async def _ctx_handler(x: _Annotated2[dict, _Depends(_ctx_dependency)], state: _Annotated2[Any, _Depends(_state_dep)]) -> dict:
    return {"x": x, "state": state}


async def _state_dep(context: dict[str, Any]) -> dict:
    return context.get("state", {})


def test_dependency_can_inject_request_and_context():
    """依赖的 req: Request 与 context: dict 参数按旧约定注入，ctx["state"] 在依赖与 handler 间共享。"""
    from pyrox._signature import compile_handler

    result = run(compile_handler(_ctx_handler)(FakeRequest()))
    assert result == {"x": {"path": "/tenants/42/quota"}, "state": {"from_dep": True}}


# ---------------------------------------------------------------------------
# 多值查询参数：list[T]
# ---------------------------------------------------------------------------

from pyrox.http import Query as _QueryMarker  # noqa: E402

Query = _QueryMarker  # noqa: E402 - 本节测试用短名

async def _tags_handler(tags: Annotated[list[str], Query()] = []) -> dict:
    return {"tags": tags}


async def _ids_handler(ids: Annotated[list[int], Query()]) -> dict:
    return {"ids": ids}


async def _opt_handler(tags: Annotated[list[str] | None, Query()] = None) -> dict:
    return {"tags": tags}


async def _bounded_handler(tags: Annotated[list[str], Query(min_length=2)]) -> dict:
    return {"tags": tags}


async def _aliased_handler(tags: Annotated[list[str], Query(alias="t")]) -> dict:
    return {"tags": tags}


async def _default_marker_handler(tags: list[str] = Query()) -> dict:  # noqa: B008 - 与 FastAPI 同形的写法
    return {"tags": tags}


def test_list_query_param_collects_all_values():
    """``?tags=a&tags=b`` -> ["a", "b"]：注解为 list[T] 且来源是 query 时从 req.query_list 取全部同名值。"""
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_tags_handler)
    assert run(wrapped(FakeRequest(query_list={"tags": ["a", "b"]}))) == {"tags": ["a", "b"]}
    assert run(wrapped(FakeRequest(query_list={"tags": ["only"]}))) == {"tags": ["only"]}


def test_list_query_param_uses_default_when_absent():
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_tags_handler)
    assert run(wrapped(FakeRequest(query_list={}))) == {"tags": []}


def test_list_query_param_converts_element_types():
    """list[int]：每个元素由标记上的 Pydantic 校验器转换，"1" -> 1。"""
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_ids_handler)
    result = run(wrapped(FakeRequest(query_list={"ids": ["1", "2", "3"]})))
    assert result == {"ids": [1, 2, 3]}
    assert all(isinstance(i, int) for i in result["ids"])


def test_list_query_param_invalid_element_raises_constraint_violation():
    from pyrox._signature import ConstraintViolation, compile_handler

    wrapped = compile_handler(_ids_handler)
    with pytest.raises(ConstraintViolation):
        run(wrapped(FakeRequest(query_list={"ids": ["1", "x"]})))
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(query_list={})))  # 没有默认值：缺失即报错


def test_list_query_param_optional_is_none_when_absent():
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_opt_handler)
    assert run(wrapped(FakeRequest(query_list={}))) == {"tags": None}
    assert run(wrapped(FakeRequest(query_list={"tags": ["a"]}))) == {"tags": ["a"]}


def test_list_query_param_min_length_counts_elements():
    """Query(min_length=N) 对 list 是元素个数。"""
    from pyrox._signature import ConstraintViolation, compile_handler

    wrapped = compile_handler(_bounded_handler)
    assert run(wrapped(FakeRequest(query_list={"tags": ["a", "b"]}))) == {"tags": ["a", "b"]}
    with pytest.raises(ConstraintViolation):
        run(wrapped(FakeRequest(query_list={"tags": ["a"]})))


def test_list_query_param_respects_alias():
    from pyrox._signature import compile_handler

    wrapped = compile_handler(_aliased_handler)
    assert run(wrapped(FakeRequest(query_list={"t": ["x", "y"]}))) == {"tags": ["x", "y"]}


def test_list_query_param_with_marker_as_default():
    """``tags: list[str] = Query()``：标记作为默认值时同样按多值取，且参数为必填。"""
    from pyrox._signature import MissingParameter, compile_handler

    wrapped = compile_handler(_default_marker_handler)
    assert run(wrapped(FakeRequest(query_list={"tags": ["a", "b"]}))) == {"tags": ["a", "b"]}
    with pytest.raises(MissingParameter):
        run(wrapped(FakeRequest(query_list={})))
    assert "tags" in [n for n, _ in wrapped.__pyrox_steps__]


def test_scalar_query_param_ignores_repeated_values():
    """标量参数仍从 req.query 取单值，不受 query_list 影响。"""

    async def handler(tag: Annotated[str, Query()] = "x"):
        return tag

    wrapped = compile_handler(handler)
    req = FakeRequest(query={"tag": "first"}, query_list={"tag": ["first", "second"]})
    assert run(wrapped(req)) == "first"


# ---------------------------------------------------------------------------
# Request.url / base_url（存根声明的属性；运行期由 Rust 引擎提供）
# ---------------------------------------------------------------------------


def test_request_stub_declares_url_and_base_url():
    """Request 存根声明 url / base_url / query_list，供 IDE 与类型检查器识别。

    属性声明在 ``if TYPE_CHECKING:`` 块内，运行期不存在；这里检查源码，保证引擎提供的属性与存根一致。
    """
    source = inspect.getsource(Request)
    for attr in ("url: str", "base_url: str", "query_list: dict[str, list[str]]"):
        assert attr in source, attr
    assert not hasattr(Request, "url")  # 运行期实例由 Rust 引擎提供


def test_handler_can_read_url_and_base_url_from_request():
    """handler 通过 Request 对象读 url 与 base_url；值由引擎提供，这里用 FakeRequest 模拟。"""

    async def handler(req: Request):
        return {"url": req.url, "base_url": req.base_url}

    wrapped = compile_handler(handler)
    req = FakeRequest(query={"a": "1"}, query_list={"a": ["1"]})
    assert run(wrapped(req)) == {"url": "http://gateway.example/tenants/42/quota?a=1", "base_url": "http://gateway.example/"}
    # 没有 Host 头时与 Starlette 一致：退回 localhost。
    assert run(wrapped(FakeRequest(host=None)))["url"] == "http://localhost/tenants/42/quota"
    assert run(wrapped(FakeRequest(host=None)))["base_url"] == "http://localhost/"


def test_response_injection_coexists_with_body():
    """res: Response 与请求体（Body() 字段或 Pydantic 模型）共存：Response 不是请求体。"""
    from pyrox._signature import compile_handler

    async def with_field(res: _Response, name: _Annotated2[str, _Body2()]) -> dict:
        res.headers["X-A"] = "1"
        return {"name": name}

    async def with_model(res: _Response, m: QuotaBody) -> dict:
        return {"limit": m.limit}

    r1 = run(compile_handler(with_field)(FakeRequest(body=FakeBody({"name": "a"}))))
    assert r1.to_http()[1]["X-A"] == "1"
    assert run(compile_handler(with_model)(FakeRequest(body=FakeBody({"limit": 5})))) == {"limit": 5}


# ---------------------------------------------------------------------------
# BackgroundTasks：响应发出后执行
# ---------------------------------------------------------------------------

from pyrox._signature import BackgroundTasks as _BackgroundTasks  # noqa: E402

_bg_log: list[str] = []


async def _bg_ok(x: int, *, tag: str = "") -> None:
    _bg_log.append(f"ok:{x}:{tag}")


def _bg_sync(x: str) -> None:
    _bg_log.append(f"sync:{x}")


async def _bg_fail() -> None:
    raise RuntimeError("boom")


async def _bg_handler(tasks: _BackgroundTasks, n: _Annotated2[int, _Query2(ge=0)]) -> dict:
    tasks.add_task(_bg_ok, n, tag="a")
    tasks.add_task(_bg_ok, n)              # 同一参数可以多次登记
    tasks.add_task(_bg_sync, "s")
    tasks.add_task(_bg_fail)               # 异常被记录，不影响其他任务
    return {"n": n}


def test_background_tasks_run_after_response():
    """任务在 handler 返回后提交到事件循环；同步与 async 任务都执行；异常不影响其他任务。"""
    import asyncio

    from pyrox._signature import compile_handler

    _bg_log.clear()
    wrapped = compile_handler(_bg_handler)
    result = asyncio.run(_run_and_drain(wrapped, FakeRequest(query={"n": "7"})))
    assert result == {"n": 7}  # 响应不受任务影响
    assert sorted(_bg_log) == ["ok:7:", "ok:7:a", "sync:s"]


async def _run_and_drain(wrapped, req):
    """handler 返回后，让事件循环把已提交的后台任务跑完。"""
    result = await wrapped(req)
    await asyncio.sleep(0.01)
    return result


async def _bg_failing_handler(tasks: _BackgroundTasks) -> dict:
    tasks.add_task(_bg_ok, 0)
    raise RuntimeError("handler failed")


def test_background_tasks_not_run_when_handler_raises():
    """handler 抛异常时不会执行后台任务。"""
    import asyncio

    from pyrox._signature import compile_handler

    _bg_log.clear()
    with pytest.raises(RuntimeError):
        asyncio.run(compile_handler(_bg_failing_handler)(FakeRequest()))
    assert _bg_log == []  # handler 没有返回，任务从未提交


def test_background_task_rejects_non_callable():
    with pytest.raises(TypeError):
        _BackgroundTasks().add_task(42)
