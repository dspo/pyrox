//! 领域模型：Route → Service → Upstream。
//!
//! 结构参照 APISIX：Route 按 `priority` 降序匹配；Upstream 的远程节点带 `priority`，
//! 高优先级组全部不可用时才降到下一组。与 APISIX 的差异在于 Upstream 是多态的：
//! `remote` 与 `local` 可以并列在同一个 Service 的目标中，按权重分流。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pyrox_rt::PyCallable;

/// 请求匹配规则。只指向一个 Service。
#[derive(Clone)]
pub struct Route {
    pub id: String,
    /// 路径列表。以 `*` 结尾表示前缀匹配，否则为精确匹配。
    pub paths: Vec<String>,
    /// 允许的方法；为空表示全部允许。
    pub methods: Vec<http::Method>,
    /// 数值越大越优先；相同时按声明顺序。
    pub priority: i32,
    pub service: Arc<Service>,
    /// 挂在这条路由上的过滤器。
    pub filters: Vec<Filter>,
    /// handler 返回字典时的默认状态码；返回 Response 对象时以对象为准。
    pub status_code: u16,
    /// `response_model` 编译出的校验函数：校验返回值、过滤多余字段。返回 Response 对象时不介入。
    /// 同步函数，持有 GIL 时直接调用。
    pub response_validator: Option<PyCallable>,
}

/// 一个过滤器实例：Python 对象，按阶段提供方法（缺省的方法不被调用）。
/// 加载期由 Rust 读取 Python 的过滤器描述符生成；每个阶段的方法在加载期就绑定成
/// [`PyCallable`]，运行期不再反射。
#[derive(Clone)]
pub struct Filter {
    pub name: String,
    pub priority: i32,
    pub hooks: PyHooks,
}

/// 过滤器在各阶段上的已绑定方法；没有实现的阶段为 None。
#[derive(Clone, Default)]
pub struct PyHooks {
    pub rewrite: Option<PyCallable>,
    pub access: Option<PyCallable>,
    pub balancer: Option<PyCallable>,
    pub header_filter: Option<PyCallable>,
    pub body_filter: Option<PyCallable>,
    pub log: Option<PyCallable>,
}

pub struct RouteBuilder(Route);

impl RouteBuilder {
    pub fn methods(mut self, methods: &[http::Method]) -> Self {
        self.0.methods = methods.to_vec();
        self
    }

    pub fn priority(mut self, p: i32) -> Self {
        self.0.priority = p;
        self
    }

    /// 指向一个已有的 Service。
    pub fn service(mut self, svc: Arc<Service>) -> Self {
        self.0.service = svc;
        self
    }

    /// 内联一个 Upstream，框架生成匿名的 Service。
    pub fn upstream(self, upstream: Upstream, weight: u32) -> Self {
        let id = self.0.id.clone();
        self.service(Arc::new(Service::new(id).target(upstream, weight).build()))
    }

    pub fn build(self) -> Route {
        self.0
    }

    /// 挂过滤器到这条路由上。
    pub fn filter(mut self, f: Filter) -> Self {
        self.0.filters.push(f);
        self
    }
}

/// 服务：一组带权重的 Upstream 目标。
pub struct Service {
    /// 挂在这个 Service 上的过滤器，对它的所有路由生效。
    pub filters: Vec<Filter>,
    pub id: String,
    pub targets: Vec<WeightedTarget>,
    /// 平滑加权轮询的当前权重，与 targets 一一对应。
    current: Mutex<Vec<i64>>,
}

#[derive(Clone)]
pub struct WeightedTarget {
    pub upstream: Arc<Upstream>,
    pub weight: u32,
}

impl Service {
    pub fn new(id: impl Into<String>) -> ServiceBuilder {
        ServiceBuilder(Service { id: id.into(), targets: Vec::new(), current: Mutex::new(Vec::new()), filters: Vec::new() })
    }

    #[allow(dead_code)]
    fn anonymous() -> Service {
        Service::new("_anonymous").build()
    }

