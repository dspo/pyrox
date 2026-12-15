# Pyrox 架构设计方案（RFC 合并定稿）

> 状态：定稿。本文是 Pyrox 唯一的架构文档，已并入全部评审意见与实现中验证的结论。

## 0. 相对原稿的变更摘要

| 主题 | 原稿 | 本稿 | 原因 |
|---|---|---|---|
| 进程入口 | v2 为 bin / whl 双模，v3 废除 whl，决议 D 恢复双模 | 双模并行：`-t bin` 与 `-t whl` 运行同一个 Rust 引擎 | 两种场景的制品渠道不同；入口差异收敛为一组编译特性 |
| 工程形态 | v1 零 Cargo + eject-native；v2 始终带 Cargo 外壳；v3 移除 lib.rs | 默认生成纯 Python 工程（无 `Cargo.toml`，本机不需要 Rust）；含 Rust 源码的工程必须是双栖工程（含 `Cargo.toml`，本机必须有 Rust 工具链）；`pyrox add-rust` 单向升级。两种工程都能产出 bin 与 whl 两种制品 | 项目内只要有 Rust 源码就必须有 `Cargo.toml`；没有 Rust 源码的工程保持零 Rust |
| Rust 插件分发 | `pyrox add-plugin` 下载 `.whl` 热插入宿主；另有 eject-native、`-t bundle` | 全部废除。SDK 只能编译进制品；SDK 的开发 `.whl` 只用于 IDE 补全与单测；工具链为 `new-plugin` / `stubgen` / `publish-plugin` | Rust 无稳定 ABI |
| SDK 接入机制 | v3 使用 `append_to_inittab!` | 引擎在内存中实例化 SDK 模块，并安装优先于 `sys.path` 的导入查找器；两种入口共用 | inittab 只能在解释器初始化前调用，在 whl 形态下不可用 |
| 信号处理 | 未涉及 | 引擎接管后统一拥有 SIGTERM / SIGINT；每次影子加载后校验 | Python 与业务依赖都可能覆盖处理器 |
| 零拷贝 | 泛化为"零拷贝代理 / 缓冲区指针" | 限定为 CPU bytes：`Bytes` ↔ `memoryview` / NumPy / torch CPU tensor | GPU 路径必然有一次主机到设备的拷贝 |
| GIL 表述 | "GIL 100% 释放" | 仅在 await 挂起与 Rust 调用期间释放；纯 Python CPU 逻辑串行 | 如实描述性能边界 |
| 单文件二进制 | PyOxidizer | 删除，改为宿主动态链接 libpython 并显式初始化解释器 | PyOxidizer 已进入维护模式 |
| 度量措辞 | 纳秒级 / 20ms / 秒级 / SIMD JWT | 改为可验证的描述 | 避免评审时被质疑 |
| 命名 | `aether-core`、`Pyrox`、`pyrox` 混用 | 统一 `pyrox`（Python 包名小写）、`pyrox-core`（Rust crate） | — |
| 领域模型字段 | 三层模型只定义了职责 | 字段参照 APISIX：Route 的 `paths`、`methods`、`priority`；Upstream 节点的 `priority`；`pass_host` 三种模式 | 成熟网关的既有实践，避免重复设计 |
| 迁移路径 | 只描述从零创建的两种工程 | 三种工程形态：纯 Axum、混合、纯 Python；相邻形态之间可以双向渐进迁移，每一步都可运行、可停顿 | 既有 Axum 项目与既有 Python 项目都要能逐步接入，而不是推倒重来 |

## 1. 定位

构建"网关与业务合一"的可编程引擎：Rust 宿主承担接入、路由、过滤、转发与重计算；嵌入式 CPython 承担业务逻辑与拓扑配置，完整兼容 CPython 生态（PyTorch、LangChain、Pydantic 等）。

要消除的痛点：网关层（Kong / APISIX + Lua）与业务层（FastAPI）割裂、跨进程序列化开销、YAML 配置膨胀、纯 Python 高并发与重计算瓶颈。

接入方式：Pyrox 不要求项目推倒重来。既有的 Axum 项目和既有的 Python 项目都可以逐步接入，在纯 Axum、混合、纯 Python 三种形态之间渐进迁移（见 2.5 与 6.1）。

技术栈：

- 宿主：Rust（Tokio + Hyper + Axum + Tower + Reqwest + ArcSwap + DashMap）
- 脚本运行时：嵌入式 CPython，每个制品绑定一个 minor 版本，建议不低于 3.12（PyO3 + pyo3-async-runtimes + pyo3-stub-gen）
- 工具链：uv + maturin + pyrox CLI（Rust 编写，可经 cargo 或 wheel 安装）

Rust 侧分为两层，各自是一个 crate：

| crate | 职责 | 依赖 |
|---|---|---|
| `pyrox-rt`（运行时） | CPython 的生命周期、事件循环的驱动与任务提交、Python 可调用对象的调用桥接、项目模块的缓存清理与重新导入 | 只依赖 Tokio 与 PyO3，不依赖任何 Web 框架 |
| `pyrox-core`（网关与 Web 框架） | HTTP 接入、路由拓扑、过滤器、上游转发、`Request` 对象、链路追踪、SDK 的登记、两种入口形态 | 依赖 `pyrox-rt`，以及 Axum、Hyper、Tower |

仓库布局：

```
pyrox/
├── pyrox-rs/               # Cargo workspace，管理 pyrox-rt、pyrox-core、pyrox-cli
├── pyrox-py/               # Python 包：配置描述符、参数绑定、追踪辅助
├── spike/                  # 阶段 0 的验证代码，后续并入测试后移除
└── rfc-pyrox.md
```

业务工程依赖 `pyrox-core`，不直接使用 `pyrox-rt`。分层的目的是让运行时可以被 Axum 之外的宿主复用，例如 gRPC 服务、后台任务或桌面应用，同时让运行时的测试不需要启动 HTTP 服务器。两层的接口见 6.7 节。

双轨分工：

- 内核与专家组（约 10%）：维护宿主引擎；针对热点（向量检索、敏感词过滤、验签、二进制协议解包）编写 Rust 算子与过滤器。
- 业务应用组（约 90%）：用 Python 编写拓扑配置、拦截钩子与业务 handler；纯 Python 工程的开发者本机不安装 Rust 工具链，修改 `.py` 保存即生效。

## 2. 核心决议

### 2.1 单进程多线程

- 一个 Pyrox 实例就是一个进程：一个 Tokio 多线程运行时，一个嵌入式 CPython，没有外部 python 子进程。不派生多 Worker，不使用跨进程共享内存。
- 限流计数、本地缓存、路由快照、模型句柄等状态通过 `Arc<T>` 与 `DashMap` 在进程内共享。
- 单机算力不足时由 Kubernetes HPA 水平扩容，遵循 1 Process = 1 Container。

### 2.2 Rust 引擎是唯一的运行时核心，两种入口形态

两种入口运行的是同一个引擎，差异只在进程入口与一组编译特性：

- `-t bin`：原生 Rust 二进制是进程入口（PID 1），动态链接 libpython，在本进程地址空间内初始化 CPython。推荐用于网关与基础设施场景：进程树是纯原生二进制，启动最快，支持外挂 ConfigMap 路径。双栖工程的二进制由本工程编译；纯 Python 工程使用内核组预编译的宿主二进制（引擎与内置 SDK），不涉及编译。两种工程的二进制在运行时都需要 `.venv` 提供 libpython 与业务依赖。
- `-t whl`：标准 Python 扩展包。双栖工程的制品是本工程的 wheel（入口 `python -m myserver`）；纯 Python 工程直接使用预编译的 `pyrox-core` wheel（入口 `python -m pyrox`）。导入后调用引擎的 `serve()`，控制权立即移交 Rust 引擎；排空在途请求后由引擎直接退出进程，不把控制权交回解释器做收尾。推荐用于已有 uv 制品流水线的纯 Web 业务与重 AI 生态场景。
- whl 形态开启 `pyo3/extension-module`；bin 形态开启 `pyo3/auto-initialize` 以链接 libpython，解释器仍由宿主显式配置 `PyConfig` 初始化。两者由双栖工程的 Cargo feature 控制。业务代码与 SDK 源码在两种形态下完全相同。
- Rust 代码进入引擎的唯一方式是编译期链接。引擎不在运行时加载 Rust 编写的插件动态库。

**信号处理与优雅停机**（两种入口都必须遵守）：

1. 启动顺序固定：初始化 CPython → 注册引擎的 SIGTERM / SIGINT 处理器 → 加载业务模块 → 重新注册引擎的处理器 → 开始服务。Python 的 `_signal` 模块在解释器初始化时就已安装自己的 SIGINT 处理器，不需要等到导入 asyncio；后注册者生效，所以引擎的处理器必须在解释器初始化之后注册。
2. 收到信号后：停止接受新连接 → 排空在途请求（上限与 Kubernetes `terminationGracePeriodSeconds` 对齐，默认 30 秒）→ 执行 `on_shutdown` 钩子 → 退出进程。开发模式下第二次 Ctrl+C 立即退出。
3. 每次影子加载完成后，引擎重新注册自己的 SIGTERM / SIGINT 处理器，而不是检查处理器是否被覆盖。原因有两点：Python 侧的 `signal.getsignal` 看不到 Rust 注册的处理器，无法据此检查；而业务代码一旦在运行时调用 `signal.signal`，引擎的处理器就会被覆盖，之后进程不再响应停止信号。因此业务代码不得注册这两个信号的处理器（见第 9 节）。
4. 加载业务模块（包括影子加载）必须在事件循环线程上执行，不能在 Tokio 的工作线程上直接执行。`signal.signal` 只允许在主线程调用，在工作线程上导入会调用它的业务依赖会直接报错。
5. 加入 `sys.path` 的路径必须是绝对路径。whl 形态下项目目录往往以相对路径传入，解释器的工作目录又可能与项目目录不同，用相对路径会导致配置模块找不到。

### 2.3 统一领域模型

Route → Service → Upstream 三层。字段设计参照 APISIX，与它的差异是 Upstream 为多态：

