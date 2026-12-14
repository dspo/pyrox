"""示例工程的业务 handler。约定：接收 ctx 字典，返回字典作为 JSON 响应。"""
import asyncio

from pyrox_host import get_state as pyrox_state

VERSION = 1


async def hello(ctx: dict) -> dict:
    return {"kind": "local", "version": VERSION, "path": ctx["path"]}


async def slow(ctx: dict) -> dict:
    """模拟耗时较长的请求，返回开始执行时的版本号。"""
    started = VERSION
    await asyncio.sleep(0.5)
    return {"started_with_version": started, "finished_with_version": VERSION}


async def put_state(ctx: dict) -> dict:
    """向 persistent_state 存入对象。路径形如 /api/state/put/<key>。"""
    key = ctx["path"].rsplit("/", 1)[-1]
    pyrox_state()[key] = {"saved_by_version": VERSION}
    return {"stored": key, "by_version": VERSION}


async def read_state(ctx: dict) -> dict:
    """读取 persistent_state 中的对象。路径形如 /api/state/get/<key>。"""
    key = ctx["path"].rsplit("/", 1)[-1]
    value = pyrox_state().get(key)
    return {"key": key, "value": value, "read_by_version": VERSION}


# ---- 阶段 4 验证：从 contextvars 读取引擎注入的请求上下文 ----
from pyrox_host import REQUEST_CONTEXT


async def read_ctx_var(ctx: dict) -> dict:
    """返回引擎为本次请求注入到 contextvars 中的值。路径形如 /api/ctxvar/<id>。"""
    await asyncio.sleep(0.05)
    expected = ctx["path"].rsplit("/", 1)[-1]
    return {"expected": expected, "seen": REQUEST_CONTEXT.get().get("request_id")}


# ---- 阶段 4 验证：Python 侧的 span 挂在同一条 trace 下 ----
from pyrox import span, current_trace_id, current_span_id


async def traced(ctx: dict) -> dict:
    """在 handler 中创建 span，返回 await 前后读到的 span id，用于判断当前 span 是否保持。"""
    from pyrox import span, current_trace_id, current_span_id
    before = current_span_id()
    with span("handlers.traced", handler="traced") as sp:
        own = format(sp.get_span_context().span_id, "016x")
        at_enter = current_span_id()
        await asyncio.sleep(0.01)
        after_await = current_span_id()
    after_exit = current_span_id()
    return {
        "trace_id": current_trace_id(),
        "before": before, "own": own, "at_enter": at_enter,
        "after_await": after_await, "after_exit": after_exit,
    }


# ---- 框架能力验证：请求体与自定义响应 ----
from pyrox import Response, JSONResponse


async def echo_form(ctx: dict) -> dict:
    """回显表单体，模拟美团回调的接收方式。"""
    return {"form": ctx.get("form"), "query": ctx.get("query")}


async def echo_json(ctx: dict) -> dict:
    return {"json": ctx.get("json")}


async def custom_response(ctx: dict) -> Response:
    """返回自定义状态码、响应头与 JSON 体。"""
    return Response(status_code=202, headers={"X-App": "xmj-mt"}, json_body={"result_code": 1})


async def not_found(ctx: dict) -> Response:
    return JSONResponse({"error": "no such goods"}, status_code=404)


# ---- Request 代理对象验证 ----
async def show_request(req) -> dict:
    """以 Request 对象的形式访问请求数据。"""
    return {
        "method": req.method,
        "path": req.path,
        "query_page": req.query.get("page"),
        "query_string": req.query_string,
        "auth_lower": req.headers.get("authorization"),
        "auth_upper": req.headers.get("Authorization"),
        "has_x_tenant": "X-Tenant-Id" in req.headers,
        "host": req.host,
        "content_type": req.content_type,
        "path_params": dict(req.path_params),
    }


async def read_body(req) -> dict:
    """按需读取请求体：JSON 与原始字节。"""
    data = await req.body.json()
    raw = await req.body.bytes()
    return {"json": data, "raw_len": len(raw), "same_json": (await req.body.json()) == data}


# ---- 流式读取与零拷贝视图 ----
async def stream_body(req) -> dict:
    """逐块读取请求体，统计块数与字节数。"""
    chunks = 0
    total = 0
    async for chunk in req.body.stream():
        chunks += 1
        total += len(chunk)
    return {"chunks": chunks, "total": total}


async def view_body(req) -> dict:
    """bytes() 返回 memoryview，可直接用于 numpy。"""
    view = await req.body.bytes()
    out = {"type": type(view).__name__, "len": len(view), "format": view.format}
    try:
        import numpy
        arr = numpy.frombuffer(view, dtype=numpy.uint8)
        out["numpy_shares_memory"] = arr.base is not None and arr.nbytes == len(view)
    except ImportError:
        out["numpy_shares_memory"] = None
    return out


# ---- 按签名声明的参数绑定 ----
from pydantic import BaseModel
from pyrox import Request, auth_subject, client_ip, trace_id, header


class UpdateQuotaReq(BaseModel):
    delta: int


async def ping():
    """无参数：不触发任何解析。"""
    return {"status": "ok"}


async def me(user_id=auth_subject()):
    """只要鉴权主体；过滤器未配置时应得到明确的错误。"""
    return {"uid": user_id}


async def update_quota(
    tenant_id: int,
    body: UpdateQuotaReq,
    dry_run: bool = False,
    operator_ip=client_ip(),
    trace=trace_id(),
    tenant_header=header("X-Tenant", "none"),
    raw_req: Request = None,
):
    """混合使用路径参数、查询参数、Pydantic 请求体、依赖与 Request。"""
    return {
        "tenant_id": tenant_id,
        "delta": body.delta,
        "dry_run": dry_run,
        "operator_ip": operator_ip,
        "trace": trace,
        "tenant_header": tenant_header,
        "client_ip": raw_req.client_ip if raw_req else None,
        "path": raw_req.path if raw_req else None,
    }


class HeaderFilter:
    """示例：access 阶段要求请求头带 x-token，log 阶段记录状态。"""

    async def access(self, ctx):
        if ctx["headers"].get("x-token") != "secret":
            from pyrox import JSONResponse
            return JSONResponse({"error": "缺少 token"}, status_code=401)

    async def log(self, ctx):
        with open("/tmp/filter-log.txt", "a") as f:
            f.write(f"{ctx['path']} {ctx['status']}\n")
