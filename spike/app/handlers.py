"""spike 用的 Python handler。"""
import asyncio
import signal
import os
import threading


async def io_bound(name: str) -> dict:
    """模拟一次 I/O 等待：挂起期间释放 GIL。"""
    await asyncio.sleep(0.01)
    return {"kind": "io", "name": name, "pid": os.getpid()}


async def cpu_bound(n: int) -> dict:
    """纯 Python 计算：两个 await 之间持有 GIL。"""
    total = 0
    for i in range(n):
        total += i * i
    return {"kind": "cpu", "n": n, "total": total}


async def who_runs_me() -> dict:
    """报告执行 handler 的线程与事件循环，用来确定事件循环所在线程。"""
    loop = asyncio.get_running_loop()
    return {
        "thread": threading.current_thread().name,
        "loop": type(loop).__name__,
        "loop_thread_is_main": threading.current_thread() is threading.main_thread(),
    }




async def sig_state() -> dict:
    """报告进程当前的信号处理器归属。"""
    return {
        "sigint": repr(signal.getsignal(signal.SIGINT)),
        "sigterm": repr(signal.getsignal(signal.SIGTERM)),
    }


async def slow(seconds: float) -> dict:
    """模拟一个耗时较长的请求，用于验证优雅排空。"""
    await asyncio.sleep(seconds)
    return {"kind": "slow", "slept": seconds}


async def override_sigint() -> dict:
    """模拟业务代码在运行时注册自己的 SIGINT 处理器，覆盖引擎的处理器。"""
    signal.signal(signal.SIGINT, lambda s, f: None)
    return {"sigint": repr(signal.getsignal(signal.SIGINT)), "thread": threading.current_thread().name}


# ---- 热重载验证 ----
VERSION = 2

from pyrox_host import get_state


async def version() -> dict:
    return {"version": VERSION}


class Token:
    """项目内部自定义类，用于验证类型身份撕裂。"""
    def __init__(self, v):
        self.v = v


async def state_put(key: str, kind: str) -> dict:
    """向 persistent_state 存入对象：kind 为 dict、numpy 或 token。"""
    if kind == "dict":
        get_state()[key] = {"n": 1}
    elif kind == "numpy":
        import numpy
        get_state()[key] = numpy.arange(3)
    elif kind == "token":
        get_state()[key] = Token(key)
    return {"stored": (key, kind)}


async def state_read(key: str) -> dict:
    """读取 persistent_state 中的对象，检查它来自哪个模块、能否被当前模块识别。"""
    v = get_state().get(key)
    if v is None:
        return {"missing": key}
    out = {"type": type(v).__name__, "type_module": type(v).__module__}
    if isinstance(v, dict):
        out["usable"] = v.get("n") == 1
    elif type(v).__name__ == "ndarray":
        import numpy
        out["usable"] = int(v.sum()) == 3 and isinstance(v, numpy.ndarray)
    else:
        out["isinstance_token"] = isinstance(v, Token)
        out["same_class"] = type(v) is Token
    return out


async def slow_version(seconds: float) -> dict:
    """长请求，返回开始执行时的版本号，用于验证在途请求使用旧版本完成。"""
    v = VERSION
    await asyncio.sleep(seconds)
    return {"started_with_version": v}
