"""声明式拓扑：修改本文件或 app/ 下的代码后，引擎会自动重新加载。

路由有两种等价的写法：在 app/handlers/views.py 里用 @get / @post 装饰器声明，
或者在这里显式定义 Route -> Upstream。两种可以混用。
"""
from pyrox.gateway import GatewayConfig, Route, Upstream, collect_routes

from handlers import views

CONFIG = GatewayConfig(routes=[
    *collect_routes(views),  # 装饰器声明的路由
])
