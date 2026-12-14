"""pyrox：Pyrox 网关框架的声明式配置描述符与 handler 辅助函数。

业务项目从这里导入配置模型，描述 ``Route -> Service -> Upstream`` 三层拓扑，
由 Rust 引擎在加载期读取并转换为内部拓扑。

handler 还可以从这里导入两样东西：

- **基于函数签名的参数绑定**（:mod:`pyrox.signature`、:mod:`pyrox.depends`）：在 handler 的
  函数签名中声明参数（路径 / 查询参数、Pydantic 请求体、``Request`` 对象、依赖），
  框架在加载期解析签名并生成提取计划，运行期按计划提取参数后调用 handler。例如::

      from pyrox import Request, Upstream, auth_subject, header
      from pydantic import BaseModel

      class ChatRequest(BaseModel):
          model: str

      async def chat(tenant_id: int, body: ChatRequest, page: int = 1,
                     subject = auth_subject(), fwd = header("X-Forwarded-For")):
          return {"tenant": tenant_id, "model": body.model}

      upstream = Upstream.local(handler=chat)

- **链路追踪的辅助函数**（:mod:`pyrox.tracing`）：基于引擎注入的 ``traceparent`` 创建与
  Rust 侧同一条 trace 的 span。追踪需要 ``opentelemetry-api``；即使它不可用，这些函数
  也会退化为空操作而不会报错。
"""

from pyrox.config import Filter, GatewayConfig, Node, Route, Service, Upstream, WeightedTarget
from pyrox.decorators import collect_routes, delete, get, patch, post, put, route
from pyrox.depends import (
    DependsMarker,
    auth_subject,
    client_ip,
    depends,
    header,
    state,
    trace_id,
)
from pyrox.http import JSONResponse, RedirectResponse, Response
from pyrox.signature import (
    InvalidParameter,
    MissingParameter,
    ParameterError,
    Request,
    HTTPError,
    Headers,
    SignatureError,
    ValidationError,
    compile_handler,
    error_response,
)
from pyrox.tracing import (
    current_span_id,
    current_trace_id,
    current_traceparent,
    span,
    start_span,
)

__all__ = [
    "Response",
    "JSONResponse",
    "RedirectResponse",
    "GatewayConfig",
    "Node",
    "Route",
    "Filter",
    "collect_routes",
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "route",
    "Service",
    "Upstream",
    "WeightedTarget",
    # 签名参数绑定
    "Request",
    "DependsMarker",
    "depends",
    "auth_subject",
    "client_ip",
    "trace_id",
    "header",
    "compile_handler",
    "error_response",
    "ParameterError",
    "ValidationError",
    "InvalidParameter",
    "MissingParameter",
    "HTTPError",
    "Headers",
    "SignatureError",
    "state",
    # 链路追踪
    "current_span_id",
    "current_trace_id",
    "current_traceparent",
    "span",
    "start_span",
]
