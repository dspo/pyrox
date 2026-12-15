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

生成的 `app/handlers/views.py`：

```python
from pyrox.http import App

app = App()

@app.get("/api/hello")
async def hello(name: str = "world") -> dict:
    return {"message": f"hello, {name}"}
```

引擎从 `app` 变量读取路由，不需要配置文件。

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

所有公开 API 都在 `pyrox.http` 一个包里，`__all__` 按三组排列：

| 组 | 符号 |
|---|---|
| 应用与路由 | `App`、`Router`、`Route`、`Service`、`Upstream`、`Node`、`WeightedTarget`、`GatewayConfig`、`StaticFiles` |
| 请求与响应 | `Request`、`Response`、`JSONResponse`、`HTMLResponse`、`PlainTextResponse`、`StreamingResponse`、`RedirectResponse`、`HTTPException`、`WebSocketException`、`status` |
| 参数与依赖 | `Query`、`Path`、`Header`、`Cookie`、`Body`、`Form`、`File`、`UploadFile`、`Depends` |
| 过滤器与追踪 | `Filter`、`CorsLayer`、`CompressionLayer`、`HTTPSRedirectLayer`、`TrustedHostLayer`、`state`、`span`、`current_trace_id` |

顶层 `pyrox` 不导出任何符号。

## 写路由

两种等价的写法，可以混用。

路由挂在 `app` 上，参数按签名绑定：路径参数、查询参数按名字和类型自动转换，类型不符返回 400。请求体用 Pydantic 模型声明，校验失败返回 422。

```python
from pydantic import BaseModel

class CreateUser(BaseModel):
    name: str
    email: str

@post("/api/users")
async def create_user(body: CreateUser) -> dict:
    return {"created": body.name}
```

需要读请求头、请求体或客户端地址时，用 `Request` 对象。`req.url` 是完整 URL（`http://host/path?query`），`req.base_url` 是 `http://host/`；`req.query` 对同名参数只保留一个，需要全部值时用 `req.query_list`（`dict[str, list[str]]`）。请求头同理：`req.headers.get("X-Forwarded-For")` 只取第一个值，`req.headers.get_list("X-Forwarded-For")` 取同名头的全部值，`req.headers.multi_items()` 取全部 `(name, value)` 对，顺序都按出现顺序保留。`req.auth` 是 `Authorization: Basic` 的解析结果：`(username, password)` 元组，没有、不是 Basic 或格式不合法时为 `None`（与 Starlette 的 `Request.auth` 一致；Bearer 等业务身份仍用 `auth_subject()`）。

查询参数可以声明为列表：`?tags=a&tags=b` 绑定为 `["a", "b"]`，元素类型由注解转换，`Query(min_length=...)` 等约束作用于元素个数。`Query()` 标记可以省略，`tags: list[str] = []` 与 `Annotated[list[str], Query()] = []` 行为相同（`tuple` / `set` / `frozenset` 也支持）:

```python
from typing import Annotated
from pyrox.http import Query, get

@get("/api/items")
async def items(tags: list[str] = [], ids: Annotated[list[int], Query()] = []):
    return {"tags": tags, "ids": ids}
```

请求头也可以声明为列表（与 FastAPI 一致）：`x_forwarded_for: Annotated[list[str], Header()]` 取同名头的全部值，`X-Forwarded-For: a, b` 这种逗号分隔的值也拆开并去掉首尾空白。`Header()` 没有给 `alias` 时参数名中的下划线转为连字符（`x_token` 读 `X-Token` 头），需要保留字面名称时写 `Header(convert_underscores=False)`:

```python
@app.get("/api/forwarded")
async def forwarded(x_forwarded_for: Annotated[list[str], Header()] = [], x_token: Annotated[str | None, Header()] = None):
    return {"hops": x_forwarded_for, "token": x_token}
```

