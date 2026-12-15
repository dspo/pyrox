"""对标 FastAPI / Starlette 的第六批：Python 侧（不依赖 Rust 引擎）。

覆盖 ``WebSocketException`` / ``status.WS_*``、``Request.auth`` 存根、``Router(dependencies=)`` /
``App(dependencies=)`` / ``include`` 幂等、``HTTPSRedirectLayer`` / ``TrustedHostLayer`` 模型与
配置串联。引擎上的行为见 ``test_fastapi_parity6_engine.py``。
"""

from __future__ import annotations

from typing import Annotated

import pytest

from pyrox import status as status_module
from pyrox._signature import Request as RequestStub
from pyrox._signature import WebSocketException as SignatureWebSocketException
from pyrox.http import (
    App,
    Depends,
    Filter,
    GatewayConfig,
    HTTPSRedirectLayer,
    Request,
    Router,
    TrustedHostLayer,
    WebSocket,
    WebSocketException,
    status,
)
import pyrox.http as http_module


def _dep(name: str):
    async def extractor():
        return None

    extractor.__name__ = name
    return Depends(extractor)


# ---------------------------------------------------------------------------
# 1. WebSocketException / status
# ---------------------------------------------------------------------------


def test_status_websocket_constants_and_exports():
    expected = {
        "WS_1000_NORMAL_CLOSURE": 1000,
        "WS_1001_GOING_AWAY": 1001,
        "WS_1008_POLICY_VIOLATION": 1008,
        "WS_1009_MESSAGE_TOO_BIG": 1009,
        "WS_1011_INTERNAL_ERROR": 1011,
    }
    for name, value in expected.items():
        assert getattr(status, name) == value
        assert name in status.__all__
        assert name in status_module.__all__
    # HTTP 状态码仍然可用，且没有被 WS 常量影响。
    assert status.HTTP_200_OK == 200
    assert "HTTP_200_OK" in status.__all__
    assert http_module.status is status
    assert "status" in http_module.__all__


def test_websocket_exception_shape_and_export():
    assert WebSocketException is SignatureWebSocketException
    assert "WebSocketException" in http_module.__all__
    exc = WebSocketException(1008, "denied")
    assert exc.code == 1008
    assert exc.reason == "denied"
    assert "1008" in str(exc) and "denied" in str(exc)
    default = WebSocketException(1001)
    assert default.code == 1001 and default.reason is None
    # 位置参数与关键字参数都与 FastAPI 同名同形。
    kw = WebSocketException(code=status.WS_1008_POLICY_VIOLATION, reason="no")
    assert (kw.code, kw.reason) == (1008, "no")


def test_request_auth_stub_defaults_to_none():
    assert Request().auth is None
    assert RequestStub().auth is None


def test_filter_doc_mentions_forwarded_header_keys():
    doc = Filter.__doc__ or ""
    assert "set_headers" in doc and "del_headers" in doc


# ---------------------------------------------------------------------------
# 2. HTTPSRedirectLayer / TrustedHostLayer 模型与配置串联
# ---------------------------------------------------------------------------


def test_layer_models_and_app_fields():
    host_layer = TrustedHostLayer(allowed_hosts=["api.example.com", "*.example.com"])
    assert host_layer.allowed_hosts == ["api.example.com", "*.example.com"]
    assert TrustedHostLayer().allowed_hosts == ["*"]

    app = App(https_redirect=HTTPSRedirectLayer(), trusted_hosts=host_layer)
    assert isinstance(app.https_redirect, HTTPSRedirectLayer)
    assert app.trusted_hosts is host_layer

    assert isinstance(App(https_redirect=True).https_redirect, HTTPSRedirectLayer)
    assert App(https_redirect=False).https_redirect is None
    assert App().https_redirect is None and App().trusted_hosts is None


def test_layers_are_recognized_in_filters_list():
    class NoopFilter:
        pass

    host_layer = TrustedHostLayer(allowed_hosts=["api.example.com"])
    app = App(filters=[HTTPSRedirectLayer(), host_layer, NoopFilter()])
    assert isinstance(app.https_redirect, HTTPSRedirectLayer)
    assert app.trusted_hosts is host_layer
    assert len(app.filters) == 1


