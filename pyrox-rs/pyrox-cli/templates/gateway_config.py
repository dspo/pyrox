"""网关配置（可选）。

只写 handler 不需要这个文件：引擎在 app/handlers/views.py 中找 app 变量。
需要多上游负载均衡、全局过滤器时才在这里组装，路由仍然来自 app。
"""
from pyrox.http import App, GatewayConfig

from handlers.views import app

CONFIG = GatewayConfig(
    routes=app.routes,
    # filters=[TraceFilter()],              # 全局过滤器
    # services=[Service(name="api", ...)],  # 负载均衡
)
