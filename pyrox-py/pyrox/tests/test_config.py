"""pyrox.config 的单元测试。"""

import inspect

import pytest
from pydantic import ValidationError

from pyrox.http import GatewayConfig, Node, Route, Service, Upstream, WeightedTarget


async def sample_handler(request):
    """一个占位的 async handler。第一个参数不叫 req：引擎会传入字典，这里无需绑定。"""
    return {"ok": True}


async def req_handler(req):
    """第一个参数命名为 req 且只有这一个参数：不需要绑定，引擎直接传入 Request。"""
    return {"ok": True}


async def tenant_handler(tenant_id: int, page: int = 1):
    """按签名声明参数的 handler：需要编译成包装函数。"""
    return {"tenant_id": tenant_id, "page": page}


def a_remote(addr: str = "10.0.0.1:8000") -> Upstream:
    return Upstream.remote(nodes=[Node(addr=addr)])


# ---------------------------------------------------------------------------
# 导入
# ---------------------------------------------------------------------------


def test_public_imports():
    """网关拓扑从 pyrox.http 导入；顶层 pyrox 不再重导出任何符号。"""
    import pyrox
    import pyrox.http as gateway_mod

    for name in ("GatewayConfig", "Route", "Service", "Upstream", "Node"):
        assert hasattr(gateway_mod, name)
    assert "WeightedTarget" in gateway_mod.__all__
    # 顶层只有 __version__：导入路径必须写明子包。
    assert not hasattr(pyrox, "Route")


# ---------------------------------------------------------------------------
# Node
# ---------------------------------------------------------------------------


def test_node_defaults():
    node = Node(addr="host:8080")
    assert node.addr == "host:8080"
    assert node.weight == 1
    assert node.priority == 0


def test_node_weight_zero_allowed():
    """规则 1（应通过）：weight 允许为 0。"""
    assert Node(addr="a:1", weight=0).weight == 0


def test_node_weight_negative_rejected():
    """规则 1（应拒绝）：weight 不能为负。"""
    with pytest.raises(ValidationError):
        Node(addr="a:1", weight=-1)


# ---------------------------------------------------------------------------
# Upstream 工厂方法
# ---------------------------------------------------------------------------


def test_upstream_remote_factory():
    up = Upstream.remote(
        nodes=[Node(addr="a:1", weight=3, priority=2), Node(addr="b:2")],
        pass_host="rewrite",
        upstream_host="internal.example.com",
    )
    assert up.kind == "remote"
    assert [n.addr for n in up.nodes] == ["a:1", "b:2"]
    assert up.nodes[0].weight == 3
    assert up.nodes[0].priority == 2
    assert up.pass_host == "rewrite"
    assert up.upstream_host == "internal.example.com"
    assert up.handler is None


def test_upstream_remote_factory_defaults():
    up = Upstream.remote(nodes=[Node(addr="a:1")])
    assert up.pass_host == "pass"
    assert up.upstream_host is None


def test_upstream_local_factory_keeps_function_object():
    """不需要绑定的 handler（第一个参数就是 req）原样保存，而不是它的字符串表示。"""
    up = Upstream.local(handler=req_handler)
    assert up.kind == "local"
    assert up.nodes == []
    assert up.handler is req_handler


def test_upstream_local_factory_wraps_signature_handler():
    """按签名声明参数的 handler 被包装：第一个参数固定为 req，运行期再绑定参数。"""
    up = Upstream.local(handler=tenant_handler)
    assert up.handler is not tenant_handler
    assert up.handler.__code__.co_varnames[0] == "req"
    assert up.handler.__pyrox_original__ is tenant_handler
    # 包装函数的签名是引擎实际调用的形状 (req)，而不是原函数的签名。
    assert list(inspect.signature(up.handler).parameters) == ["req"]


def test_upstream_local_wrapping_is_idempotent():
    """已包装的 handler 再次经过验证（例如嵌入父模型）时不会重复包装。"""
    up = Upstream.local(handler=tenant_handler)
    wrapped = up.handler
    assert Upstream.model_validate(up.model_dump()).handler is not None
    revalidated = Upstream(kind="local", handler=wrapped)
    assert revalidated.handler is wrapped


def test_upstream_local_via_model_validate_keeps_function_object():
    """不需要绑定的 handler 经 model_validate 同样原样保存。"""
    up = Upstream.model_validate({"kind": "local", "handler": req_handler})
    assert up.kind == "local"
    assert up.handler is req_handler


def test_upstream_local_via_model_validate_wraps_signature_handler():
    """model_validate 也会把按签名声明参数的 handler 编译成包装函数。"""
    up = Upstream.model_validate({"kind": "local", "handler": tenant_handler})
    assert up.handler is not tenant_handler
    assert up.handler.__pyrox_original__ is tenant_handler


