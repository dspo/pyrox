"""引擎与 Python 之间的契约。

Rust 引擎在加载期按固定路径访问这些符号。它们的名字和位置不能随意改动，
改了必须同步修改 pyrox-core 中的 ``service.rs`` 与 ``config.rs``。
"""

import pyrox._signature
import pyrox.http as gateway_mod
import pyrox.http


def test_signature_contract():
    """引擎通过 pyrox._signature 访问参数绑定与错误映射。"""
    for name in ("compile_handler", "error_response", "ParameterError"):
        assert hasattr(pyrox._signature, name), f"pyrox._signature.{name} 是引擎依赖的契约"


def test_gateway_contract():
    """引擎读取拓扑时按属性名访问这些对象。"""
    for name in ("GatewayConfig", "Route", "Service", "Upstream"):
        assert hasattr(gateway_mod, name)
    cfg = gateway_mod.GatewayConfig
    route = gateway_mod.Route
    # 引擎读取的属性名
    import inspect

    route_fields = {f for f in inspect.signature(route).parameters}
    for field in ("paths", "path", "methods", "priority", "filters", "service", "upstream"):
        assert field in route_fields, f"Route.{field} 是引擎读取的字段"


def test_http_contract():
    """handler 签名中的 Request 按类名识别；依赖按 DependsMarker 识别。"""
    from pyrox._depends import DependsMarker
    from pyrox._signature import Request

    assert Request.__name__ == "Request"
    assert DependsMarker is not None
    # http 重导出的是同一个对象，不是副本
    assert pyrox.http.Request is Request
    assert pyrox.http.DependsMarker is DependsMarker
