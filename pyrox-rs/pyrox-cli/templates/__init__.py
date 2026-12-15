"""业务包。引擎从这里找 ``app`` 变量并读取路由；handler 在 views.py 中。"""
from handlers.views import app

__all__ = ["app"]