def test_upstream_kind_must_be_known():
    with pytest.raises(ValidationError):
        Upstream(kind="grpc")


# ---------------------------------------------------------------------------
# 规则 4：remote 必须有节点；local 必须有可调用的 handler
# ---------------------------------------------------------------------------


def test_remote_with_nodes_passes():
    assert a_remote().nodes[0].addr == "10.0.0.1:8000"


def test_remote_without_nodes_rejected():
    with pytest.raises(ValidationError):
        Upstream.remote(nodes=[])


def test_local_with_handler_passes():
    assert Upstream.local(handler=req_handler).handler is req_handler


def test_local_without_handler_rejected():
    with pytest.raises(ValidationError):
        Upstream(kind="local")


def test_local_with_non_callable_rejected():
    with pytest.raises(ValidationError):
        Upstream(kind="local", handler="not-a-function")


def test_rewrite_without_upstream_host_rejected():
    """规则 5（应拒绝）：pass_host="rewrite" 时必须提供 upstream_host。"""
    with pytest.raises(ValidationError):
        Upstream.remote(nodes=[Node(addr="a:1")], pass_host="rewrite")


def test_rewrite_with_upstream_host_passes():
    """规则 5（应通过）。"""
    up = Upstream.remote(nodes=[Node(addr="a:1")], pass_host="rewrite", upstream_host="h")
    assert up.upstream_host == "h"


def test_pass_host_must_be_known():
    with pytest.raises(ValidationError):
        Upstream.remote(nodes=[Node(addr="a:1")], pass_host="bogus")


# ---------------------------------------------------------------------------
# 规则 2：WeightedTarget.weight > 0
# ---------------------------------------------------------------------------


def test_weighted_target_weight_positive_passes():
    assert WeightedTarget(upstream=a_remote(), weight=5).weight == 5


@pytest.mark.parametrize("weight", [0, -3])
def test_weighted_target_weight_not_positive_rejected(weight):
    with pytest.raises(ValidationError):
        WeightedTarget(upstream=a_remote(), weight=weight)


# ---------------------------------------------------------------------------
# 规则 3：Service.targets 非空
# ---------------------------------------------------------------------------


def test_service_with_targets_passes():
    svc = Service(targets=[WeightedTarget(upstream=a_remote())])
    assert len(svc.targets) == 1


def test_service_without_targets_rejected():
    with pytest.raises(ValidationError):
        Service(targets=[])


def test_service_default_targets_rejected():
    with pytest.raises(ValidationError):
        Service()


# ---------------------------------------------------------------------------
# Route：匿名 Service 的自动生成
# ---------------------------------------------------------------------------


def test_route_with_only_upstream_gets_anonymous_service():
    """Route 只给 upstream 时，service 被自动填充，且指向传入的 upstream。"""
    up = a_remote()
    route = Route(path="/api", upstream=up)

    assert route.service is not None
    assert len(route.service.targets) == 1
    # 就是传入的 upstream 对象本身，而不是一份拷贝。
    assert route.service.targets[0].upstream is up
    assert route.service.targets[0].weight == 1


def test_route_with_neither_target_gets_empty_anonymous_service():
    """service 与 upstream 都为 None 时，自动生成 targets 为空的匿名 Service。"""
    route = Route(path="/anon")
    assert isinstance(route.service, Service)
    assert route.service.targets == []


def test_route_with_explicit_service_keeps_it():
    svc = Service(targets=[WeightedTarget(upstream=a_remote(), weight=7)])
    route = Route(path="/x", service=svc)
    assert route.service is svc
    assert route.upstream is None


def test_anonymous_service_is_the_only_empty_targets_exception():
    """匿名 Service 的 targets 为空，但它本身是一个合法的 Service 实例。"""
    route = Route(path="/anon")
    assert route.service.targets == []
    # 直接构造同样形状的 Service 则被拒绝。
    with pytest.raises(ValidationError):
        Service(targets=[])


# ---------------------------------------------------------------------------
# Route：paths 与 path 合并
# ---------------------------------------------------------------------------


def test_route_merges_paths_and_path():
    route = Route(paths=["/a", "/b*"], path="/c")
    assert route.paths == ["/a", "/b*", "/c"]


def test_route_with_only_path():
    assert Route(path="/only").paths == ["/only"]


def test_route_with_only_paths():
    assert Route(paths=["/x", "/y"]).paths == ["/x", "/y"]


def test_route_without_any_path_rejected():
    """规则 6（应拒绝）：paths 与 path 不能同时为空。"""
    with pytest.raises(ValidationError):
        Route(methods=["GET"])


# ---------------------------------------------------------------------------
# 规则 6：methods 合法且统一大写
# ---------------------------------------------------------------------------


def test_methods_normalized_to_uppercase():
    route = Route(path="/m", methods=["get", "Post", "DELETE"])
    assert route.methods == ["GET", "POST", "DELETE"]


