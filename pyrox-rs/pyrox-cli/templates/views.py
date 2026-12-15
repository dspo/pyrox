"""业务 handler。修改本文件后引擎会自动重新加载，无需重启。"""
from pyrox.http import App

app = App()


@app.get("/api/hello")
async def hello(name: str = "world") -> dict:
    """路径参数与查询参数按签名绑定：name 来自 ?name=...，类型由注解保证。"""
    return {"message": f"hello, {name}"}


@app.get("/api/echo/{tag}")
async def echo(tag: str, verbose: bool = False) -> dict:
    """{tag} 是路径参数；verbose 从查询字符串解析为布尔值。"""
    return {"tag": tag, "verbose": verbose}