响应除了返回字典（序列化为 JSON）之外，还可以返回 `Response` 对象或它的快捷方式：`JSONResponse`、`HTMLResponse`、`PlainTextResponse`、`RedirectResponse`。`JSONResponse(data, status_code=200, headers=None, media_type="application/json")` 的 `Content-Type` 默认是 `application/json`（不带 charset），`application/problem+json` 这类厂商类型通过 `media_type` 传入。`StreamingResponse(content)` 接受同步或异步迭代器，逐块产出 `bytes` 或 `str`；目前引擎先把迭代器读完再一次性发送（简化版），真正的流式响应体见 RFC 待办。

```python
from pyrox.http import get, HTMLResponse, StreamingResponse

@get("/page")
async def page():
    return HTMLResponse("<h1>hello</h1>")

@get("/events")
async def events():
    async def gen():
        yield b"data: 1\n\n"
        yield b"data: 2\n\n"
    return StreamingResponse(gen(), media_type="text/event-stream")
```

路由可以命名，再用 `app.url_for` 按名字反查路径（对应 FastAPI 的 `url_path_for`）：

```python
@app.get("/users/{id}", name="user")
async def user(id: int): ...

app.url_for("user", id=42)   # "/users/42"
```

路由和 `include` 都可以带上**路由级依赖**（对应 FastAPI 的 `dependencies=[...]`）：它们在 handler 的参数之前执行，返回值丢弃，抛出异常则短路，handler 不会执行。`app.include(router, prefix=..., dependencies=[...])` 把依赖追加到合并进来的每条路由上：

```python
async def verify_token(token: Annotated[str | None, Header(alias="X-Token")] = None):
    if token != "secret":
        raise HTTPException(403, {"error": "forbidden"})

@app.get("/admin", dependencies=[Depends(verify_token)])
async def admin(): ...

app.include(admin_router, prefix="/admin", dependencies=[Depends(verify_token)])
```

### Cookie

`Response.set_cookie()` / `delete_cookie()` 与 Starlette、FastAPI 同名同参：

```python
@app.post("/login")
async def login(body: Login) -> Response:
    resp = JSONResponse({"ok": True})
    resp.set_cookie("session", token, max_age=3600, httponly=True, samesite="lax")
    resp.set_cookie("theme", "dark")      # 同一个响应上多次调用会追加多条 Set-Cookie
    return resp

@app.post("/logout")
async def logout() -> Response:
    resp = JSONResponse({"ok": True})
    resp.delete_cookie("session")         # Max-Age=0、Expires 为纪元起点
    return resp
```

参数：`key`、`value`、`max_age`（秒）、`expires`（纪元秒数或 `datetime`，按 GMT 格式化）、`path="/"`、`domain`、`secure`、`httponly`、`samesite`（只能是 `"lax"` / `"strict"` / `"none"`，其他值抛 `ValueError`）。handler 声明 `res: Response` 参数时也可以在它上面调用，返回字典时 Cookie 一并带到响应上。不需要手写 `res.headers["Set-Cookie"] = "..."`——`headers` 是字典，存不下重复的键。

### 静态文件

与 FastAPI 的写法一致，`app.mount(prefix, StaticFiles(directory=...), name=...)` 把一个目录挂到路径前缀下：

```python
from pyrox.http import App, StaticFiles

app = App()
app.mount("/static", StaticFiles(directory="static"), name="static")

app.url_for("static", path="css/app.css")   # "/static/css/app.css"
```

`directory` 相对配置文件所在的目录解析（与 `Upstream.static` 一致，例如 `"../web/dist"`）。挂载点下的请求路径去掉前缀后对应目录中的文件（`/static/css/app.css` -> `static/css/app.css`），`/static` 与 `/static/` 返回目录的 `index.html`，未命中的路径返回 404。前端整体作为站点根时仍用 `Route(path="/*", upstream=Upstream.static(directory="../web/dist"))`，此时请求路径原样映射到目录。

## 异常处理器

`@app.exception_handler(...)` 把异常映射为响应（对应 FastAPI 的同名 API）。键可以是异常类，也可以是 `int` 状态码（匹配 `HTTPException.status_code`）:

