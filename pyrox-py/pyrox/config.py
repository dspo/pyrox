"""兼容：配置描述符已并入 pyrox.http（Route、Service、Upstream、GatewayConfig）。"""
from pyrox.http import *  # noqa: F401,F403
from pyrox.http import __all__ as _a
__all__ = [n for n in _a if n in ("GatewayConfig", "Node", "Route", "Service", "Upstream", "WeightedTarget", "Filter")]
