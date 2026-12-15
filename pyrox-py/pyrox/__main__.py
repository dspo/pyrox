"""`python -m pyrox <项目目录> [--listen 地址]`：纯 Python 工程的入口。

引擎由 pyrox-core 的预编译 wheel 提供；这里创建事件循环后把控制权移交引擎，
引擎在完成优雅停机后退出进程。
"""
import argparse
import asyncio
import sys


def main() -> int:
    parser = argparse.ArgumentParser(prog="pyrox", description="启动 Pyrox 网关")
    parser.add_argument("project_dir", nargs="?", default=".", help="项目目录，需包含 app/config/ 与 app/handlers/")
    parser.add_argument("--listen", default="127.0.0.1:8080", help="监听地址")
    parser.add_argument("--config", default=None, help="配置目录（相对项目目录）；缺省时按约定查找")
    parser.add_argument("--module", default=None, help="配置模块名；缺省时按约定查找")
    args = parser.parse_args()
    # 配置模块按优先级：app/config/gateway_config.py（显式网关配置）→ app/handlers（app 变量）。
    # 与 Rust 侧 Engine::from_env() 的约定一致。
    if args.config is None or args.module is None:
        import os

        explicit = os.path.join(args.project_dir, "app", "config", "gateway_config.py")
        if os.path.exists(explicit):
            args.config, args.module = args.config or "app/config", args.module or "gateway_config"
        else:
            args.config, args.module = args.config or "app", args.module or "handlers"

    try:
        import pyrox_core  # 预编译的引擎，来自 pyrox-core 的 wheel
    except ImportError as e:
        print(f"无法导入 pyrox_core，请确认已安装 pyrox-core：{e}", file=sys.stderr)
        return 1

    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    try:
        pyrox_core.serve(loop, args.project_dir, args.config, args.module, args.listen)
    finally:
        # 引擎完成排空后返回；控制权不再交回解释器做业务收尾。
        loop.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