    /// 平滑加权轮询：每轮各目标累加自身权重，选出当前权重最大者，再减去总权重。
    /// 这样 80:20 的权重会以 A A B A A 的节奏分布，而不是前 80 个全到 A。
    pub fn pick(&self) -> Option<&WeightedTarget> {
        if self.targets.is_empty() {
            return None;
        }
        let total: i64 = self.targets.iter().map(|t| t.weight as i64).sum();
        if total == 0 {
            return None;
        }
        let mut cur = self.current.lock().unwrap();
        if cur.len() != self.targets.len() {
            *cur = vec![0; self.targets.len()];
        }
        let mut best = 0;
        for i in 0..self.targets.len() {
            cur[i] += self.targets[i].weight as i64;
            if cur[i] > cur[best] {
                best = i;
            }
        }
        cur[best] -= total;
        Some(&self.targets[best])
    }
}

pub struct ServiceBuilder(Service);

impl ServiceBuilder {
    /// 挂过滤器到这个 Service 上，对它的所有路由生效。
    pub fn filter(mut self, f: Filter) -> Self {
        self.0.filters.push(f);
        self
    }

    pub fn target(mut self, upstream: Upstream, weight: u32) -> Self {
        self.0.targets.push(WeightedTarget { upstream: Arc::new(upstream), weight });
        self
    }

    pub fn build(self) -> Service {
        self.0
    }
}

/// 上游：远程集群或同进程的 Python handler。
/// 静态文件目录。
#[derive(Clone, Debug)]
pub struct StaticDir {
    pub directory: PathBuf,
    /// 挂载前缀（``app.mount("/static", StaticFiles(...))``）：请求路径先去掉它再映射到目录。
    /// ``None`` 时请求路径原样映射到目录（目录就是站点根）。
    pub strip_path: Option<String>,
}

pub enum Upstream {
    Remote(RemoteCluster),
    Local(LocalHandler),
    /// 提供磁盘上的静态文件；路径对应目录下的文件，未命中返回 404。
    Static(StaticDir),
}

impl Upstream {
    pub fn remote(nodes: Vec<Node>) -> Upstream {
        Upstream::Remote(RemoteCluster { nodes, ..Default::default() })
    }

    pub fn static_dir(directory: PathBuf) -> Upstream {
        Upstream::Static(StaticDir { directory, strip_path: None })
    }

    /// 挂载在前缀下的静态目录：请求路径先去掉 ``strip_path`` 再映射到 ``directory``。
    pub fn static_mounted(directory: PathBuf, strip_path: String) -> Upstream {
        Upstream::Static(StaticDir { directory, strip_path: Some(strip_path) })
    }

    /// 远程集群，并指定转发时如何处理 Host 头。
    pub fn remote_with(nodes: Vec<Node>, pass_host: PassHost, upstream_host: Option<String>) -> Upstream {
        Upstream::Remote(RemoteCluster { nodes, pass_host, upstream_host, ..Default::default() })
    }

    /// 包装一个 Python 可调用对象，例如配置中 `Upstream.local(handler=fn)` 给出的函数。
    pub fn local(handler: PyCallable) -> Upstream {
        Upstream::Local(LocalHandler { handler: Arc::new(handler), websocket: false })
    }

    /// WebSocket 路由的 handler：``@app.websocket(path)``。
    pub fn websocket(handler: PyCallable) -> Upstream {
        Upstream::Local(LocalHandler { handler: Arc::new(handler), websocket: true })
    }
}

#[derive(Clone)]
pub struct Node {
    /// `host:port`。
    pub addr: String,
    pub weight: u32,
    /// 数值越大越优先；默认 0。高优先级的节点全部不可用时才使用低优先级的。
    pub priority: i32,
}

impl Node {
    pub fn new(addr: impl Into<String>) -> Node {
        Node { addr: addr.into(), weight: 1, priority: 0 }
    }

    pub fn weight(mut self, w: u32) -> Node {
        self.weight = w;
        self
    }

    pub fn priority(mut self, p: i32) -> Node {
        self.priority = p;
        self
    }
}

/// 转发时如何设置 Host 头，语义与 APISIX 一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassHost {
    /// 透传客户端发来的 Host。
    Pass,
    /// 使用节点的地址。
    Node,
    /// 改写为 `upstream_host` 指定的值。
    Rewrite,
}

