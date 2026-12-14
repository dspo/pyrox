"""Pyrox：Rust（Axum）承载 HTTP，嵌入的 CPython 运行业务逻辑。

按使用场景从子包导入：

- ``pyrox.http``：写 handler 时的入口——路由、请求、响应、依赖、过滤器、链路追踪
- ``pyrox.gateway``：配置网关拓扑——Route、Service、Upstream
"""

__version__ = "0.1.0"
