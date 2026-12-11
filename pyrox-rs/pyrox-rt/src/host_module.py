"""引擎注入的宿主模块，不参与热重载。"""

import contextvars

# 引擎为每次调用写入的请求上下文（trace 信息等），handler 可通过它读取。
REQUEST_CONTEXT: contextvars.ContextVar = contextvars.ContextVar("pyrox_request_context", default={})

_persistent: dict = {}


def get_state() -> dict:
    """跨热重载保留的状态。只应存放基础容器、连接池与第三方库实例。"""
    return _persistent


async def run(fn):
    """在事件循环线程上执行一个同步函数并返回其结果。供引擎提交任务时使用。"""
    return fn()