1. Route：请求匹配规则，只指向一个 Service。
   - `paths`：精确匹配，以 `*` 结尾时为前缀匹配。
   - `methods`：可选，为空表示全部允许；路径匹配但方法不允许时应答 405。
   - `priority`：可选，数值越大越优先，相同时按声明顺序。
   - 目标可以是已有的 Service，也可以内联一个 Upstream，后者由框架生成匿名的 Service。
2. Service：绑定过滤器管线，并把流量按权重分发到一个或多个 Upstream。目标之间采用平滑加权轮询，80:20 的权重会以均匀的节奏分布，而不是集中在一段。
3. Upstream 多态：
   - `Upstream.remote(...)`：远程集群，经 Hyper 连接池转发。节点带 `priority`，从最高优先级的节点组开始尝试，该组全部不可用时才降到下一组，组内轮询。`pass_host` 决定转发时的 `Host` 头：`pass` 透传客户端的值，`node` 使用节点地址，`rewrite` 改写为指定值。
   - `Upstream.local(fn)`：同进程 Python handler，经 PyO3 在内存中调用。
4. 节点不可用的判定：连接失败与超时视为节点不可用，触发向下一个优先级组转移；上游返回的状态码原样透传，包括 5xx，因为那是上游应用的错误而不是节点故障。

语法糖：`@app.post("/path", filters=[...])` 在加载期展开为匿名的 Route → Service → Upstream.local。

收益：引擎不区分"转发"与"本地接口"；远程微服务与本地 Python 函数之间可以做按权重的灰度切流与故障降级，监控指标统一。

### 2.4 GIL 的真实边界（性能承诺）

- 请求仅经过 Rust 过滤器或转发时不进入 Python，不涉及 GIL。
- 进入 Python 后，GIL 在两种时刻释放：协程 `await` 挂起期间；调用 Rust 算子期间。两个 `await` 之间的纯 Python 代码在 GIL 上串行。

由此得出：

- I/O 密集型 handler（数据库、HTTP、模型调用）由 asyncio 并发承载，表现与原生 asyncio 服务一致。
- CPU 密集型 Python 逻辑是单核瓶颈，必须下沉为批量 Rust 算子。
- Python 3.13 free-threading 尚未被 PyTorch 等主要库支持，暂不纳入设计。

### 2.5 三种工程形态与渐进迁移

Pyrox 项目有三种形态，相邻形态之间可以双向迁移：

| 形态 | Rust 侧 | Python 侧 | 对应工程 |
|---|---|---|---|
| 纯 Axum | 现有路由与中间件，不含 Pyrox | 无 | 既有 Axum 项目 |
| 混合 | 现有路由保留为静态路由；Pyrox 动态子框架挂载其上 | 声明式拓扑与 handler | 双栖工程 |
| 纯 Python | 仅预编译的引擎与内置 SDK | 全部业务 | 纯 Python 工程 |

迁移在两个方向上进行，每一步之后项目都可以正常运行和发布，可以随时停下：

- 纯 Axum → 混合：在现有 `Router` 上挂载 Pyrox 动态子框架，新增的路由可以用 Python 编写，已有路由不动。
- 混合 → 纯 Axum：把 Python 路由逐个改写为 Rust 路由，全部迁完后移除子框架与 Python 依赖。
- 纯 Python → 混合：为项目加入 Cargo 外壳，新增的原生路由、中间件和算子用 Rust 编写，已有 Python 代码不动。
- 混合 → 纯 Python：把 Rust 侧的路由逐个改写为 Python 声明，全部迁完后移除 Cargo 外壳，改用预编译的引擎。

两个方向的取舍依据是 2.4 节的 GIL 边界：性能敏感或逻辑固定的部分适合放在 Rust 侧，需要频繁修改的部分适合放在 Python 侧。

## 3. 系统架构

混合形态下，请求依次经过两层。这个两层结构是渐进迁移的基础：外层是普通的 Axum 应用，内层是可以整体替换的 Pyrox 子框架。

```
入口：./myserver（-t bin）
  或 python -m myserver（双栖工程 -t whl）
  或 python -m pyrox（纯 Python 工程）
                │
                ▼
最外层：全局 Tower 中间件（OpenTelemetry 追踪、访问日志、全局超时、TLS）
                │
                ▼
第一层：原生 Axum 静态路由（/health、指标端点，以及项目已有的 Rust 路由）
                │  未命中任何静态路由
                ▼  fallback_service
第二层：Pyrox 动态子框架（一个 Tower Service，由 ArcSwap 持有其拓扑快照）
  1. 匹配 Python 声明的拓扑：Route → Service
  2. 执行 Rust 过滤器管线（限流 → 鉴权 → 敏感词过滤 → 注入只读上下文），拦截直接返回
  3. 负载均衡后分发：
          Upstream.remote ──> 远程集群（Hyper 连接池）
          Upstream.local  ──> 嵌入式 CPython（async handler、Rust 算子、完整 CPython 生态）
```

- 第一层启动时构建一次，不参与热更新。社区现成的 Axum 与 Tower 组件（gRPC、WebSocket、各类中间件）可以直接在这一层使用，Pyrox 不需要为它们提供封装。
- 第一层的路由通过 `Engine::static_route` 加入，Python 服务是它们的 fallback。axum 的 `fallback_service` 是替换语义：调用方在 `static_route` 中自带的 fallback 会被静默覆盖，`ServeDir` 一类的目录服务因此不会生效。提供静态文件时使用 `Engine::static_dir`，它把目录中的文件注册为显式路由，未命中的路径才能落到 Python。
- 热更新只替换第二层的拓扑快照。外层中间件与静态路由不受影响。
- 纯 Python 工程使用预编译的引擎，它的第一层只包含引擎内置的基础路由，其余请求全部进入第二层。

## 4. 核心机制

### 4.1 请求生命周期与过滤器

#### 定位：与 APISIX 同构

pyrox 对 Axum 而言是一个 handler。Axum 负责 HTTP 解析与 Tower Service 的骨架；路由匹配交给 Axum 的 Router（Python 声明的每条路由在加载期注册到 Router 上，路径语法、参数提取、优先级都遵循 Axum 的规则）；匹配之后的处理由 pyrox 的调度器按固定的生命周期推进。这与 APISIX 的结构相同：OpenResty 提供 phase 钩子，APISIX 在每个 phase 中按优先级遍历插件。

路由匹配之后，请求依次经过以下阶段。每个阶段上可以挂任意多个过滤器，它们按优先级从高到低执行。

| 阶段 | 时机 | 典型用途 | 可否结束请求 |
|---|---|---|---|
| `rewrite` | 路由匹配后最早 | 认证、改写 URI 与上下文变量 | 是 |
| `access` | 转发或调用 handler 之前 | 访问控制、限流 | 是 |
| `balancer` | 选择上游节点时 | 自定义负载均衡 | 否 |
| `header_filter` | 收到上游响应头之后 | 增删响应头 | 否 |
| `body_filter` | 收到响应体时（分块） | 改写响应体 | 否 |
| `log` | 请求结束 | 审计、统计 | 否 |

`rewrite` 与 `access` 阶段的过滤器返回 `Response` 时，请求立即以该响应结束，后续阶段不再执行；其余阶段返回值被忽略。需要提前结束时不要抛异常，直接返回响应。`header_filter` 在 `ctx["response_headers"]` 上增删响应头（`ctx["response_status"]` 是状态码），返回 `None` 或返回 `ctx` 都可以。过滤链上有 `access` 阶段的过滤器时，路由会补注册 `OPTIONS` 方法，让 CORS 预检（`OPTIONS` + `Access-Control-Request-Method`）能到达过滤器，而不是在路由匹配时就被 Axum 以 405 拒绝。

内置过滤器 `pyrox.http.CorsLayer` 与 FastAPI 的同名同参（`allow_origins`、`allow_methods`、`allow_headers`、`allow_credentials`、`max_age`、`expose_headers`），实现为 Python 过滤器：预检请求在 `access` 阶段短路为 204 加全部 CORS 头；实际请求在 `header_filter` 阶段加 `Access-Control-Allow-Origin`（非 `*` 或带凭据时回显 `Origin` 并加 `Vary: Origin`）、`Access-Control-Allow-Credentials` 与 `Access-Control-Expose-Headers`。`allow_origins` 支持 `*`、精确 origin 与 `https://*.example.com` 形式的通配符；`allow_methods=["*"]` 与空的 `allow_headers` 表示全部允许。

#### 作用域

过滤器可以挂在 `Service` 上（一组路由共享），也可以挂在单条 `Route` 上。同一请求同时命中两者时，`Service` 上的过滤器先执行。全局过滤器挂在整个拓扑上，对所有请求生效，在 `Service` 与 `Route` 的过滤器之前执行。

#### Python 侧的表达

一个过滤器是一个类，按阶段命名方法；框架只调用存在的方法。这与 APISIX 插件同构。

```python
class AuthFilter:
    priority = 100                     # 数值大的先执行；缺省为 0

    async def rewrite(self, ctx) -> Response | None:
        """认证。返回 Response 则请求立即结束。"""
        token = ctx.headers.get("authorization")
        if not token:
            return JSONResponse({"error": "未登录"}, status_code=401)
        ctx.state["user"] = decode(token)

    async def log(self, ctx, response) -> None:
        audit.record(ctx, response)

CONFIG = GatewayConfig(
    routes=[Route(path="/api/goods", upstream=list_goods, filters=[AuditFilter()])],
    services=[Service(name="api", filters=[AuthFilter()])],
    filters=[TraceFilter()],           # 全局
)
```

`ctx` 是当前请求的上下文：`ctx.headers`、`ctx.query`、`ctx.path_params`、`ctx.method`、`ctx.path`，以及 `ctx.state`——整个请求生命周期共享的可写字典，与 APISIX 的 `api_ctx` 同构。过滤器在各阶段写入（如认证后 `ctx.state["user"] = ...`），handler 读取：签名绑定用 `user = state("user")`，`ctx: dict` 写法用 `ctx["state"]["user"]`。两者读到的是同一个对象，可以携带任意 Python 对象（数据库连接、模型实例），不需要序列化。