#[derive(Clone)]
pub struct RemoteCluster {
    pub nodes: Vec<Node>,
    pub pass_host: PassHost,
    pub upstream_host: Option<String>,
    /// 上游连接与读取的超时，单位秒。
    pub timeout_secs: u64,
    /// 组内轮询的当前位置。
    cursor: Arc<Mutex<usize>>,
}

impl Default for RemoteCluster {
    fn default() -> Self {
        RemoteCluster {
            nodes: Vec::new(),
            pass_host: PassHost::Pass,
            upstream_host: None,
            timeout_secs: 60,
            cursor: Arc::new(Mutex::new(0)),
        }
    }
}

impl RemoteCluster {
    /// 从最高优先级的节点组开始逐组尝试，取第一个有可用节点的组，再在组内轮询。
    /// 阶段 1 不做健康检查；`unavailable` 由调用方传入，用于让失败的节点暂时退出选择。
    pub fn pick(&self, unavailable: &[String]) -> Option<&Node> {
        let mut priorities: Vec<i32> = self.nodes.iter().map(|n| n.priority).collect();
        priorities.sort_unstable();
        priorities.dedup();
        for p in priorities.into_iter().rev() {
            let group: Vec<&Node> = self
                .nodes
                .iter()
                .filter(|n| n.priority == p && n.weight > 0 && !unavailable.contains(&n.addr))
                .collect();
            if group.is_empty() {
                continue;
            }
            let mut cursor = self.cursor.lock().unwrap();
            let idx = *cursor % group.len();
            *cursor = (*cursor + 1) % group.len();
            return group.get(idx).copied();
        }
        None
    }
}

pub struct LocalHandler {
    pub handler: Arc<PyCallable>,
    /// ``@app.websocket(path)`` 的路由：handler 接收 ``WebSocket`` 对象，连接升级后由引擎驱动，不走普通分发。
    pub websocket: bool,
}

/// 跨源资源共享配置，与 tower-http `CorsLayer` 的构造参数对应。
#[derive(Clone, Debug)]
pub struct Cors {
    pub allow_origins: Vec<String>,
    pub allow_methods: Vec<String>,
    pub allow_headers: Vec<String>,
    pub allow_credentials: bool,
    pub expose_headers: Vec<String>,
    pub max_age: Option<u64>,
}

/// Host 头校验配置：``App(trusted_hosts=TrustedHostLayer(allowed_hosts=[...]))``。
/// ``"*"`` 允许全部；``*.example.com`` 只匹配一级子域名；不匹配返回 400。
#[derive(Clone, Debug)]
pub struct TrustedHosts {
    pub allowed_hosts: Vec<String>,
}

/// 响应压缩配置：``App(compress=True)`` / ``CompressionLayer(minimum_size=..., compresslevel=...)``。
/// 压缩在 Rust 侧由 tower-http 的 CompressionLayer 完成，按 Accept-Encoding 协商。
#[derive(Clone, Copy, Debug)]
pub struct Compression {
    /// 小于这个字节数的响应不压缩（默认 500，与 Starlette 的 CompressionLayer 一致）。
    pub minimum_size: u16,
    /// 压缩级别 1-9：1-3 最快，4-6 默认，7-9 最高压缩率（tower-http 只暴露三档）。
    pub compresslevel: i32,
}

/// 一份完整的拓扑快照，由 PyroxService 用 ArcSwap 持有。
///
/// 路由匹配完全交给 Axum：[`PyroxService::replace`] 把每条路由注册到 Axum 的 `Router` 上，
/// 路径语法、参数提取、优先级都遵循 Axum 的规则。pyrox 不自己匹配路由，
/// 只在 Axum 匹配到某条路由之后，按 route_id 找到对应的 [`Service`] 做负载均衡与分发。
#[derive(Clone, Default)]
pub struct Topology {
    pub routes: Vec<Route>,
    /// 全局过滤器，对所有路由生效，在 Service 与 Route 的过滤器之前执行。
    pub global_filters: Vec<Filter>,
    /// 响应压缩；None 时不开。
    pub compress: Option<Compression>,
    /// 跨源资源共享配置：``App(cors=CorsLayer(...))``；由 tower-http 的 CorsLayer 执行。
    pub cors: Option<Cors>,
    /// HTTP → HTTPS 301 重定向：``App(https_redirect=HTTPSRedirectLayer())``；挂在路由器最外层。
    pub https_redirect: bool,
    /// Host 头校验：``App(trusted_hosts=TrustedHostLayer(...))``；None 时不开。
    pub trusted_hosts: Option<TrustedHosts>,
}

