"""引擎提供的宿主模块。不参与热重载，persistent_state 存放在这里。"""
import importlib
import sys

_persistent: dict = {}


def get_state() -> dict:
    """跨热重载保留的状态。只应存放基础容器、连接池与第三方库实例。"""
    return _persistent


async def reload(module_name: str):
    """在事件循环线程上执行：清除项目模块的缓存并重新导入。

    只清除以 module_name 开头的模块，第三方库不受影响。
    """
    prefix = module_name + "."
    removed = [k for k in sys.modules if k == module_name or k.startswith(prefix)]
    for k in removed:
        del sys.modules[k]
    mod = importlib.import_module(module_name)
    return mod