```python
from pyrox.http import App, JSONResponse

class ItemNotFound(Exception): ...

app = App()

@app.exception_handler(ItemNotFound)
async def item_not_found(exc: ItemNotFound) -> JSONResponse:
    return JSONResponse({"error": "not_found", "detail": str(exc)}, status_code=404)

@app.exception_handler(418)
async def teapot(exc):
    return JSONResponse({"error": "teapot", "detail": exc.detail}, status_code=418)
```

处理器在 handler **或依赖**抛出匹配的异常时生成响应。类键按 `type(exc).__mro__` 找最近的匹配类，更具体的子类优先；签名可以是 `handler(exc)` 或 `handler(exc, request)`，同步或 async，返回值走正常的响应转换（字典序列化为 JSON，`Response` 对象按其内容构造）。没有匹配的处理器的异常原样抛出，由引擎按 500 处理（`ParameterError` 仍走 400 / 422）；处理器本身抛出的异常向上传递。路由只能捕获**注册时**已存在的处理器：注册会把处理器快照到每条已有的路由上。

WebSocket handler 主动关闭连接时抛 `WebSocketException(code=..., reason=...)`，关闭码常量在 `pyrox.status`（如 `status.WS_1008_POLICY_VIOLATION`）。`await socket.accept()` 之后抛出会以给定 `code` / `reason` 发送 Close 帧；pyrox 的握手在 handler 运行前已由引擎完成（`accept()` 是兼容用的 no-op），因此在 `accept()` 之前抛出时无法拒绝握手，会立即以 `1002`（协议错误）关闭连接。

## 依赖注入

依赖是一个普通函数，签名与 handler 用同一套规则：可以用参数标记（`Header()`、`Query()`），也可以依赖其他依赖，因此可以嵌套。

```python
from collections.abc import AsyncIterator
from typing import Annotated
from pyrox.http import App, Depends, Header, HTTPException

app = App()

async def get_token(token: Annotated[str | None, Header(alias="X-Token")] = None) -> str | None:
    return token

async def get_user(token: Annotated[str | None, Depends(get_token)]) -> dict:
    if not token:
        raise HTTPException(401, {"error": "未登录"})
    return {"token": token}

async def get_db() -> AsyncIterator[dict]:
    db = connect()          # 请求开始时执行
    try:
        yield db
    finally:
        db.close()          # handler 返回后、响应发出前执行

@app.get("/me")
async def me(user: Annotated[dict, Depends(get_user)], db: Annotated[dict, Depends(get_db)]) -> dict:
    return {"user": user}
```

- **缓存**：同一请求中相同的依赖函数只执行一次，结果共享给所有引用它的参数。`Depends(fn, use_cache=False)` 关闭。
- **`yield` 依赖**：生成器函数，`yield` 之前是获取资源，之后是清理；handler 抛异常时也会清理。
- **短路**：依赖中抛 `HTTPException` 直接结束请求，handler 不会执行。

## 流式响应与文件

响应头先发出，内容逐块发送（`Transfer-Encoding: chunked`），内存占用只有一块的大小：

```python
from collections.abc import AsyncIterator
from pyrox.http import App, StreamingResponse, FileResponse

app = App()

@app.get("/events")
async def events() -> StreamingResponse:
    async def gen() -> AsyncIterator[bytes]:
        for i in range(10):
            await asyncio.sleep(0.5)
            yield f"data: {i}\n\n".encode()      # text/event-stream
    return StreamingResponse(gen(), media_type="text/event-stream")

@app.get("/download/{name}")
async def download(name: str) -> FileResponse:
    return FileResponse(f"exports/{name}.csv")    # 按块读取，Content-Disposition: attachment
```

`StreamingResponse(content)` 接受同步或异步迭代器，产出 `bytes` / `str` / `memoryview`；迭代器耗尽或客户端断开时引擎调用 `aclose()` / `close()`，生成器的 `finally` 会执行。`FileResponse(path)` 按扩展名猜测 `media_type`，`filename=` 指定下载名。

## 后台任务

响应发出之后才执行的任务，例如发邮件、写审计日志：