Rust 侧用同一个 `Py<PyDict>` 贯穿请求：它既是过滤器的 `ctx["state"]`，也是 handler 的 `REQUEST_CONTEXT`（签名绑定的依赖从中提取），每请求创建一次，随 request extensions 传递。

handler 的参数获取有三种方式，按接口形态选择：签名绑定（GET / DELETE 等参数简单、或只关心少数参数的接口，首选）；`Request` 对象（同时关心头、体、查询、客户端地址的接口）；`ctx: dict`（以表单为主的接口，少见）。

`BackgroundTasks` 由 handler 以参数注入，`add_task(fn, *args, **kwargs)` 登记的任务在 handler 返回后提交到事件循环（`asyncio.create_task`），因此响应先发出、任务随后执行；handler 抛异常时任务不会提交。任务中的异常记录到 logger，不影响响应。

依赖（`Depends(fn)`）的签名与 handler 用同一套规则编译，因此可以嵌套——依赖声明自己的依赖，也使用参数标记。同一请求中相同的依赖函数只执行一次（`use_cache=False` 关闭），结果缓存在请求上下文中。生成器函数作为依赖时是 `yield` 依赖：`yield` 之前在请求开始时执行，之后的清理代码在 handler 返回后、响应发出前逆序执行，异常路径也执行。依赖中抛 `HTTPException` 直接结束请求。

签名绑定用与 FastAPI 同名同形的参数标记声明来源与约束：`Annotated[int, Query(ge=1, le=100)]`、`Annotated[str | None, Header(alias="X-Token")]`、`Annotated[str, Body()]`、`Annotated[User, Depends(current_user)]`。参数标记（`pyrox._params.ParamMarker`）与依赖标记（`DependsMarker`）并列：依赖是完全自定义的提取函数，参数标记只改变查找位置与约束，值的类型仍来自注解。约束在加载期用 Pydantic 编译成 `TypeAdapter`，运行期只有一次 `validate_python`；违反约束抛 `ConstraintViolation`，`detail` 是 Pydantic 的错误描述。不写标记时基础类型先查路径参数再查查询参数，Pydantic 模型是请求体。

装饰器的 `status_code` 是 handler 返回字典时的默认状态码，与 FastAPI 一致；返回 `Response` 对象时以对象为准。`response_model` 声明响应的类型：加载期用 `TypeAdapter` 编译成校验函数，handler 返回字典时先校验（过滤多余字段、补默认值、转换类型）再序列化；不符合声明时返回 500，因为这是服务端的 bug 而不是客户端的错误。返回 `Response` 对象时不介入。`Form()` 从 urlencoded 或 multipart 的文本字段取值，`File()` 从 multipart 的文件部分取值（`UploadFile`，由 Rust 实现，内存中持有内容），同一 handler 内共享一次解析；handler 声明 `res: Response` 参数时注入空对象，设置的头与状态码在返回字典时合并到响应。依赖或过滤器需要主动结束时抛 `HTTPException(401, {"error": "未登录"})`（旧名 `HTTPError` 保留为别名），框架转为对应状态码，响应体为 `{"error": ..., "detail": ...}`：`error` 是稳定的错误码，`detail` 是人类可读的信息。这与 FastAPI 的 `{"detail": ...}` 不同，保留 `error` 是为了让调用方按错误码分支。

查询参数可以是多值的：注解为 `list[T]`（或 `tuple` / `set`，可带 `| None`）时，从 `req.query_list` 取出全部同名值（`?tags=a&tags=b` -> `["a", "b"]`），整表交给 Pydantic 校验器转换元素类型，`min_length` 之类的约束作用于元素个数；`Query()` 标记可以省略，`tags: list[str] = []` 与 `Annotated[list[str], Query()] = []` 行为相同（写了 `Path()` 等其他标记时来源由标记决定）。`req.query`（以及 `ctx["query"]`）对同名参数仍只保留一个值；`req.query_list` 与 `ctx["query_list"]` 保留重复的键。

`Request` 还提供 `req.url`（`http://host/path?query`）与 `req.base_url`（`http://host/`）：host 取 `Host` 头，缺失时（HTTP/2）取 URI 的 authority，再缺失时为 `localhost`；引擎只处理明文连接，请求里没有 scheme 时按 `http`。路由可以用 `name` 命名，`app.url_for(name, **path_params)` 按名字反查路径（`{id}` 替换为 `str(params["id"])`，通配 `{*rest}` 替换为各段的 `/` 连接），对应 FastAPI 的 `url_path_for`；没有这个名字的路由或缺少路径参数时抛 `KeyError`。以 `/*` 结尾的路由（`app.mount` 生成的）把 `/*` 当作 `{*path}`：`app.url_for("static", path="css/app.css")` -> `/static/css/app.css`。

请求头支持多值：`req.headers.get_list(name)` 返回同名头的全部值（按出现顺序，名称大小写不敏感），`req.headers.multi_items()` 返回全部 `(name, value)` 对；`req.headers.get(name)` 仍只取第一个值。参数标记 `Header()` 的注解为 `list[str]` 时取同名头的全部值，并把 `X-Forwarded-For: a, b` 这种在单个头里用逗号分隔的值拆开、去掉首尾空白（空片段丢弃），元素类型由注解转换、约束作用于元素个数；缺失时走默认值，必填时抛 `MissingParameter`。`Header()` 没有给 `alias` 时参数名中的下划线转为连字符（`x_forwarded_for` 读 `X-Forwarded-For`，与 FastAPI 的 `convert_underscores` 一致），`Header(convert_underscores=False)` 保留字面名称。

响应的快捷方式除了 `JSONResponse`、`RedirectResponse`，还有 `HTMLResponse`（`text/html; charset=utf-8`）、`PlainTextResponse`（`text/plain; charset=utf-8`）、`StreamingResponse` 与 `FileResponse`。后两者是流式的：handler 返回的对象带 `__pyrox_stream_parts__()`，返回 `(status_code, headers, iterator)`；引擎不等待内容读完，用 `Body::from_stream` 构造响应体，每块在与 handler 相同的任务上下文与请求上下文中从迭代器拉取（同步迭代器用 `next()`，异步用 `__anext__()`），拉到即发送（`Transfer-Encoding: chunked`）。迭代器耗尽或响应体被丢弃（客户端断开）时调用 `aclose()` / `close()`，生成器的 `finally` 会执行。内存占用是一块的大小，首字节延迟是产出第一块的时间。`StreamingResponse(content)` 接受同步或异步迭代器，产出 `bytes` / `str` / `memoryview`；`FileResponse(path)` 按 64KB 分块读取文件，按扩展名猜测 `media_type`，`filename=` 指定下载名。

`Response.set_cookie(key, value="", max_age=None, expires=None, path="/", domain=None, secure=False, httponly=False, samesite="lax")` 与 `delete_cookie(key, ...)` 和 Starlette / FastAPI 同名同参：拼出 `Set-Cookie` 头，`samesite` 只接受 `lax` / `strict` / `none`（其他值抛 `ValueError`），`delete_cookie` 输出空值、`Max-Age=0` 与纪元起点的 `Expires`。同一个响应上多次调用会追加多条 `Set-Cookie`：`headers` 仍是 `dict[str, str]`（第一条放在里面，`res.headers["Set-Cookie"]` 可读），其余保存在私有属性里，`to_http()` 在有多条时输出 `list[tuple[str, str]]` 以保留重复键；引擎读取 `to_http()` 的响应头时同时接受 `dict` 与 `list[tuple]`。`JSONResponse(data, status_code=200, headers=None, media_type="application/json")` 的 `Content-Type` 默认是 `application/json`（不带 charset，与 FastAPI 一致），`application/problem+json` 这类厂商类型通过 `media_type` 传入；直接构造的 `Response(json_body=...)` 仍默认 `application/json; charset=utf-8`。

静态文件有两种写法。`Route(path="/*", upstream=Upstream.static(directory="../web/dist"))` 把目录作为站点根：请求路径原样映射到目录中的文件（`/assets/app.js` -> `web/dist/assets/app.js`），xmj-mt 的前端就用这种写法。与 FastAPI 一致的写法是 `app.mount("/static", StaticFiles(directory="static"), name="static")`：生成一条路由，同时注册 `/static` 与 `/static/*`（`/static` 与 `/static/` 返回目录的 `index.html`），Upstream 带 `strip_path="/static"`，引擎提供文件时先去掉挂载前缀再映射到目录（`/static/css/app.css` -> `static/css/app.css`）。两种写法的 `directory` 都相对于配置文件所在的目录解析。Axum 0.8 的 `{*rest}` 不匹配空路径，因此引擎对每条以 `/*` 结尾的路由额外注册去掉 `*` 的路径（`/static/`），尾斜杠形式才能到达挂载点。

`header_filter` 与 `body_filter` 阶段额外接收 `response`：前者可修改 `response.headers`，后者以字节块为单位处理 `response.body`。

#### 编译与运行

- 加载期（启动与热更新时各执行一次）：Rust 读取拓扑，把每条路由注册到 Axum 的 Router 上；过滤器按阶段与优先级组装成有序列表，挂在路由对应的 Service 上；整个 Router 由 ArcSwap 持有。
- 运行期：Axum 匹配路由后，pyrox 调度器依次执行各阶段的过滤器。Rust 实现的过滤器不进入 Python；Python 过滤器经 PyO3 调用，跨阶段共享的 `ctx.state` 由引擎维护。
- 渐进下沉：业务先写 Python 过滤器；成为热点后改为 Rust 过滤器（实现同一个 trait），业务侧只需替换一个引用。内置的限流、JWT 鉴权等以 Rust 过滤器的形式提供。

### 4.1.1 Python 包的命名空间

Python 侧按开发者正在做什么分包，而不是按实现机制：

| 包 | 内容 |
|---|---|
| `pyrox.http` | 写 handler 时的入口：路由装饰器、`Request` / `Response`、过滤器、依赖、链路追踪。提供类似 FastAPI 的体验 |
| `pyrox.gateway` | 配置网关拓扑：`GatewayConfig` / `Route` / `Service` / `Upstream` / `Node`。提供类似 APISIX 的体验 |
| `pyrox._signature` | 引擎契约：`compile_handler`、`error_response`、`ParameterError` 体系。Rust 引擎在加载期按此路径访问，业务代码不直接使用 |
| `pyrox._depends` | 依赖的实现，由 `http` 重导出 |

