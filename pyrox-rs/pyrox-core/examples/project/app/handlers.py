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
from pyrox import Request, Response, JSONResponse, get, state
import logging

log = logging.getLogger(__name__)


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


# ---------------------------------------------------------------------------
# 参数获取的三种方式。按接口的形态选择：
#   签名绑定   —— GET / DELETE 等参数简单的接口，或只关心少数几个参数的接口
#   Request   —— 对请求的多个部分都关心的接口（头、体、查询、客户端地址）
#   ctx: dict —— 以表单为主的接口，场景较少见
# ---------------------------------------------------------------------------


async def params_by_signature(tenant_id: int, page: int = 1, dry_run: bool = False) -> dict:
    """签名绑定：路径参数与查询参数按名字、类型自动绑定。类型不符时返回 400。

    适合参数简单的接口：声明即文档，IDE 能补全，类型检查能覆盖。
    """
    return {"tenant_id": tenant_id, "page": page, "dry_run": dry_run, "style": "signature"}


async def params_by_request(req: Request) -> dict:
    """Request 对象：手动读取请求的各部分。适合需要同时关心头、体、查询参数的场景。"""
    body = await req.body.json() if req.content_type and "json" in req.content_type else {}
    return {
        "tenant_id": int(req.path_params["tenant_id"]),
        "page": int(req.query.get("page", "1")),
        "token": req.headers.get("authorization"),
        "client_ip": req.client_ip,
        "body": body,
        "style": "request",
    }


async def params_by_form(ctx: dict) -> Response:
    """ctx: dict：以表单为主的接口，直接取解析后的表单字典。场景较少见。

    需要 JSON 或文件上传时，用 Request 的 ``await req.body.form()`` 更清晰。
    """
    form = ctx.get("form") or {}
    return JSONResponse({"name": form.get("name", ""), "qty": int(form.get("qty", "0")), "style": "ctx"})


class TokenFilter:
    """过滤器示例：access 阶段校验请求头，不通过则短路返回 401。

    过滤器按阶段命名方法：rewrite / access / balancer / header_filter / body_filter / log。
    这里用 access（进 handler 之前）和 log（响应之后）。ctx 是同一请求内各阶段共享的字典。
    """

    priority = 100

    async def access(self, ctx):
        if ctx["headers"].get("x-token") != "secret":
            return JSONResponse({"error": "缺少 token"}, status_code=401)
        ctx["state"]["user"] = {"id": 7, "name": "token-owner"}  # 写入状态，handler 可读

    async def log(self, ctx):
        log.info("filter log: %s %s", ctx["path"], ctx["status"])


# 装饰器 + 过滤器：最常见的组合。装饰后的函数仍是普通 async 函数，可以直接调用。
@get("/api/protected", filters=[TokenFilter()])
async def protected(page: int = 1, user = state("user")) -> dict:
    """过滤器写入的状态通过 state("user") 取到，是同一个对象。"""
    return {"page": page, "user": user, "message": "token 校验通过"}


@get("/api/decorated/{name}")
async def decorated(name: str) -> dict:
    """装饰器声明的路由：路径参数按签名绑定。"""
    return {"hello": name, "style": "decorator"}
