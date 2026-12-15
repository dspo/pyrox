"""端到端测试：先 pyrox serve 启动服务，再运行 pytest。"""
import json
import urllib.parse
import urllib.request

BASE = "http://127.0.0.1:8080"


def get(path: str, **params) -> dict:
    query = urllib.parse.urlencode(params)
    with urllib.request.urlopen(f"{BASE}{path}?{query}", timeout=5) as resp:
        return json.loads(resp.read())


def test_hello_default():
    assert get("/api/hello") == {"message": "hello, world"}


def test_hello_with_name():
    assert get("/api/hello", name="pyrox") == {"message": "hello, pyrox"}


def test_path_and_query_params():
    assert get("/api/echo/red", verbose="true") == {"tag": "red", "verbose": True}