顶层 `pyrox` 只有 `__version__`，不重导出任何符号。导入路径必须写明子包，让代码自解释：`from pyrox.gateway import Route` 是网关配置，`from pyrox.http import get` 是接口。

`Filter` 定义在 `http`，`gateway` 不重导出：过滤器本身是 HTTP 概念，配置网关时从 `http` 导入。

引擎依赖的符号路径由 `pyrox/tests/test_contract.py` 固定，改名必须同步修改 `pyrox-core` 的 `service.rs` 与 `config.rs`。

Python 最低版本为 3.14：泛型 TypedDict（PEP 695）需要它，`#[derive(PyTypedDict)]` 生成的泛型结构体依赖这一语法。

#### Rust 与 Python 的分工原则

一个能力放在 Rust 侧还是 Python 侧，按三条判断：

1. **Rust 生态有现成的轮子，且 Python 侧有性能或内存劣势** → 从 Rust 暴露。例：HTTP 解析、multipart 解析（`multer`）、压缩（`tower-http` 的 `CompressionLayer`）、WebSocket（Axum 的 `WebSocketUpgrade`）、流式响应体（`Body::from_stream`）。这些是 I/O 或 CPU 密集的操作，Python 做会拖慢事件循环或占用等量内存。
2. **需要先自己写一副 Rust 轮子才能暴露** → pure Python。例：`UploadFile` 的 spooled 存储——Python 标准库的 `SpooledTemporaryFile` 已经是成熟实现，Rust 侧重新实现一套（临时文件、位置指针、锁）只多出维护成本，性能差异可以忽略。`jsonable_encoder` 的类型规范化同理：serde 不认识 Python 的 `datetime`/`UUID`，Rust 侧没有可借的轮子，Python 递归是唯一选择。
3. **从 Rust 暴露但没有性能、内存、API 设计上的优势** → pure Python。例：`CorsLayer` 是头注入与预检判断，每请求几十微秒，Python `Filter` 足够，且与 pyrox 的过滤器模型一致；Rust 侧 `tower-http` 的 `CorsLayer` 配置繁琐，API 设计上反而不如 Python。

判断标准是**开发者写 handler 时的体验**：Rust 暴露的对象（`Request`、`UploadFile`、`WebSocket`）在 Python 侧的接口必须与 FastAPI 同名同形，`await read()`、`await receive_text()` 这样的写法不能因为实现语言而变。

SDK 以独立包的形式发布（`import myapp_sdk`），不重导出到 `pyrox.<name>`。PEP 420 namespace package 需要 `pyrox` 变成 namespace 包，而该名字在 PyPI 上已被无关包占用，改动大而收益小；独立包的形态也更利于单独分发。

### 4.2 Python 声明式拓扑与热更新

配置形态：Python 脚本（Configuration as Code），支持循环、函数封装与 Pydantic 校验，替代网关 YAML。

热更新流程：

1. 监听：`notify` 监听配置所在目录，200ms 防抖。Kubernetes 更新 ConfigMap 时通过原子替换 `..data` 符号链接生效，因此必须监听目录而不是文件。ConfigMap 从 `kubectl apply` 到 Pod 内生效的时间由 kubelet 同步周期决定（默认最长约 1 分钟），不在 Pyrox 控制范围内。
2. 影子加载：在新的模块命名空间中执行新配置。执行前清除 `sys.modules` 中属于项目根目录的模块缓存，使 `from handlers.x import fn` 取到新模块；第三方库（torch、numpy 等）永不重载。语法错误或校验失败则丢弃新版本，线上继续运行旧版本。整个加载过程提交到事件循环线程上执行；加载完成后按 2.2 节重新注册引擎的信号处理器。
3. 原子切换：预检通过后 `ArcSwap::store` 替换拓扑快照。进行中的请求持有旧快照直至结束；TCP / HTTP2 长连接不断开。
4. 持久状态：跨热更新需要保留的状态（限流计数、缓存、模型实例、连接池）存放在 `persistent_state`。handler 在 import 时不得创建有副作用的资源，一律在 `@app.on_startup` 中创建并存入 `persistent_state`。

重载耗时约等于被重载模块的 import 时间，不含不重载的第三方库。

实现约束（已在阶段 2 验证）：

- 缓存清理以模块 `__file__` 的绝对路径判断是否属于项目目录，第三方库不受影响。
- 加载过程必须提交到事件循环线程执行（见 2.2 节第 4 条），提交时使用 `into_future_with_locals`，它直接向指定的事件循环提交协程。
- 引擎在初始化解释器时禁用字节码缓存写入：热更新会反复导入项目模块，缓存没有收益，它的写入还会触发文件监听。
- 监听开始后的最初 500ms 内忽略文件事件，避免启动期的首次导入触发一次多余的重新加载。
- `persistent_state` 由引擎注入的宿主模块 `pyrox_host` 提供，它不参与热更新。它也是 Python 侧跨模块共享状态的推荐载体：业务模块不应通过环境变量或其他进程级全局量在模块间传递状态，那会让状态在热更新时丢失，也无法在测试中替换。
- 重新导入前必须同时做三件事，缺一不可：按规范化后的路径清除 `sys.modules` 中的项目模块；调用 `importlib.invalidate_caches()`；清除 `sys.path_importer_cache`。仅删除 `sys.modules` 条目时，`importlib` 的文件缓存仍会返回旧内容。路径比较必须先规范化：macOS 等平台上 `/tmp` 是 `/private/tmp` 的符号链接，字面值比较会匹配失败，导致模块不被清除、热更新静默不生效，这一缺陷由单元测试发现。

#### 两种等价的声明方式

显式定义 `Route -> Service -> Upstream`，或者用装饰器把路由与 handler 放在一起。装饰器只是 `Route` 的另一种写法，不引入新概念；装饰后的函数仍然是普通的 async 函数，可以直接调用和测试。

```python
@get("/api/users/{id}", filters=[AuthFilter()])
async def get_user(id: int): ...

@post("/api/users")
async def create_user(body: CreateUser): ...

CONFIG = GatewayConfig(routes=collect_routes(get_user, create_user), filters=[TraceFilter()])
```

`collect_routes` 接收模块或函数，按定义顺序转为 `Route` 列表；也可以与显式定义的路由混用。

#### 应用入口

Rust 侧的 `main.rs` 只声明 SDK 并启动，不出现 PyO3：

```rust
fn main() {
    pyrox::Engine::from_env().sdk(meituan::python::SDK).run();
}
```

`#[pyrox::sdk]` 宏为每个 SDK 生成 `SDK` 常量（模块名与注册函数），开发者只传这个常量。

### 4.2.1 SDK 的开发方式：宏消除 PyO3 样板

SDK 的 Python 侧统一放在项目级 `python/` 下，与 `app/`（业务代码）、`crates/`（Rust）并列：

```
python/
├── pyproject.toml              # 一个，描述 src/ 下的全部 SDK 包；不需要 maturin
└── src/
    ├── pyrox_meituan/          # 每个 SDK 一个目录，名字 = crate 名
    │   ├── __init__.py         # #[pyrox::sdk] 生成
    │   ├── __init__.pyi        # 宏生成
    │   ├── _native.pyi         # 宏生成
    │   └── _native.<abi>.so    # pyrox develop 编译放置
    └── pyrox_taobao/
```

`#[pyrox::sdk]` 把 `.py` / `.pyi` 写到 `python/src/<crate 名>/`；`pyrox develop` 从根 `Cargo.toml` 的 `[dependencies]` 找出依赖了 `pyrox` 宏 crate 且 `crate-type` 含 `cdylib` 的包，逐个 `cargo build --release`，把 `.so` 复制到同一目录，打成 wheel（zip + `dist-info`，RECORD 按 PEP 427 用 urlsafe base64 的 sha256）后 `uv pip install`。不依赖 maturin：它要求每个包一个 `pyproject.toml` 且 `python-source` 在其目录内，无法表达"一个项目多个 SDK 共用一个 `python/`"的布局；而 wheel 的格式是开放的，打包本身约百行代码。整个 `python/src/` 是生成物，加入 `.gitignore`；`crates/<sdk>/` 下只有 Rust 源码。

此前的布局是 `crates/<sdk>/python/`：生成物混在 Rust 源码目录里，xmj-mt 曾把 `.pyi` 与本机解释器绑定的 `.so` 提交进 git。

Rust 实现的 SDK 通过 PyO3 暴露给 Python。直接用 PyO3 写 SDK 时，每个方法都要手写参数提取、把 `self` 与参数 clone 进 `'static` 的 async 块、用 `future_into_py` 提交到事件循环、再在 GIL 下把结果转成 Python 对象。xmj-mt 的美团 SDK 中这类样板占了暴露层 45 处，真正的业务语义只有 6 个方法。

`pyrox-sdk-macros` 提供 `#[pyrox_sdk]`，让开发者只写纯 Rust 的 async 方法：

```rust
#[pyrox_class]
#[derive(Clone)]
struct Client { /* 凭据 */ }

#[pyrox_sdk(name = "pyrox_meituan")]
impl Client {
    #[new]
    fn new(apps: &Bound<'_, PyDict>) -> PyResult<Self> { ... }

    async fn list_goods(&self, shop: Shop, offset: u32, limit: u32) -> Result<Json, SdkError> { ... }
}
```

宏为每个 async 方法生成 PyO3 包装：提取参数，用 `pyrox_rt::future_into_py` 提交到引擎的事件循环，再由 `pyrox_rt::sdk::finish` 在 GIL 下把返回值转成 Python 对象。返回值实现 `IntoPyValue`（`serde_json::Value` 已实现），错误实现 `Into<PyErr>`。同步方法（含 `new`）原样进入 `#[pymethods]`，可以继续使用 PyO3 的类型。

`future_into_py` 是引擎与 SDK 共用的桥接原语，`Request` 代理对象的 `req.body.json()` 也用它；两者跑在同一个 Tokio 运行时上。

