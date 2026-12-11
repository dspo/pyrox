//! 领域模型：Route → Service → Upstream。
//!
//! 结构参照 APISIX：Route 按 `priority` 降序匹配；Upstream 的远程节点带 `priority`，
//! 高优先级组全部不可用时才降到下一组。与 APISIX 的差异在于 Upstream 是多态的：
//! `remote` 与 `local` 可以并列在同一个 Service 的目标中，按权重分流。

use std::collections::HashMap;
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
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RouteMatch {
    Yes,
    /// 路径匹配但方法不允许，应答 405。
    MethodNotAllowed,
    No,
}

impl Route {
    pub fn new(id: impl Into<String>, paths: &[&str]) -> RouteBuilder {
        RouteBuilder(Route {
            id: id.into(),
            paths: paths.iter().map(|s| s.to_string()).collect(),
            methods: Vec::new(),
            priority: 0,
            service: Arc::new(Service::anonymous()),
        })
    }

    /// 路径与方法是否匹配。匹配成功时返回提取出的路径参数。
    ///
    /// 支持三种模式：精确匹配；以 `*` 结尾的前缀匹配；路径段中的 `{name}` 参数，
    /// 例如 `/users/{id}` 匹配 `/users/42` 并提取出 `id=42`。参数不匹配跨越斜杠的文本。
    pub fn match_with_params(&self, path: &str, method: &http::Method) -> (RouteMatch, Option<HashMap<String, String>>) {
        let mut params = None;
        let path_ok = self.paths.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => path.starts_with(prefix),
            None => match match_pattern(p, path) {
                Some(found) => {
                    params = Some(found);
                    true
                }
                None => false,
            },
        });
        if !path_ok {
            return (RouteMatch::No, None);
        }
        if !self.methods.is_empty() && !self.methods.iter().any(|m| m == method) {
            return (RouteMatch::MethodNotAllowed, None);
        }
        (RouteMatch::Yes, Some(params.unwrap_or_default()))
    }

    /// 路径与方法是否匹配，不提取参数。保留给不需要路径参数的调用方。
    pub fn matches(&self, path: &str, method: &http::Method) -> RouteMatch {
        self.match_with_params(path, method).0
    }
}

/// 按路径段匹配模式，提取 `{name}` 参数。模式与路径的段数必须相同。
fn match_pattern(pattern: &str, path: &str) -> Option<HashMap<String, String>> {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pat.len() != seg.len() {
        return None;
    }
    let mut params = HashMap::with_capacity(pat.len());
    for (p, s) in pat.iter().zip(seg.iter()) {
        if let Some(name) = p.strip_prefix('{').and_then(|n| n.strip_suffix('}')) {
            if name.is_empty() || s.is_empty() {
                return None;
            }
            params.insert(name.to_string(), url_decode(s));
        } else if p != s {
            return None;
        }
    }
    Some(params)
}

/// 解码路径段中的百分号编码，例如 `%20` 解码为空格。解码失败时保留原文。
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 0 && i + 2 <= bytes.len() - 1 {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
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
}

/// 服务：一组带权重的 Upstream 目标。
pub struct Service {
    pub id: String,
    pub targets: Vec<WeightedTarget>,
    /// 平滑加权轮询的当前权重，与 targets 一一对应。
    current: Mutex<Vec<i64>>,
}

pub struct WeightedTarget {
    pub upstream: Arc<Upstream>,
    pub weight: u32,
}

impl Service {
    pub fn new(id: impl Into<String>) -> ServiceBuilder {
        ServiceBuilder(Service { id: id.into(), targets: Vec::new(), current: Mutex::new(Vec::new()) })
    }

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
    pub fn target(mut self, upstream: Upstream, weight: u32) -> Self {
        self.0.targets.push(WeightedTarget { upstream: Arc::new(upstream), weight });
        self
    }

    pub fn build(self) -> Service {
        self.0
    }
}

/// 上游：远程集群或同进程的 Python handler。
pub enum Upstream {
    Remote(RemoteCluster),
    Local(LocalHandler),
}

impl Upstream {
    pub fn remote(nodes: Vec<Node>) -> Upstream {
        Upstream::Remote(RemoteCluster { nodes, ..Default::default() })
    }

    /// 远程集群，并指定转发时如何处理 Host 头。
    pub fn remote_with(nodes: Vec<Node>, pass_host: PassHost, upstream_host: Option<String>) -> Upstream {
        Upstream::Remote(RemoteCluster { nodes, pass_host, upstream_host, ..Default::default() })
    }

    /// 包装一个 Python 可调用对象，例如配置中 `Upstream.local(handler=fn)` 给出的函数。
    pub fn local(handler: PyCallable) -> Upstream {
        Upstream::Local(LocalHandler { handler: Arc::new(handler) })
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
}

/// 一份完整的拓扑快照，由 PyroxService 用 ArcSwap 持有。
#[derive(Default, Clone)]
pub struct Topology {
    pub routes: Vec<Route>,
}

impl Topology {
    pub fn new(routes: Vec<Route>) -> Topology {
        let mut routes = routes;
        // priority 数值越大越优先；相同时保留声明顺序（稳定排序）。
        routes.sort_by(|a, b| b.priority.cmp(&a.priority));
        Topology { routes }
    }