def test_gateway_config_carries_layers():
    host_layer = TrustedHostLayer(allowed_hosts=["example.com"])
    config = GatewayConfig(https_redirect=True, trusted_hosts=host_layer)
    assert isinstance(config.https_redirect, HTTPSRedirectLayer)
    assert config.trusted_hosts is host_layer
    default = GatewayConfig()
    assert default.https_redirect is None and default.trusted_hosts is None
    config2 = GatewayConfig(https_redirect=False)
    assert config2.https_redirect is None


# ---------------------------------------------------------------------------
# 3. Router(dependencies=) / App(dependencies=) / include
# ---------------------------------------------------------------------------


def _names(deps):
    return [dep.extractor.__name__ for dep in deps]


def test_router_dependencies_applied_to_its_routes():
    guard, extra = _dep("guard"), _dep("extra")
    router = Router(dependencies=[guard])

    @router.get("/users")
    async def users():
        return {"ok": True}

    @router.get("/more", dependencies=[extra])
    async def more():
        return {"ok": True}

    assert _names(router.routes[0].dependencies) == ["guard"]
    assert router.routes[0].upstream.dependencies == router.routes[0].dependencies
    assert _names(router.routes[1].dependencies) == ["guard", "extra"]


def test_app_dependencies_apply_to_direct_routes_and_websocket():
    outer, extra = _dep("outer"), _dep("extra")
    app = App(dependencies=[outer])

    @app.get("/direct")
    async def direct():
        return {"ok": True}

    @app.get("/with-extra", dependencies=[extra])
    async def with_extra():
        return {"ok": True}

    @app.websocket("/ws")
    async def ws(socket: WebSocket):
        pass

    assert _names(app.routes[0].dependencies) == ["outer"]
    assert _names(app.routes[1].dependencies) == ["outer", "extra"]
    assert _names(app.routes[2].dependencies) == ["outer"]


def test_include_stacks_router_and_include_dependencies():
    guard, own, outer = _dep("guard"), _dep("own"), _dep("outer")
    router = Router(dependencies=[guard])

    @router.get("/users")
    async def users():
        return "users"

    @router.get("/own", dependencies=[own])
    async def own_route():
        return "own"

    app = App()
    app.include(router, prefix="/api", dependencies=[outer])
    assert [r.paths for r in app.routes] == [["/api/users"], ["/api/own"]]
    assert _names(app.routes[0].dependencies) == ["guard", "outer"]
    assert _names(app.routes[1].dependencies) == ["guard", "own", "outer"]
    assert app.routes[0].upstream.dependencies == app.routes[0].dependencies

    # include 不修改原 Router 的路由。
    assert _names(router.routes[0].dependencies) == ["guard"]
    assert router.routes[0].paths == ["/users"]


def test_include_is_idempotent_for_same_router_and_prefix():
    guard, outer = _dep("guard"), _dep("outer")
    router = Router(dependencies=[guard])

    @router.get("/users")
    async def users():
        return "users"

    app = App()
    app.include(router, prefix="/api", dependencies=[outer])
    snapshot = [(r.paths, _names(r.dependencies)) for r in app.routes]
    app.include(router, prefix="/api", dependencies=[outer])
    assert len(app.routes) == 1
    assert [(r.paths, _names(r.dependencies)) for r in app.routes] == snapshot
    assert snapshot == [(["/api/users"], ["guard", "outer"])]

    # 不同 prefix 是另一组路由，正常追加。
    app.include(router, prefix="/v2")
    assert [r.paths for r in app.routes] == [["/api/users"], ["/v2/users"]]
    assert _names(app.routes[1].dependencies) == ["guard"]


def test_include_without_dependencies_keeps_upstream_identity():
    router = Router()

    @router.get("/me")
    async def me():
        pass

    app = App()
    app.include(router)
    assert app.routes[0].upstream is router.routes[0].upstream