`pyrox_sdk` 同时生成 Python 类型存根：宏把每个方法的签名输出为 `python/<module>/__init__.pyi`，随 wheel 安装后 IDE 即可识别 SDK 接口，开发者不手写存根。`pyrox_host` 的存根随 pyrox 的 Python 包安装到顶层。

`cargo pyrox develop` 把工程中的 SDK crate 构建并安装到当前 `.venv`（用 `maturin build` 加 `uv pip install`，不用 `maturin develop`——它的 editable 模式会让只含 `.pyi` 的目录遮住 `.so`）。安装后 Python 单测可以直接 `import` SDK 并在 `asyncio.run` 中 `await`，不需要起服务；SDK 方法在没有引擎时也能工作，因为 `future_into_py` 会自行创建 Tokio 运行时。

### 4.3 跨语言数据通道：三层结构化投递

HTTP 报文的解析全部在 Rust 侧完成，Python handler 拿到的已经是结构化的数据，不需要接触原始报文。Hyper 在 Rust 侧把字节流解析为标准的请求结构，之后按三层投递给 Python。

**第一层：基础元数据。** handler 的参数命名为 `req` 时，引擎传入 `Request` 代理对象。它是 Rust 结构体的轻量包装，访问属性时才转换为 Python 对象，不访问就不分配内存。

| 属性 | 说明 |
|---|---|
| `req.method`、`req.path`、`req.host` | 直接来自 Rust 字段 |
| `req.query` | 在 Rust 侧用 `serde_urlencoded` 解析好的字典；原始串由 `req.query_string` 提供 |
| `req.headers` | 大小写不敏感的只读映射，`get("Authorization")` 与 `get("authorization")` 等价，支持 `in` 运算符 |
| `req.path_params` | 路由器从路径中提取的参数，例如 `/users/{id}` 匹配 `/users/42` 时得到 `{"id": "42"}`；百分号编码会被解码 |
| `req.client_ip` | 优先取 `X-Forwarded-For` 中的第一个地址 |

**第二层：请求体按需消费。** 请求体可能很大，引擎不会在进入 handler 之前把它全部读入内存，而是由 handler 选择读取方式：

| 方法 | 说明 |
|---|---|
| `await req.body.json()` | 由 Rust 的 `serde_json` 解析字节并构造 Python 对象，解析期间不占用 GIL |
| `await req.body.form()` | 表单编码的请求体解析为字典，同样在 Rust 侧完成 |
| `await req.body.bytes()` | 返回 `memoryview` 视图，NumPy 的 `frombuffer` 与 PyTorch 的 `frombuffer` 可以直接使用它所在的内存，不再复制 |
| `async for chunk in req.body.stream()` | 逐块读取的异步迭代器，每一块是 `memoryview`，块的大小由网络到达的分块决定，适合大文件 |

请求体只读取一次，之后复用结果。`bytes()` 目前从 Rust 缓冲区到 Python 对象之间仍有一次复制，该复制在 Rust 侧完成，不占用 GIL；完全零拷贝需要 Rust 缓冲区实现 Python 的缓冲区协议，列入后续优化。

**第三层：兼容写法。** handler 的参数使用其他名称（如 `ctx`）时，引擎传入字典，其中包含 `method`、`path`、`query`、`query_string`、`headers`、`path_params`，以及按 Content-Type 解析后的 `form`、`json` 或原始 `body`。这种写法会提前读取请求体，保留它是为了兼容已有的代码，新代码推荐使用 `Request` 对象。

路由支持三种模式：精确匹配、以 `*` 结尾的前缀匹配，以及路径段中的 `{name}` 参数。参数不跨越斜杠，模式与路径的段数必须相同。

**已确认的优化方向：Rust 侧加载期静态参数打包。** 当前的参数绑定在 Python 侧执行：包装函数按加载期生成的计划，逐个访问 `req.query`、`req.path_params`、`req.headers` 取值。每次属性访问都是一次跨语言调用，读取 5 到 6 个字段时，这些调用的累积开销高于在 Rust 侧一次性提取完毕。

优化后的分工如下，接口保持不变，可以渐进替换：

| 参数类型 | 由谁提取 | 原因 |
|---|---|---|
| 路径参数、查询参数、请求头、依赖注入的上下文键、`bytes`、`dict` 等基础标量与容器 | Rust。加载期由 Python 扫描签名生成提取清单并交给路由节点；运行期 Rust 按清单在原生侧提取完毕，构造参数元组后单次调用 handler | 纯 Rust 提取，直接生成原生的 Python 对象，运行期不再有逐个属性的跨语言调用 |
| Pydantic `BaseModel` 的实例化与校验 | Python 侧的轻量包装，只做一次 `model_validate` | Rust 负责把 JSON 字节流解析为字典，Pydantic 的校验核心本身是 Rust 实现 |

这样运行期的调用从“1 次调用加 N 次属性访问”压缩为“绝对的一次调用”。这是性能优化，不改变 7.3 节描述的使用方式；在高并发的接口上收益最明显，在实现之前先以压测量化当前实现的属性访问开销。

**并发与线程模型**（已在阶段 0 的 spike 中验证）：pyo3-async-runtimes 把 Python 协程桥接为 Rust Future。Python 事件循环独占调用它的线程，在该 spike 中是主线程；所有 Python handler 都在这个线程上执行。Axum 的请求处理，以及启动服务器的 Rust future 本身，运行在 Tokio 的工作线程上。工作线程调用 Python 时，先用 `scope` 绑定事件循环，再通过 `into_future` 交出协程。协程挂起期间释放 GIL，事件循环可以同时推进其他协程。

模块导入的线程：加载业务模块必须提交到事件循环线程执行，不能在 Tokio 的工作线程上直接进行。`signal.signal` 等 API 只允许在主线程调用，在工作线程上导入会调用它们的业务依赖会直接报错。提交时使用 `into_future_with_locals`，它直接向指定的事件循环提交协程；`into_future` 依赖当前线程正在运行的循环，在工作线程上会失败。

实测数据（Release 构建，wrk，4 线程，10 秒）：纯 Axum 基线约 7.5 万 QPS，是否挂载 Pyrox 子框架对该数字没有影响；进入 Python 子框架但几乎不做工作的端点约 2.1 万 QPS，折算单次 Rust 与 Python 之间的往返约 50 微秒，这是第 9 节禁止在循环中逐条跨界调用的量化依据；I/O 等待 10ms 的 handler 在 64 个连接下为 5630 QPS，在 512 个连接下为 18987 QPS，说明并发等待的请求越多吞吐越高；20 万次循环的 CPU 型 handler 始终在 140 QPS 左右，不随连接数变化，说明被 GIL 串行化。这与 2.4 节的分析一致。

### 4.4 AI 推理与 persistent_state

- 支持在嵌入式 CPython 中运行 PyTorch 推理；C++ / CUDA 算子执行期间自动释放 GIL，可结合 `asyncio.to_thread` 与 Rust 微批队列提升吞吐。
- 模型权重在 `@app.on_startup` 加载一次并存入 `persistent_state`，热更新时复用，不重复加载。
- 风险提示：原生库（如 CUDA 内核）的段错误无法被 Rust 侧的错误处理捕获，会导致整个网关进程退出；网关也因此成为需要 GPU 的重进程。建议该能力作为可选项，默认将推理放在 `Upstream.remote`，由网关转发。

## 5. 专家原生 SDK：一份 Crate，双模复用

专家用 Rust 编写的基础组件（如 deadpool-redis 封装 `pyrox-redis`、向量检索）遵循以下标准：

1. 接入机制（两种入口共用）：SDK 是普通 Rust crate，用 `#[pymodule]` 声明 Python API。引擎启动时在内存中实例化这些模块，并安装一个排在 `sys.meta_path` 最前面的查找器，按模块名提供它们。因此运行时 `import pyrox_redis` 解析到引擎内嵌版本，venv 中的同名开发 `.whl` 只提供类型存根；`pyrox serve` 校验两者版本，不一致时报警。SDK 与引擎共享同一个 Tokio 运行时和连接池，网络 I/O 期间释放 GIL。
2. 两类 SDK：内置 SDK 随预编译的 `pyrox-core` 发布，清单由内核组维护，纯 Python 工程只能使用这一类；项目内 SDK 位于双栖工程的 Cargo 依赖中，随制品一起编译。两者源码形态与接入机制相同。
3. 不采用 `append_to_inittab!`：它只能在解释器初始化之前调用，在 whl 形态下解释器早已启动。
4. 开发期 `.whl`：由 maturin 启用 `extension-module` 单独编译 SDK，连同 pyo3-stub-gen 生成的 `.pyi` 发布到内部 PyPI。业务团队 `uv add pyrox-redis` 即可获得 IDE 补全，并在纯 Python 环境下做单元测试。
5. 单测语义：开发 `.whl` 仅保证功能等价。纯 Python 下 SDK 自行创建运行时与连接池；"共享引擎全局连接池"只在内嵌时成立。
6. ABI 约束：Rust 没有稳定 ABI，针对某一版 `pyrox-core` 编译的 SDK 动态库不能与另一版引擎加载进同一进程。SDK 的开发 `.whl` 永远不与引擎同时加载，这也是 Rust 代码必须编译进制品、`pyrox add-plugin` 被废除的原因。
7. 构建约束：SDK crate 与 `pyrox-core` 自身都不得开启 `pyo3/extension-module` 或 `pyo3/auto-initialize`，否则 Cargo 的 feature 合并会把该特性带进另一种构建并导致冲突。SDK 自己经 maturin 构建开发 `.whl` 时，由它自己的 Cargo feature 开启 `extension-module`；作为依赖时不开启。

## 6. 工程形态与工具链

### 6.1 三种工程形态

| | 纯 Axum 项目 | 混合工程（双栖） | 纯 Python 工程 |
|---|---|---|---|
| 目录 | 只有 `Cargo.toml` 与 `src/`，不含 Pyrox | `Cargo.toml`、`src/`，加 `config/` 与 `handlers/` | 无 `Cargo.toml`、无 `src/` |
| 引擎来源 | 无 | 由本工程编译进制品 | 预编译的 `pyrox-core` wheel |
| Rust 侧能力 | 项目自身的路由与中间件 | 现有路由保留为静态路由，加 Pyrox 子框架与项目内的算子、过滤器、SDK | 仅限内置 SDK 清单 |
| 开发者本机 | 需要 Rust 工具链 | 需要 Rust 工具链 | 不需要 Rust 工具链 |
| 本地启动 | 原有方式 | `pyrox serve` 按需增量编译后启动 | `pyrox serve` 不编译，直接运行预编译引擎 |
| 生产制品 | 原有方式 | `-t bin`（本工程编译）或 `-t whl` | `-t bin`（预编译宿主二进制）或 `-t whl` |