```python
from pyrox.http import App, BackgroundTasks

app = App()

@app.post("/notify")
async def notify(tasks: BackgroundTasks, body: Notification) -> dict:
    save(body)
    tasks.add_task(send_email, body.email)   # 响应发出后执行，不阻塞响应
    return {"ok": True}
```

任务在 handler 返回、响应已经发出后开始执行；handler 抛异常时不会执行。同步函数与 async 函数都可以，任务中的异常记录到 `pyrox` logger，不影响响应。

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

六个阶段：`rewrite`、`access`、`balancer`、`header_filter`、`body_filter`、`log`。`rewrite` 与 `access` 返回 `Response` 时请求立即结束；其余阶段用于修改响应或记录。`header_filter` 在 `ctx["response_headers"]` 上增删响应头（`ctx["response_status"]` 是状态码），返回 `None` 或返回 `ctx` 都可以；多个过滤器依次执行，后一个看到的是前一个修改后的响应头。

`ctx["state"]` 在整个请求生命周期内共享：过滤器写入，handler 用 `state("key")` 读取，是同一个对象。可以放任何 Python 对象，不需要序列化。

`rewrite` 阶段可以用 `ctx["set_headers"]`（`dict[str, str]`）与 `ctx["del_headers"]`（`list[str]`）修改转发到远程上游（`Upstream.remote`）的请求头：`set_headers` 覆盖同名头（包括 `Host`，在 `pass_host` 之后生效），`del_headers` 删除同名头。它们只影响转发，本地 handler 的 `req.headers` 看到的仍是原始请求头。

过滤器可以挂在 `Route`、`Service` 或 `GatewayConfig(filters=[...])`（全局）上。

### CORS

`CorsLayer` 与 FastAPI 的同名同参，在 pyrox 里是一个过滤器（`App(filters=[...])` 里的裸对象自动包装为 `Filter`）:

```python
from pyrox.http import App, CorsLayer

app = App(filters=[CorsLayer(
    allow_origins=["https://app.example.com"],
    allow_credentials=True,
    allow_methods=["GET", "POST"],
    allow_headers=["X-Token"],
    max_age=600,
    expose_headers=["X-Total"],
)])
```

- **预检**：`OPTIONS` 且带 `Access-Control-Request-Method` 头的请求在 `access` 阶段直接返回 204 与全部 CORS 头，不进入 handler。`allow_origins` 支持 `*`、精确的 origin 与 `https://*.example.com` 形式的通配符；`allow_methods=["*"]` 与空的 `allow_headers` 表示全部允许（预检时回显请求的方法与头），请求的方法或头不在列表内时不返回对应的 `Allow-*` 头，浏览器据此拒绝。
- **实际请求**：`header_filter` 阶段加 `Access-Control-Allow-Origin`（`allow_origins` 不是 `["*"]`、或带凭据时回显请求的 `Origin` 并加 `Vary: Origin`）、`Access-Control-Allow-Credentials`（`allow_credentials=True`）与 `Access-Control-Expose-Headers`。

过滤链上有 `access` 阶段的过滤器时，引擎会为路由补注册 `OPTIONS` 方法，预检请求才能到达过滤器（否则 Axum 在过滤器之前就返回 405）。

### HTTPS 重定向与 Host 校验

`HTTPSRedirectLayer` 与 `TrustedHostLayer` 对应 Starlette 的 `HTTPSRedirectMiddleware` / `TrustedHostMiddleware`，配置描述符在 Rust 侧生效：

```python
from pyrox.http import App, HTTPSRedirectLayer, TrustedHostLayer

app = App(
    https_redirect=HTTPSRedirectLayer(),
    trusted_hosts=TrustedHostLayer(allowed_hosts=["example.com", "*.example.com"]),
)
```

- `HTTPSRedirectLayer`：请求 URI scheme 为 `https` 或带 `X-Forwarded-Proto: https` 时放行；否则返回 `301`，`Location: https://{Host}{path_and_query}`。挂在路由器最外层（CORS、压缩与业务逻辑之外）。不处理 WebSocket 升级请求。
- `TrustedHostLayer`：只允许 `allowed_hosts` 中的 Host（默认 `["*"]`，全部允许）；`*.example.com` 只匹配一级子域名（`a.example.com`，不匹配 `example.com`、`a.b.example.com`）；Host 不匹配返回 `400`。校验在 HTTPS 重定向之内（先重定向，再校验 Host）。