impl Topology {
    pub fn new(routes: Vec<Route>) -> Topology {
        Topology { routes, global_filters: Vec::new(), compress: None, cors: None, https_redirect: false, trusted_hosts: None }
    }

    pub fn with_global_filters(mut self, filters: Vec<Filter>) -> Topology {
        self.global_filters = filters;
        self
    }

    pub fn with_compression(mut self, compression: Option<Compression>) -> Topology {
        self.compress = compression;
        self
    }

    pub fn with_cors(mut self, cors: Option<Cors>) -> Topology {
        self.cors = cors;
        self
    }

    pub fn with_https_redirect(mut self, enabled: bool) -> Topology {
        self.https_redirect = enabled;
        self
    }

    pub fn with_trusted_hosts(mut self, trusted_hosts: Option<TrustedHosts>) -> Topology {
        self.trusted_hosts = trusted_hosts;
        self
    }

    /// 按 id 查找路由，供 PyroxService 在 Axum 匹配后定位。
    pub fn route(&self, id: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.id == id)
    }

    /// Python 声明的路径 → Axum 0.8 的路径：`/*` 结尾的通配转为 `{*rest}`，`{name}` 原样保留。
    pub fn axum_path(path: &str) -> String {
        match path.strip_suffix('*') {
            Some(prefix) => {
                let prefix = prefix.trim_end_matches('/');
                if prefix.is_empty() { "/{*rest}".to_string() } else { format!("{prefix}/{{*rest}}") }
            }
            None => path.to_string(),
        }
    }
}

/// Axum 匹配到的路由 id，由 handler 写入 request extensions，PyroxService 读取。
#[derive(Clone, Debug)]
pub struct MatchedRoute(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_suffix_becomes_axum_rest_param() {
        assert_eq!(Topology::axum_path("/api/goods/*"), "/api/goods/{*rest}");
        assert_eq!(Topology::axum_path("/*"), "/{*rest}");
        assert_eq!(Topology::axum_path("/api/goods"), "/api/goods");
        assert_eq!(Topology::axum_path("/users/{id}"), "/users/{id}");
    }

    /// Axum 的前缀树保证更具体的路径优先，与声明顺序无关。
    /// 这里直接用 matchit（Axum 的路由树）验证路径转换后的语义。
    #[test]
    fn specific_route_beats_wildcard_regardless_of_order() {
        let routes = vec![
            Route { id: "wild".into(), paths: vec!["/*".into()], methods: vec![], priority: 0, service: Arc::new(Service::anonymous()), filters: vec![], status_code: 200, response_validator: None },
            Route { id: "exact".into(), paths: vec!["/api/goods".into()], methods: vec![], priority: 0, service: Arc::new(Service::anonymous()), filters: vec![], status_code: 200, response_validator: None },
            Route { id: "detail".into(), paths: vec!["/api/goods/{code}".into()], methods: vec![], priority: 0, service: Arc::new(Service::anonymous()), filters: vec![], status_code: 200, response_validator: None },
        ];
        let mut tree = matchit::Router::new();
        for r in &routes {
            for p in &r.paths {
                tree.insert(Topology::axum_path(p), r.id.as_str()).unwrap();
            }
        }
        assert_eq!(tree.at("/api/goods").map(|m| *m.value).ok(), Some("exact"));
        assert_eq!(tree.at("/api/goods/A001").map(|m| *m.value).ok(), Some("detail"));
        assert_eq!(tree.at("/assets/app.js").map(|m| *m.value).ok(), Some("wild"));
    }

    #[test]
    fn smooth_weighted_round_robin() {
        let mk = || Upstream::remote(vec![Node::new("placeholder:80")]);
        let svc = Service::new("s").target(mk(), 80).target(mk(), 20).build();
        let mut counts = [0usize; 2];
        for _ in 0..100 {
            let picked = svc.pick().unwrap() as *const WeightedTarget;
            let idx = svc.targets.iter().position(|t| std::ptr::eq(t, picked)).unwrap();
            counts[idx] += 1;
        }
        assert_eq!(counts, [80, 20]);
    }
}
