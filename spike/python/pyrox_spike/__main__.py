"""`python -m pyrox_spike <project_dir>`：创建事件循环后把控制权移交给 Rust 引擎。"""
import asyncio
import sys

from pyrox_spike import _native


def main() -> None:
    project_dir = sys.argv[1] if len(sys.argv) > 1 else "."
    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    try:
        _native.serve(loop, project_dir)
    finally:
        # 引擎完成排空后返回；控制权不再交回解释器做业务收尾。
        loop.close()


if __name__ == "__main__":
    main()