## 测试

`pyrox.testing.Client` 在进程内把 HTTP 请求分发给引擎，不开端口、不起进程、不注册热重载，对标 FastAPI 的 `TestClient`。它不是测试框架，用 pytest、unittest 写断言即可：

```python
from pyrox.testing import Client
from app.handlers import app

client = Client(app)                                  # 加载一次拓扑，后续请求复用
r = client.get("/api/goods?limit=5", cookies={"xmj_session": token})
assert r.status_code == 200
assert r.json()["items"][0]["name"] == "..."

r = client.post("/api/login", json={"phone": "139000000", "password": "xmj123456"})
assert "xmj_session" in r.cookies
```

- `Client(app)` 从 `App` 实例读取 `routes` / `cors` / `compress` / `https_redirect` / `trusted_hosts` 构造拓扑，不需要 `gateway_config.py`；`Client(gateway_config)` 也接受 `GatewayConfig`（需要 `Service`、静态文件等时用）。`config_dir=` 指定静态目录相对路径的基准目录（默认当前工作目录），`base_url=` 是请求前缀与默认 `Host`（默认 `http://testserver`）。
- `request()` / `get()` / `post()` / `put()` / `patch()` / `delete()` / `head()` / `options()` 支持 `params`、`headers`、`cookies`、`json`、`data`、`files`、`content`；`files={"file": ("a.txt", b"abc")}` 编码为 `multipart/form-data`，handler 收到 `UploadFile`。
- 返回的 `Response` 有 `status_code`、`headers`（与 `pyrox.http.Headers` 同一类型：大小写不敏感、`get_list` 取同名多值、`multi_items` 取全部对）、`text`、`content`、`json()` 与 `cookies`。流式响应（`StreamingResponse` / `FileResponse`）会完整读完再返回。
- 会话 Cookie：响应里的 `Set-Cookie` 自动保存到 `client.cookies`，后续请求自动带上；本次请求的 `cookies=` 可覆盖同名会话 Cookie（与 `requests.Session` / `httpx.Client` 的语义一致）。
- 请求走与真实请求完全相同的分发链路：Axum 路由匹配、过滤器、依赖注入（含 `yield` 依赖清理）、`BackgroundTasks`、`response_model`、异常处理器、`HTTPException(headers)`、CORS 与压缩层。`BackgroundTasks` 的任务在 `request()` 返回后继续在后台事件循环上执行，需要等待其完成时调用 `client.wait_for_background_tasks()`。
- 第一版不支持 WebSocket 与 `Upstream.remote`：命中时抛 `NotImplementedError`。
- 测试数据库的隔离由测试框架负责（例如 Django + `pytest-django`）。`Client` 加载拓扑时会导入 handler 模块并执行其中的初始化代码（如 `runtime.ensure_django()` 连接数据库），请先把 `DATABASE_URL` 指向测试库。

## 用 Rust 写 SDK

性能敏感的部分用 Rust 实现，通过 `#[pyrox::sdk]` 暴露给 Python。开发者只写纯 Rust 的方法，PyO3 的细节由宏处理。

```bash
pyrox add-rust        # 给现有工程加一个 SDK crate
```

生成的工程布局：

```
myapp/
├── app/                            # Python 业务代码
├── crates/myapp_sdk/               # Rust SDK，只有 src/ 与 Cargo.toml
├── python/                         # 全部 SDK 的 Python 包
│   ├── pyproject.toml              # 一个，不需要 maturin
│   └── src/myapp_sdk/              # 宏生成 .py / .pyi，pyrox develop 编译 .so——整个 src/ 已 gitignore
└── src/main.rs
```

多个 SDK 时在 `crates/` 下再加一个 crate（依赖 `pyrox` 宏 crate、`crate-type` 含 `cdylib`），`pyrox develop` 会自动识别并各自打包安装。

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
