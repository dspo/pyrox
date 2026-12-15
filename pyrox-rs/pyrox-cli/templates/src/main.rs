//! 应用入口：声明 SDK，启动引擎。路由与业务代码在 app/ 下，由 Python 编写。

fn main() {
    if let Err(e) = pyrox::Engine::from_env().sdk({{ident}}::SDK).run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