- 进入混合工程的两条路径：`pyrox adopt .` 把既有的纯 Axum 项目接入 Pyrox；`pyrox add-rust .` 把纯 Python 工程升级为混合工程。两条路径都不需要改动已有代码。
- 离开混合工程：把某一侧的路由全部迁到另一侧之后，移除另一侧的部分即可回到纯 Axum 项目或纯 Python 工程，不需要专门的命令。

规则：**项目内只要有 Rust 源码，就必须是混合工程；混合工程要求本机必须有 Rust 环境与工具链。** 纯 Python 工程的开发与构建全部依赖预编译制品，本机不需要 Rust。需要内置清单之外的 Rust 能力时，要么升级为混合工程后在本仓库实现，要么由内核组将其加入内置 SDK。

### 6.2 纯 Python 工程

```
myserver/
├── pyproject.toml            # uv 管理；依赖 pyrox-core（预编译引擎）与 pyrox（纯 Python 描述符包）
├── config/
│   └── gateway_config.py
├── handlers/
│   └── chat_service.py
└── tests/
```

- `pyrox init myserver` 默认生成该骨架，本机不需要 Rust 工具链。
- 本地开发：`pyrox serve` 同步 uv 环境后以 `python -m pyrox` 运行预编译引擎，不编译；`pyrox serve --target bin` 改用预编译宿主二进制，用于验证与生产一致的入口。
- 生产部署，whl 形态：镜像内安装 `.venv`（含 `pyrox-core`）与业务代码，入口为 `python -m pyrox --config /etc/pyrox/gateway_config.py`。
- 生产部署，bin 形态：`pyrox build . --target bin` 输出一个目录包，包含预编译宿主二进制、`.venv` 与启动脚本，不单独分发二进制文件。该二进制由内核组随 `pyrox-core` 同版本发布，引擎与内置 SDK 与 whl 中的完全一致；入口为 `./myserver --config /etc/pyrox/gateway_config.py`。二进制是单个文件，但运行时仍需要 `.venv` 提供标准库与业务依赖。
- `pyrox` 是纯 Python 包，提供 `pyrox.config`、`pyrox.filters`、`pyrox.host` 等描述符与类型存根。引擎内嵌的模块使用顶层名称（如 `pyrox_host`、`pyrox_redis`），由导入查找器提供；`pyrox.host` 是对 `pyrox_host` 的纯 Python 转发。

### 6.3 混合工程（双栖）

```
myserver/
├── Cargo.toml
├── pyproject.toml            # uv + maturin；[tool.maturin] 指定 no-default-features 与 features = ["whl"]
├── src/
│   ├── main.rs               # bin 入口，约 15 行：移交给 pyrox_core::run()
│   └── lib.rs                # whl 胶水，约 15 行：#[pymodule] 暴露 serve()
├── config/
│   └── gateway_config.py
├── handlers/
│   └── chat_service.py
└── tests/
```

Cargo 特性契约。`extension-module` 只在业务工程这一层开启；bin 形态开启 `pyo3/auto-initialize`，它的作用是让 PyO3 链接 libpython，而解释器仍由宿主显式配置 `PyConfig` 初始化，这一步发生在任何 PyO3 调用之前，因此自动初始化永远不会被触发；`pyrox-core` 与所有 SDK 都不开启 pyo3 特性，避免 Cargo 的 feature 合并把特性带进另一种构建：

```toml
[lib]
crate-type = ["cdylib", "rlib"]

[features]
default = ["bin"]
bin = ["pyo3/auto-initialize"]
whl = ["pyo3/extension-module"]

[dependencies]
pyrox-core = { version = "0.1", default-features = false }
pyo3 = { default-features = false }
```

构建时必须通过 `PYO3_PYTHON` 指向项目的 `.venv/bin/python`，否则 PyO3 的构建脚本找不到解释器配置，不会生成链接 libpython 的指令。建议写入 `.cargo/config.toml` 的 `[env]` 段并使用相对路径。

- `pyrox init myserver --rust` 生成混合工程；`pyrox adopt .` 把既有的纯 Axum 项目接入 Pyrox，`pyrox add-rust .` 把已有的纯 Python 工程升级为混合工程。
- `pyrox adopt` 做三件事：在 `Cargo.toml` 中加入 `pyrox-core` 与 `pyo3` 依赖及 `bin` / `whl` 特性；在入口处加入解释器初始化，并在现有 `Router` 上挂载 Pyrox 子框架（通过 `fallback_service`，已有路由不动）；创建 `config/` 与 `handlers/` 目录。
- 双栖工程要求本机必须有 Rust 环境与工具链，没有例外。`pyrox serve` 在 Rust 源码未变更时不触发编译，只重启引擎并热重载 `.py`。
- 双栖工程的 `.venv` 不安装 `pyrox-core` 引擎 wheel，只依赖 `pyrox` 纯 Python 包与业务库，避免同一进程出现两份引擎。

### 6.4 CLI

CLI 是同一份 Rust 程序，两个安装入口：`cargo install cargo-pyrox` 后以 `cargo pyrox <子命令>` 调用；或随 `pyrox-core` wheel 的 `scripts/` 目录安装为 `pyrox`，供没有 Cargo 环境的使用者。两种安装入口是同一份程序，子命令与参数完全一致。

| 命令 | 作用 |
|---|---|
| `pyrox init <name> [--rust]` | 默认生成纯 Python 工程骨架，`--rust` 生成混合工程；并初始化 uv 环境 |
| `pyrox adopt .` | 把既有的纯 Axum 项目接入 Pyrox，成为混合工程；已有路由与代码不动 |
| `pyrox add-rust .` | 把纯 Python 工程升级为混合工程 |
| `pyrox serve .` | 同步 uv 环境；纯 Python 工程直接运行预编译引擎，双栖工程按需增量编译；开启 `.py` 热重载 || `pyrox build . --target bin -o myserver [--static-python]` | 双栖工程：编译原生二进制并内嵌初始化 CPython；纯 Python 工程：把预编译宿主二进制、`.venv`、`config/`、`app/` 与启动脚本打包为目录，不编译。宿主二进制由环境变量 `PYROX_HOST_BIN` 指定 |
| `pyrox build . --target whl -o dist/` | 双栖工程：经 maturin 编译 Python 扩展包，安装后以 `python -m myserver` 启动。构建时把 `.venv` 的解释器传给 maturin，保证 wheel 的 ABI 标签与项目的 Python 版本一致 |
| `pyrox new-plugin <name>` | 生成含 pyo3、pyo3-async-runtimes、pyo3-stub-gen 的 SDK crate 骨架 |
| `pyrox stubgen` | 扫描 SDK crate 中的 `#[gen_stub_pyfunction]` 等标注，生成 `.pyi` |
| `pyrox publish-plugin` | 把 SDK crate 发布到内部 Cargo registry，并经 maturin 构建 `.whl`（含 `.pyi`）发布到内部 PyPI |

- 业务代码与配置默认随制品发布。需要 ConfigMap 热更新时，构建时加 `--config-dir external`，不把 `config/` 与 `handlers/` 打进制品，启动时以 `--config` 指向挂载目录。
- 启动时配置文件所在目录自动加入 `sys.path`，handlers 目录随该目录解析。ConfigMap 需同时挂载 `config/` 与 `handlers/`，两者总大小受 1MB 限制。

### 6.5 制品与发布流程

内核组每次发布产出三个制品，它们来自同一次构建，版本号必须一致：

| 制品 | 构建 | 用途 |
|---|---|---|
| `pyrox` wheel（纯 Python） | `uv build --wheel` | 配置描述符与 `python -m pyrox` 入口 |
| `pyrox-core` wheel（引擎） | `maturin build --no-default-features --features whl` | 纯 Python 工程的引擎；按平台与 CPython 版本各构建一份 |
| `pyrox-host` 二进制（宿主） | `cargo build --release --features bin` | 纯 Python 工程在 bin 形态下的入口 |

发布步骤：

1. 为每个支持的 CPython minor 版本与平台构建 `pyrox-core` wheel。maturin 必须用 `-i` 指定目标解释器，否则它会使用系统默认的 `python3`，产出的 ABI 标签与项目不匹配。
2. 构建 `pyrox` wheel 与 `pyrox-host`。
3. 三个制品推送到内部 PyPI 与二进制制品库，版本号保持一致。`pyrox` 的 wheel 元数据中声明对同版本 `pyrox-core` 的依赖，避免两者错配。

本地开发时不必推送。混合工程用 `PYROX_CORE_CRATE` 指向 `pyrox-core` 的源码目录。纯 Python 工程用 `PYROX_CORE_WHEEL` 指向本地构建的引擎 wheel：设置后 `pyrox serve` 会直接安装该 wheel 与同目录下的 `pyrox` wheel，并根据 wheel 文件名中的 ABI 标签选择 Python 版本，不经过依赖解析。

**包名冲突**：公共 PyPI 上已存在同名的 `pyrox` 包，它是一个无关的 HTTP 中间件代理库。因此内部 PyPI 必须配置为优先于公共 PyPI，否则业务工程会安装到错误的包；如果将来需要公开发布，需要调整包名。

### 6.6 ABI 兼容

