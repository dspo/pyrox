# Pyrox

Rust（Axum）承载 HTTP 与静态文件，嵌入的 CPython 运行业务逻辑：用 Python 写路由、过滤器和 handler，用 Rust 写高性能 SDK，两者在同一进程内直接调用，没有网络开销。

```
Axum Router ──> 过滤器（Python）──> handler（Python）──> SDK（Rust）
                 rewrite / access       签名绑定参数        签名、HTTP、JSON 都在 Rust
                 header_filter / log    ctx.state 共享      存根自动生成，IDE 可补全
```

## 安装

需要 Rust 工具链、Python 3.14+、[uv](https://docs.astral.sh/uv/)。

```bash
cargo install --git https://github.com/dspo/pyrox cargo-pyrox
```

`pyrox` 命令负责创建工程、启动开发服务器、构建与安装 SDK。

## 快速开始

```bash
pyrox init myapp && cd myapp
pyrox serve
```

打开 http://127.0.0.1:8080/api/hello 看到 `{"message": "hello, world"}`。修改 `app/handlers/views.py`，保存后立即生效，不需要重启。

生成的工程：

```
myapp/
├── app/
│   ├── handlers/views.py          业务 handler
│   └── config/gateway_config.py   路由声明
├── tests/test_app.py              pytest，直接起服务就能跑
└── pyproject.toml
```

## 命名空间

按开发者正在做什么分包，而不是按实现机制：

| 包 | 用途 |
|---|---|
| `pyrox.http` | 写 handler：路由装饰器、`Request` / `Response`、过滤器、依赖、链路追踪 |
| `pyrox.gateway` | 配置网关：`GatewayConfig` / `Route` / `Service` / `Upstream` |

顶层 `pyrox` 不导出任何符号，导入路径必须写明子包。看到 `from pyrox.gateway import Route` 就知道这是网关配置，看到 `from pyrox.http import get` 就知道这是接口。

## 写路由

两种等价的写法，可以混用。

**装饰器**：路由与 handler 放在一起，适合大多数接口。

```python
from pyrox.http import get

@get("/api/users/{user_id}")
async def get_user(user_id: int, verbose: bool = False) -> dict:
    return {"user_id": user_id, "verbose": verbose}
```

**显式定义**：`Route -> Upstream`，适合需要把路由与实现分开组织的场景。

```python
from pyrox.gateway import GatewayConfig, Route, Upstream

CONFIG = GatewayConfig(routes=[
    Route(path="/api/users/{user_id}", methods=["GET"], upstream=Upstream.local(get_user)),
])
```

参数按签名绑定：路径参数、查询参数按名字和类型自动转换，类型不符返回 400。请求体用 Pydantic 模型声明，校验失败返回 422。

```python
from pydantic import BaseModel

class CreateUser(BaseModel):
    name: str
    email: str

@post("/api/users")
async def create_user(body: CreateUser) -> dict:
    return {"created": body.name}
```

需要读请求头、请求体或客户端地址时，用 `Request` 对象。

## 过滤器

过滤器按阶段介入请求生命周期，与 APISIX 的插件同构：一个类，按阶段命名方法。

```python
from pyrox.http import Filter, get

class AuthFilter:
    async def access(self, ctx):
        if ctx["headers"].get("authorization") != "Bearer secret":
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        ctx["state"]["user"] = {"id": 1}       # 写入状态，handler 可读

@get("/api/me", filters=[AuthFilter()])
async def me(user = state("user")) -> dict:
    return user
```

六个阶段：`rewrite`、`access`、`balancer`、`header_filter`、`body_filter`、`log`。`rewrite` 与 `access` 返回 `Response` 时请求立即结束；其余阶段用于修改响应或记录。

`ctx["state"]` 在整个请求生命周期内共享：过滤器写入，handler 用 `state("key")` 读取，是同一个对象。可以放任何 Python 对象，不需要序列化。

过滤器可以挂在 `Route`、`Service` 或 `GatewayConfig(filters=[...])`（全局）上。

## 用 Rust 写 SDK

性能敏感的部分用 Rust 实现，通过 `#[pyrox::sdk]` 暴露给 Python。开发者只写纯 Rust 的方法，PyO3 的细节由宏处理。

```bash
pyrox add-rust        # 给现有工程加一个 SDK crate
```

编辑 `crates/myapp_sdk/src/lib.rs`：

```rust
#[pyrox::class]
#[derive(Clone)]
pub struct Client { base: i64 }

#[pyrox::sdk(name = "myapp_sdk")]
impl Client {
    #[new]
    fn new(base: Option<i64>) -> PyResult<Self> {
        Ok(Client { base: base.unwrap_or(0) })
    }

    async fn add(&self, a: i64, b: i64) -> Result<i64, pyrox_rt::sdk::SdkError> {
        Ok(a + b + self.base)
    }
}
```

构建并安装到 `.venv`：

```bash
cargo pyrox develop
```

之后在 Python 里直接用，IDE 能补全、能检查类型：

```python
import myapp_sdk

sdk = myapp_sdk.Client(10)
result = await sdk.add(1, 2)   # 13
```

SDK 的单元测试不需要起服务：`import myapp_sdk` 直接调用，`asyncio.run` 就能 `await`。

### 返回结构化数据

用 `#[derive(PyTypedDict)]` 把 Rust 结构体变成 Python 的 TypedDict，存根自动生成，IDE 知道每个字段的类型。

```rust
#[derive(Serialize, PyTypedDict)]
pub struct Goods {
    /// 商品名称。
    pub name: String,
    pub price: f64,
    pub tags: Vec<String>,
    pub note: Option<String>,   // → NotRequired[str | None]
}

async fn get_goods(&self, id: str) -> Result<Goods, SdkError> { ... }
```

Python 侧 `resp["name"]`、`resp["tags"][0]` 都有精确的类型，拼错字段会报错。

## 入口

Rust 侧的 `src/main.rs` 只声明 SDK 并启动，不出现 PyO3：

```rust
fn main() {
    if let Err(e) = pyrox::Engine::from_env().sdk(myapp_sdk::SDK).run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
```

纯 Python 工程没有这一步，`pyrox serve` 直接用预编译的引擎。

## 类型检查

存根由宏生成并随 SDK 安装，`pyright` 或任何 IDE 都能检查业务代码：

```bash
pyright app/
```

## 目录约定

`Engine::from_env()` 按以下约定定位，不需要配置：

| 路径 | 内容 |
|---|---|
| `app/handlers/` | 业务 handler（Python 包） |
| `app/config/gateway_config.py` | 路由声明 |
| `crates/<name>_sdk/` | Rust SDK，可选 |
| `.venv/` | Python 环境，由 `pyrox serve` 创建 |

## 设计文档

架构决策与实现细节见 [rfc-pyrox.md](rfc-pyrox.md)。
