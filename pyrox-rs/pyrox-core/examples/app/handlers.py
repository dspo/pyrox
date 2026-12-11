"""阶段 1 验证用的 Python handler。约定：接收 ctx 字典，返回字典作为 JSON 响应。"""
import asyncio


async def echo(ctx: dict) -> dict:
    """原样回显请求的元数据。"""
    await asyncio.sleep(0)
    return {"kind": "local", "method": ctx["method"], "path": ctx["path"], "query": ctx["query"], "x_trace": ctx["headers"].get("x-trace")}


async def fail(ctx: dict) -> dict:
    """抛出异常，用于验证错误被映射为 HTTP 响应而不是让进程崩溃。"""
    raise RuntimeError("handler 故意失败")