- `-t bin`（两种工程）：默认动态链接 libpython，绑定 CPython 的某个 minor 版本（patch 版本可变）。`pyrox serve` 校验 `.venv` 的基础解释器版本，不匹配时明确报错。
- libpython 的定位：动态链接时，操作系统的动态加载器在进程启动时就要找到 libpython，宿主代码来不及介入，因此由 `pyrox build --target bin` 输出的目录包解决：编译期写入相对路径的 RPATH（`$ORIGIN/...`），或由包内的启动脚本把库搜索路径指向包内 `.venv` 的 `lib/` 目录。不依赖目标容器的全局安装。
- 标准库与 site-packages 的定位：宿主在初始化解释器时显式配置底层 `PyConfig`（`home` 与 `module_search_paths`），以此代替 PyO3 默认的自动初始化，不使用编译期记录的默认路径。否则在路径与构建环境不同的容器中，会因找不到 `encodings` 模块而启动失败。
- 可选项 `--static-python`：仅当项目没有第三方 C 扩展模块时可用，把 libpython 静态链接进二进制，从而去掉对 libpython 定位的依赖。静态链接只覆盖核心解释器与内建的标准库 C 扩展，标准库的纯 Python 模块与业务依赖仍由 `.venv` 提供，无法做成自包含的二进制。
- whl 形态：wheel 带 `cp312` ABI 标签，由 uv 在依赖解析时匹配解释器版本，无需运行期校验。每个 CPython minor 版本需各构建一份 wheel。

### 6.7 运行时 `pyrox-rt` 的接口

上层通过下列接口使用运行时，不需要接触 PyO3 的事件循环细节：

| 接口 | 说明 |
|---|---|
| `InterpreterPaths::from_venv` 与 `interpreter::initialize` | 定位 `.venv` 并显式配置 `PyConfig` 初始化解释器，见 6.6 节 |
| `Runtime::new` | 在事件循环线程上构造运行时：把业务目录加入 `sys.path`，注入宿主模块 `pyrox_host`，登记调用方提供的 SDK |
| `Runtime::submit` | 把一段需要在事件循环线程上执行的 Python 逻辑提交过去并等待结果。加载业务模块必须经过它，见 2.2 节第 4 条 |
| `PyCallable` | 包装一个 Python 可调用对象；`call_with_context` 调用它，并把按请求变化的上下文写入隔离的 contextvars，见第 8 节 |
| `run` 与 `run_until_complete` | 事件循环的驱动入口。`run` 新建事件循环并占用当前线程，bin 形态使用它；`run_until_complete` 驱动调用方传入的事件循环，whl 形态使用它 |
| `reload_modules` | 清理项目模块的缓存并重新导入配置模块，返回新的配置对象；路由拓扑的构造与快照替换由上层完成 |
| `future_into_py` | 把 Rust future 转换为 Python 的 awaitable，供 `Request` 对象的异步方法使用 |

运行时的测试以独立进程运行（`cargo run -p pyrox-rt --features bin --example runtime_tests`），不放在 `cargo test` 中。实测在测试框架下，同一进程内反复创建事件循环后导入模块会死锁，而同样的代码在独立进程中正常，这与运行时"一个进程一个事件循环"的设计一致。解释器路径解析这类不涉及 Python 的测试仍留在 `cargo test` 中。

热更新中的职责划分：`ArcSwap` 保存的路由快照属于上层；运行时只负责与 Python 有关的部分，即清理缓存与重新导入。信号处理器的注册也属于上层，运行时在重新导入之后把控制权交还上层，由上层决定是否重新注册。

## 7. 编程契约示例

### 7.1 拓扑配置 `config/gateway_config.py`

下面的写法在阶段 2 已可运行。`pyrox` 是随引擎发布的纯 Python 包，用 Pydantic 定义描述符，在构造时完成校验。

```python
from pyrox import GatewayConfig, Node, Route, Service, Upstream, WeightedTarget

from app import handlers

remote_vllm = Upstream.remote(nodes=[
    Node(addr="10.0.1.10:8000", weight=100),
    Node(addr="10.0.1.11:8000", weight=100),
])
local_chat = Upstream.local(handler=handlers.chat)

# 80% 转发到远程集群，20% 由 Python 处理，用于灰度验证新逻辑。
chat_service = Service(targets=[
    WeightedTarget(upstream=remote_vllm, weight=80),
    WeightedTarget(upstream=local_chat, weight=20),
])

CONFIG = GatewayConfig(routes=[
    Route(path="/v1/chat/completions", methods=["POST"], service=chat_service),
    Route(path="/api/v1/chat", methods=["POST"], upstream=local_chat),
    # 节点带 priority：高优先级的节点全部不可用时才降到低优先级组。
    Route(path="/api/fallback", upstream=Upstream.remote(nodes=[
        Node(addr="10.0.2.10:8000", priority=10),
        Node(addr="10.0.2.11:8000"),
    ])),
])
```

配置模块必须导出名为 `CONFIG` 的变量。`Route` 只给 `upstream` 时，框架自动生成一个匿名的 Service。修改本文件或业务代码后，引擎自动重新加载；校验失败时保留旧版本并记录错误。

### 7.2 handler `app/handlers.py`

handler 的参数命名为 `req` 时，接收到 `Request` 代理对象。请求数据已经结构化，不需要解析报文：

```python
import asyncio

from pyrox import JSONResponse, span
from pyrox_host import get_state          # 引擎注入的宿主模块，跨热重载保留


async def chat(req):
    """显式访问请求数据。"""
    with span("handlers.chat", path=req.path):
        tenant = req.headers.get("X-Tenant-ID")          # 大小写不敏感
        page = req.query.get("page", "1")                 # 已在 Rust 侧解析
        body = await req.body.json()                      # 由 Rust 解析，不占用 GIL
        docs = await search_docs(body["prompt"])          # 专家 Rust 算子，批量入参，释放 GIL
        return JSONResponse({"tenant": tenant, "page": page, "docs": docs})


async def upload(req):
    """逐块读取大文件，不把整个请求体放进内存。"""
    total = 0
    async for chunk in req.body.stream():
        total += len(chunk)
    return {"received": total}


async def user_orders(req):
    """路径参数由路由器提取：/api/users/{user_id}/orders/{order_id}。"""
    return {"user_id": req.path_params["user_id"], "order_id": req.path_params["order_id"]}
```

handler 返回字典时，引擎把字典序列化为 200 的 JSON；返回 `pyrox.Response` 对象时，可以指定状态码、响应头与响应体。`JSONResponse`、`HTMLResponse`、`PlainTextResponse`、`RedirectResponse`、`StreamingResponse` 是常用的快捷方式。`req.url` 与 `req.base_url` 分别是完整 URL 与 `http://host/`。

参数使用其他名称（如 `ctx`）时，引擎传入字典，其中的字段见 4.3 节的第三层。这种写法保留是为了兼容，新代码推荐使用 `Request` 对象。

### 7.3 按签名声明的参数绑定与依赖注入（已实现）

handler 可以在函数签名中按需声明参数，框架在加载期解析签名并生成提取计划，运行期按计划提取参数后调用 handler，运行期不做任何反射。解析只在启动与热更新时各进行一次。

```python
from pydantic import BaseModel
from pyrox import Request, auth_subject, client_ip, trace_id, header


class UpdateQuotaReq(BaseModel):
    delta: int


async def ping():
    """无参数的 handler 不触发任何解析。"""
    return {"status": "ok"}


async def update_quota(
    tenant_id: int,                   # 路径参数：/api/bind/tenants/{tenant_id}/quota，转为 int
    body: UpdateQuotaReq,             # 请求体：由 Rust 解析 JSON，再由 Pydantic 校验
    dry_run: bool = False,            # 查询参数：?dry_run=true，转为 bool
    operator_ip=client_ip(),          # 依赖：来自 req.client_ip
    trace=trace_id(),                 # 依赖：来自引擎注入的 trace 上下文
    tenant_header=header("X-Tenant"), # 依赖：来自请求头
    raw_req: Request = None,          # 需要时同时拿到原始请求
):
    return {"tenant_id": tenant_id, "delta": body.delta, "path": raw_req.path}
```

提取规则按下列优先级确定每个参数的来源：

| 参数的写法 | 来源 |
|---|---|
| 注解为 `Request`，或参数名为 `req` | 引擎传入的 `Request` 对象，最多一个 |
| 默认值是 `DependsMarker`，如 `auth_subject()` | 对应的提取函数读取请求或引擎注入的上下文 |
| 参数名出现在路由的路径参数中 | `req.path_params`，按注解转换类型 |
| 注解为 Pydantic `BaseModel` 的子类 | `await req.body.json()` 后调用 `model_validate`，最多一个 |
| 注解为 `str`、`int`、`float`、`bool`，或没有注解但有默认值 | `req.query`，按注解转换类型 |

参数错误映射为 HTTP 响应：类型转换失败与缺少参数返回 400，Pydantic 校验失败返回 422，响应体中包含参数名与原因。签名本身有问题时，例如两个请求体参数或无法推断来源的参数，在加载期报错，配置不会被采纳。

内置的依赖：`client_ip()`、`trace_id()`、`header(name, default)`，以及通用的 `depends(extractor)`。`auth_subject()` 读取引擎注入的上下文中的 `auth_subject` 键，JWT 过滤器实现后生效；过滤器未配置时抛出明确的错误。

**与兼容写法的关系**：handler 的第一个参数注解为 `dict`（如 `ctx: dict`）时，引擎传入字典，不做参数绑定，这是已有代码的写法。以业务参数开头的 handler（如 `tenant_id: int`）走参数绑定。两种写法可以在同一个工程中并存。

**已确认、待实现**：路径参数与查询参数目前在运行期合并判断，先查路径参数，再查查询参数。这带来三个问题：路径中缺少参数而查询串恰好带有同名参数时，请求会被静默接受；同名时路径参数优先，但这一规则是隐式的；两处的编码规则不同，类型转换逻辑却相同。解决办法是在 `Route` 构造期把路由模式中的参数集合交给编译器，`compile_handler` 已为它保留了参数位置。

### 7.4 后续阶段提供的写法

以下能力属于 RFC 规划的一部分，对应的阶段尚未实现，此处列出以便对齐接口：

- **生命周期钩子**：`@app.on_startup` 与 `@app.on_shutdown`。
- **宿主的 whl 形态也改为不依赖 maturin**：`pyrox build -t whl` 对混合工程仍经 maturin 编译宿主 crate，要求根 `pyproject.toml` 带 `[tool.maturin]`。SDK 侧已经自己打 wheel（见 4.2.1），宿主侧应复用同一套：`cargo build` 出 `.so`，按 `[tool.maturin]` 等价的约定放到 `python/src/<宿主模块>/` 并打包。统一后 maturin 从 pyrox 的工具链中彻底移除，根 `pyproject.toml` 只剩 `[project]`。