def test_methods_empty_means_all_allowed():
    assert Route(path="/m").methods == []


@pytest.mark.parametrize("method", ["BAD METHOD", "GET/", "", " GET", "GE,T"])
def test_invalid_method_rejected(method):
    with pytest.raises(ValidationError):
        Route(path="/m", methods=[method])


def test_non_standard_but_valid_token_method_passes():
    """自定义方法名只要是合法 token 就允许，便于转发业务自定义方法。"""
    route = Route(path="/m", methods=["PURGE", "x-custom"])
    assert route.methods == ["PURGE", "X-CUSTOM"]


# ---------------------------------------------------------------------------
# 规则 7：service 与 upstream 互斥
# ---------------------------------------------------------------------------


def test_route_with_service_and_upstream_rejected():
    svc = Service(targets=[WeightedTarget(upstream=a_remote("10.0.0.9:9000"))])
    with pytest.raises(ValidationError):
        Route(path="/x", service=svc, upstream=a_remote("10.0.0.1:8000"))


def test_route_with_exactly_one_target_passes():
    """规则 7（应通过）：只提供 service 或只提供 upstream。"""
    svc = Service(targets=[WeightedTarget(upstream=a_remote())])
    assert Route(path="/a", service=svc).service is svc
    up = a_remote()
    assert Route(path="/b", upstream=up).service.targets[0].upstream is up


# ---------------------------------------------------------------------------
# Route 优先级与可重新验证性
# ---------------------------------------------------------------------------


def test_route_priority_default_and_explicit():
    assert Route(path="/a").priority == 0
    assert Route(path="/b", priority=10).priority == 10


def test_resolved_route_can_be_embedded_in_gateway_config():
    """已构造的 Route 放进 GatewayConfig 后，仍是指向原 upstream 的匿名 Service。

    pydantic 会把已构造的模型嵌入父模型时重新执行 after 验证器，解析过的 Route
    同时带有 service 与 upstream，不能因此被误判为冲突。
    """
    up = a_remote()
    route = Route(path="/health", upstream=up)
    cfg = GatewayConfig(routes=[route])

    assert cfg.routes[0] is route
    assert cfg.routes[0].service.targets[0].upstream is up


def test_route_dump_round_trip():
    """经 model_dump() 再加载，匿名 Service 得以保留。"""
    route = Route(paths=["/api", "/v2*"], upstream=a_remote())
    restored = Route.model_validate(route.model_dump())

    assert restored.paths == route.paths
    assert restored.service.targets[0].upstream == route.service.targets[0].upstream


# ---------------------------------------------------------------------------
# GatewayConfig 完整示例
# ---------------------------------------------------------------------------


def test_full_gateway_config():
    remote = Upstream.remote(
        nodes=[
            Node(addr="10.0.1.10:8000", weight=100, priority=2),
            Node(addr="10.0.1.11:8000", weight=100, priority=2),
            Node(addr="10.0.1.12:8000", weight=50, priority=1),  # 降级节点
        ],
        pass_host="rewrite",
        upstream_host="vllm.internal",
    )
    local = Upstream.local(handler=tenant_handler)

    chat_service = Service(
        targets=[
            WeightedTarget(upstream=remote, weight=80),
            WeightedTarget(upstream=local, weight=20),
        ]
    )

    cfg = GatewayConfig(
        routes=[
            Route(
                path="/v1/chat/completions",
                methods=["post"],
                priority=5,
                service=chat_service,
            ),
            Route(paths=["/health", "/ready"], methods=["GET"], upstream=a_remote("127.0.0.1:9000")),
        ]
    )

    assert len(cfg.routes) == 2

    chat = cfg.routes[0]
    assert chat.paths == ["/v1/chat/completions"]
    assert chat.methods == ["POST"]
    assert chat.priority == 5
    assert chat.service is chat_service
    assert [t.weight for t in chat.service.targets] == [80, 20]
    assert chat.service.targets[0].upstream is remote
    assert chat.service.targets[1].upstream is local
    # 按签名声明参数的 handler 被包装；包装函数保留对原函数的引用。
    assert chat.service.targets[1].upstream.handler is local.handler
    assert chat.service.targets[1].upstream.handler.__pyrox_original__ is tenant_handler
    assert remote.pass_host == "rewrite"
    assert remote.upstream_host == "vllm.internal"
    assert [n.priority for n in remote.nodes] == [2, 2, 1]

    health = cfg.routes[1]
    assert health.paths == ["/health", "/ready"]
    assert health.service.targets[0].upstream.nodes[0].addr == "127.0.0.1:9000"


def test_gateway_config_empty_routes():
    assert GatewayConfig().routes == []


def test_gateway_config_rejects_invalid_nested_route():
    with pytest.raises(ValidationError):
        GatewayConfig(routes=[Route.model_construct(paths=[], path=None)])
