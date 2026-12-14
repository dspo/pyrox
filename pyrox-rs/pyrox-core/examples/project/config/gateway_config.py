"""示例工程的声明式拓扑。修改本文件或 app/ 下的代码后，引擎会自动重新加载。"""
from pyrox import Filter, GatewayConfig, Node, Route, Service, Upstream, WeightedTarget, get

from app import handlers
from pyrox import collect_routes


remote = Upstream.remote(nodes=[Node(addr="127.0.0.1:8081")])
hello = Upstream.local(handler=handlers.hello)
slow = Upstream.local(handler=handlers.slow)
put_state = Upstream.local(handler=handlers.put_state)
read_state = Upstream.local(handler=handlers.read_state)
read_ctx_var = Upstream.local(handler=handlers.read_ctx_var)
traced = Upstream.local(handler=handlers.traced)
echo_form = Upstream.local(handler=handlers.echo_form)
echo_json = Upstream.local(handler=handlers.echo_json)
custom_response = Upstream.local(handler=handlers.custom_response)
not_found = Upstream.local(handler=handlers.not_found)
show_request = Upstream.local(handler=handlers.show_request)
read_body = Upstream.local(handler=handlers.read_body)
stream_body = Upstream.local(handler=handlers.stream_body)
view_body = Upstream.local(handler=handlers.view_body)
ping = Upstream.local(handler=handlers.ping)
me = Upstream.local(handler=handlers.me)
update_quota = Upstream.local(handler=handlers.update_quota)

# 灰度：80% 转发到远程上游，20% 由 Python 处理。
canary = Service(targets=[
    WeightedTarget(upstream=remote, weight=80),
    WeightedTarget(upstream=hello, weight=20),
])

CONFIG = GatewayConfig(routes=[
    # 装饰器声明的路由
    *collect_routes(handlers),
    Route(path="/api/hello", upstream=hello),
    # 参数获取的三种方式：同一件事的三种写法，见 handlers.py 中的对照。
    Route(path="/api/params/signature/{tenant_id}", upstream=Upstream.local(handler=handlers.params_by_signature)),
    Route(path="/api/params/request/{tenant_id}", upstream=Upstream.local(handler=handlers.params_by_request)),
    Route(path="/api/params/form", methods=["POST"], upstream=Upstream.local(handler=handlers.params_by_form)),
    Route(path="/api/slow", upstream=slow),
    Route(path="/api/state/put/*", upstream=put_state),
    Route(path="/api/state/get/*", upstream=read_state),
    Route(path="/api/ctxvar/*", upstream=read_ctx_var),
    Route(path="/api/traced", upstream=traced),
    Route(path="/api/echo-form", upstream=echo_form),
    Route(path="/api/echo-json", upstream=echo_json),
    Route(path="/api/custom", upstream=custom_response),
    Route(path="/api/missing", upstream=not_found),
    Route(path="/api/request", upstream=show_request),
    Route(path="/api/users/{user_id}/orders/{order_id}", upstream=show_request),
    Route(path="/api/request/body", methods=["POST"], upstream=read_body),
    Route(path="/api/request/stream", methods=["POST"], upstream=stream_body),
    Route(path="/api/request/view", methods=["POST"], upstream=view_body),
    Route(path="/api/bind/ping", upstream=ping),
    Route(path="/api/bind/me", upstream=me),
    Route(path="/api/bind/tenants/{tenant_id}/quota", methods=["POST"], upstream=update_quota),
    Route(path="/api/remote", upstream=remote),
    Route(path="/api/canary", service=canary),
])