Python 中间件（`@app.middleware("http")` 与 `call_next`）不另设：`Filter` 的 `rewrite` / `access`（请求前，可短路）与 `header_filter` / `body_filter` / `log`（响应后修改与记录）已覆盖 `call_next` 前后的全部场景，按阶段命名也比 `call_next` 更清晰。转发到远程上游的请求头修改由过滤器 `rewrite` 阶段的 `ctx["set_headers"]` / `ctx["del_headers"]` 完成。

#### 对齐 FastAPI 的待办

以下各项接口形态已经与 FastAPI 对齐或已确认需要，但实现尚未完成：


#### 已完成的对齐项

- 路由级 `dependencies`、`@app.exception_handler`、无标记的 `list[T]` 查询参数、`CorsLayer`、装饰器语法糖、`BackgroundTasks`。
- 第三批小项：多值请求头（`Headers.get_list` / `multi_items`、`Header()` 的 `list[str]`、下划线转连字符）、`Response.set_cookie` / `delete_cookie`（引擎接受 `list[tuple]` 形式的响应头）、`JSONResponse(media_type=...)`、`app.mount` + `StaticFiles`。
- 第六批：`WebSocketException` 与 `pyrox.status` 的 `WS_*` 关闭码、`Request.auth`（HTTP Basic）、`Router(dependencies=)` / `App(dependencies=)` 与 `include` 叠加、`HTTPSRedirectLayer`、`TrustedHostLayer`、过滤器 `ctx["set_headers"]` / `ctx["del_headers"]` 修改转发到远程上游的请求头。`Filter` 已覆盖 `@app.middleware("http")` 的能力，不另设 `call_next` 风格的中间件。


## 8. 可观测性

链路追踪基于 tracing 与 OpenTelemetry，目前导出到标准输出，接入 OTLP 导出器在后续提供。

每个请求经过三级 span，它们在同一条 trace 中：

| span | 含义 | 父级 |
|---|---|---|
| `pyrox.route` | 路由匹配，记录请求方法、路径与命中的路由 | 入站 `traceparent` 所指向的 span；没有则为根 span |
| `pyrox.upstream.remote` | 转发到远程上游 | `pyrox.route` |
| `pyrox.upstream.local` | 调用 Python handler | `pyrox.route` |

上下文传递规则：

- 入站请求携带 W3C `traceparent` 时，引擎延续该 trace，trace id 保持不变；否则新建一条 trace。
- 转发到上游的请求头中注入 `traceparent`，下游服务创建的 span 以 `pyrox.upstream.remote` 为父级。
- 调用 Python handler 之前，引擎把当前 span 的 `traceparent` 写入按请求隔离的 contextvars；handler 用 `pyrox.span()` 创建的 span 以 `pyrox.upstream.local` 为父级。

按请求隔离的上下文是这样实现的：每次调用 Python 时，基于引擎的基础上下文复制一份新的 `contextvars.Context`，写入本次请求的值后，用 `TaskLocals::with_context` 构造本次调用专用的任务上下文，再提交到事件循环线程。协程在事件循环线程上执行时处于这份上下文之中。32 路并发下没有串扰。

已验证（阶段 4）：携带自定义 `traceparent` 的请求，其路由 span 的父级为入站 span id；上游服务收到的 `traceparent` 与引擎的 trace id 一致；Python handler 读到的 trace id 与 Rust 侧导出的路由 span 相同。

## 9. 编码红线

- 粗粒度跨界：禁止在 Python 循环中逐条调用 Rust 算子，必须以 Batch / Tensor / List 一次性传参。
- 零 panic：Rust SDK 与过滤器不得 `panic!`，错误通过 `thiserror` 映射为 Python 异常（`PyRuntimeError`）。
- import 无副作用：handler 模块在 import 时不得创建连接池、加载模型或启动后台任务；统一放入 `@app.on_startup` 与 `persistent_state`。
- 不重载第三方库：热更新只清理项目根目录下的模块缓存。
- `persistent_state` 只存放类定义来自不会被重载的模块的对象，例如基础容器、连接池与第三方库实例。禁止存放项目内部自定义类的实例：热重载后新旧模块中的类对象不同，对新模块而言旧实例无法通过 `isinstance` 判断与 Pydantic 校验。
- 业务代码不得调用 `signal.signal` 注册 SIGTERM 或 SIGINT 的处理器。引擎依靠这两个信号优雅停机，一旦被覆盖，进程将不再响应停止信号，只能强制终止。

## 10. 落地路线

### 阶段 0：spike（1 周，门禁）

验证第 4.3 节的风险，通过后才进入 MVP 开发。**阶段 0 已完成**，以下各项全部验证通过，详细数据见 `.pi/artifacts/pyrox-spike-report.md`。

- bin 形态显式配置 PyConfig 初始化解释器，标准库、`sys.executable` 与第三方 C 扩展（numpy）均正常；不显式配置时会以 `Failed to import encodings module` 崩溃，已复现。
- 事件循环所在线程：事件循环独占主线程，所有 Python handler 在主线程上执行；Tokio 工作线程通过 `scope` 与 `into_future` 调用 Python；模块导入提交到事件循环线程执行。
- 热重载过程中进行中的请求正常完成，并以开始时的旧版本完成；重载后新模块能正常使用 `persistent_state` 中的基础容器与第三方库实例，项目自定义类的实例则出现类型身份撕裂，已复现。
- SIGINT 与 SIGTERM 由引擎处理并完成在途请求的排空。业务代码在运行时覆盖信号处理器后引擎失效，已复现，据此确立 2.2 节第 3 条与第 9 节的红线。
- 压测：I/O 等待型、CPU 循环型 Python handler 与纯 Rust 路由的 QPS 与 p99，见 4.3 节。
- 在现有 Axum 项目的 `Router` 上通过 `fallback_service` 挂载 Pyrox 子框架，静态路由的吞吐量不受影响。
- whl 形态以 `python -m` 启动，线程模型、热重载与优雅停机均与 bin 形态一致。

spike 未覆盖、顺延到后续阶段验证的内容：PyTorch 与 CUDA 的导入耗时（阶段 2）；ConfigMap 的符号链接切换（阶段 5）；Linux 容器中 libpython 的路径定位与目录包的启动脚本（阶段 3）；Python 同步函数中 contextvars 的可用性，它影响 OpenTelemetry 上下文向 Python 的传递（阶段 4）；开发模式下第二次 Ctrl+C 立即退出。

### 阶段 1–5：MVP

| 阶段 | 内容 | 预估 |
|---|---|---|
| 1 | `Upstream.remote` 转发 + `Upstream.local` + 加权分流；拓扑快照放入 ArcSwap，并经 `fallback_service` 挂载。**已完成** | 2 周 |
| 2 | Python 声明式配置 + Pydantic 校验 + 影子加载 + 项目内模块重载；本地文件监听。**已完成** | 2 周 |
| 3 | `pyrox init` / `adopt` / `add-rust` / `serve` / `build --target bin` 与 `--target whl`；`pyrox-core` 预编译 wheel 与宿主二进制的发布流程。**已完成** | 1.5 周 |
| 4 | OpenTelemetry：Rust 过滤器与 Python handler 的 span 与上下文传递。**已完成** | 1 周 |
| 5 | ConfigMap 目录监听、双栖工程的 `build --target bin`、SDK 双模构建与导入查找器、`new-plugin` / `stubgen` / `publish-plugin` | 2 周 |

后置：WebSocket、WAF、EWMA、健康检查、PyTorch 推理、`python_guard`、`on_response_chunk`。

## 11. 本稿派生、需确认的决策

以下为本稿根据评审意见与已确认决策推导出的事项，尚未经明确拍板：

1. `pyrox init` 默认生成纯 Python 工程，`--rust` 生成双栖工程；双栖工程要求本机有 Rust 环境与工具链。
2. 内置 SDK 的清单由内核组维护；清单之外的 Rust 代码必须放在双栖工程内。
3. SDK 接入统一为"内存实例化 + 导入查找器"，不使用 `append_to_inittab!`。
4. 引擎内嵌的模块采用顶层名称（`pyrox_host`、`pyrox_redis`），`pyrox.*` 保持纯 Python 包。
5. 纯 Python 工程的 bin 形态使用内核组预编译的宿主二进制；`pyrox build --target bin` 输出目录包（二进制、`.venv` 与启动脚本），不单独分发二进制。
6. 业务代码与配置默认随制品发布；需要 ConfigMap 热更新时使用 `--config-dir external`。
7. PyTorch 推理保留为可选能力，默认推荐 `Upstream.remote`。
8. 废除 `pyrox add-plugin` 与 `-t bundle`，由 `new-plugin` / `stubgen` / `publish-plugin` 与三种工程形态取代。
9. bin 形态在 Linux 上默认动态链接 libpython；`--static-python` 仅作为无第三方 C 扩展场景下的可选项。
10. 项目有纯 Axum、混合、纯 Python 三种形态，相邻形态可双向渐进迁移；`pyrox adopt` 用于把既有 Axum 项目接入 Pyrox，反向迁移不需要专门的命令。
11. 阶段 0 的 spike 已完成，全部验证项通过，可以进入 MVP 开发。**已批准。** spike 对本文的四处修正已并入正文，分别是 6.3 节的 Cargo 特性契约、6.6 节的静态链接范围、2.2 节的信号规则和 CPython 版本表述。
12. 公共 PyPI 上已有同名的无关包 `pyrox`。发布前需决定：仅在内部 PyPI 发布并把内部索引配置为优先，还是为公开发布调整包名。
13. `pyrox adopt` 不会修改已有的 Rust 源文件，而是生成接入说明；它引用的 `Engine::pyrox_service()` 与 `Engine::shutdown()` 两个接口尚未实现，需在后续阶段提供。
14. 链路追踪的导出目标需要确定：目前只有标准输出导出器，生产环境需要接入 OTLP，并通过环境变量或配置文件指定导出地址。
