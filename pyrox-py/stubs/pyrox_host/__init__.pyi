"""`pyrox_host` 的类型存根。

引擎在运行时把宿主模块 `pyrox_host` 注入 `sys.modules`（源码在 pyrox-rt 的 host_module.py，
编译期内嵌），它不在任何 site-packages 里。这份存根随 pyrox 的 Python 包安装到顶层，
只提供类型信息，不会被导入；业务代码 `from pyrox_host import get_state` 时 IDE 能识别。

修改 host_module.py 时请同步更新这里。
"""

from contextvars import ContextVar
from typing import Any, Callable, TypeVar

# 引擎为每次调用写入的请求上下文（trace 信息等），handler 可通过它读取。
REQUEST_CONTEXT: ContextVar[dict[str, Any]]

def get_state() -> dict[str, Any]:
    """跨热重载保留的状态。只应存放基础容器、连接池与第三方库实例。"""
    ...

_T = TypeVar("_T")

async def run(fn: Callable[[], _T]) -> _T:
    """在事件循环线程上执行一个同步函数并返回其结果。供引擎提交任务时使用。"""
    ...