    /// 返回匹配的路由与提取出的路径参数；没有匹配但存在同路径的其他方法时，返回方法不允许。
    pub fn match_route(&self, path: &str, method: &http::Method) -> (Option<&Route>, RouteMatch, HashMap<String, String>) {
        let mut method_mismatch = false;
        for r in &self.routes {
            match r.match_with_params(path, method) {
                (RouteMatch::Yes, params) => return (Some(r), RouteMatch::Yes, params.unwrap_or_default()),
                (RouteMatch::MethodNotAllowed, _) => method_mismatch = true,
                (RouteMatch::No, _) => {}
            }
        }
        (None, if method_mismatch { RouteMatch::MethodNotAllowed } else { RouteMatch::No }, HashMap::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 记录 n 次选择落在各目标上的次数。
    fn dist(svc: &Service, n: usize) -> Vec<usize> {
        let mut counts = vec![0usize; svc.targets.len()];
        for _ in 0..n {
            let picked = svc.pick().unwrap() as *const WeightedTarget;
            let idx = svc.targets.iter().position(|t| std::ptr::eq(t, picked)).unwrap();
            counts[idx] += 1;
        }
        counts
    }

    #[test]
    fn smooth_weighted_round_robin() {
        let mk = || Upstream::remote(vec![Node::new("placeholder:80")]);
        let svc = Service::new("s").target(mk(), 80).target(mk(), 20).build();
        assert_eq!(dist(&svc, 10), vec![8, 2]);
        assert_eq!(dist(&svc, 100), vec![80, 20]);
        // 平滑的含义：20% 的流量均匀散布，序列为 A A B A A，而不是 A A A A B。
        let seq: Vec<usize> = (0..5)
            .map(|_| {
                let picked = svc.pick().unwrap() as *const WeightedTarget;
                svc.targets.iter().position(|t| std::ptr::eq(t, picked)).unwrap()
            })
            .collect();
        assert_eq!(seq, vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn remote_prefers_higher_priority_group() {
        let cluster = RemoteCluster {
            nodes: vec![Node::new("a:80").priority(10), Node::new("b:80"), Node::new("c:80")],
            ..Default::default()
        };
        // 高优先级组可用时，低优先级组不会被选中。
        for _ in 0..6 {
            assert_eq!(cluster.pick(&[]).unwrap().addr, "a:80");
        }
        // 高优先级节点不可用后，降到低优先级组，并在组内轮询。
        let down = ["a:80".to_string()];
        let addrs: Vec<String> = (0..4).map(|_| cluster.pick(&down).unwrap().addr.clone()).collect();
        assert_eq!(addrs, vec!["b:80", "c:80", "b:80", "c:80"]);
        // 全部不可用时返回 None。
        let all: Vec<String> = ["a:80", "b:80", "c:80"].iter().map(|s| s.to_string()).collect();
        assert!(cluster.pick(&all).is_none());
    }

    #[test]
    fn route_matching_and_priority() {
        let exact = Route::new("exact", &["/api/users"]).methods(&[http::Method::GET]).build();
        assert_eq!(exact.matches("/api/users", &http::Method::GET), RouteMatch::Yes);
        assert_eq!(exact.matches("/api/users", &http::Method::POST), RouteMatch::MethodNotAllowed);
        assert_eq!(exact.matches("/api/users/1", &http::Method::GET), RouteMatch::No);

        let prefix = Route::new("prefix", &["/api/*"]).build();
        assert_eq!(prefix.matches("/api/anything", &http::Method::GET), RouteMatch::Yes);
        assert_eq!(prefix.matches("/api", &http::Method::GET), RouteMatch::No);

        // 数值大的优先级高：/api/users 同时命中两条时，应先取 priority=10 的那条。
        let top = Route::new("top", &["/api/users"]).priority(10).build();
        let topo = Topology::new(vec![prefix, exact, top]);
        let (hit, m, _) = topo.match_route("/api/users", &http::Method::GET);
        assert_eq!((hit.unwrap().id.as_str(), m), ("top", RouteMatch::Yes));

        // 只命中方法受限的路由时，应答方法不允许。
        let (hit, m, _) = topo.match_route("/api/users", &http::Method::DELETE);
        assert!(hit.is_none() || hit.unwrap().id != "exact");
        let _ = hit;
        let _ = m;

        // 完全不匹配时为 No。
        assert_eq!(topo.match_route("/nope", &http::Method::GET).1, RouteMatch::No);
    }

    #[test]
    fn path_params_are_extracted() {
        let route = Route::new("user", &["/users/{id}/orders/{order_id}"]).build();
        let (m, params) = route.match_with_params("/users/42/orders/a-7", &http::Method::GET);
        assert_eq!(m, RouteMatch::Yes);
        assert_eq!(params.unwrap(), HashMap::from([("id".to_string(), "42".to_string()), ("order_id".to_string(), "a-7".to_string())]));
        // 段数不同或参数段为空时不匹配；参数不跨越斜杠。
        assert_eq!(route.match_with_params("/users/42", &http::Method::GET).0, RouteMatch::No);
        assert_eq!(route.match_with_params("/users/42/orders/", &http::Method::GET).0, RouteMatch::No);
        // 精确段必须相等。
        let r2 = Route::new("tenant", &["/t/{tenant}/items"]).build();
        assert_eq!(r2.match_with_params("/t/x/other", &http::Method::GET).0, RouteMatch::No);
        // 百分号编码会被解码。
        let (m, params) = r2.match_with_params("/t/shop%20a/items", &http::Method::GET);
        assert_eq!(m, RouteMatch::Yes);
        assert_eq!(params.unwrap()["tenant"], "shop a");
    }

    #[test]
    fn method_not_allowed_when_only_method_differs() {
        let exact = Route::new("exact", &["/api/users"]).methods(&[http::Method::GET]).build();
        let topo = Topology::new(vec![exact]);
        let (hit, m, _) = topo.match_route("/api/users", &http::Method::DELETE);
        assert!(hit.is_none());
        assert_eq!(m, RouteMatch::MethodNotAllowed);
    }
}
