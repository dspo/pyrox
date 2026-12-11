//! pyrox-host 的命令行参数。

pub struct Args {
    pub project_dir: String,
    pub listen: String,
    pub config_dir: String,
    pub module: String,
    pub app_dir: String,
}

/// 解析参数：`<项目目录> [--listen 地址] [--config 目录] [--module 模块名] [--app 目录]`。
/// 不依赖 clap，宿主二进制保持轻量。
pub fn parse() -> Args {
    let mut args = Args {
        project_dir: ".".to_string(),
        listen: "127.0.0.1:8080".to_string(),
        config_dir: "config".to_string(),
        module: "gateway_config".to_string(),
        app_dir: "app".to_string(),
    };
    let mut positional = 0;
    let mut it = std::env::args().skip(1).peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--listen" => args.listen = it.next().unwrap_or_default(),
            "--config" => args.config_dir = it.next().unwrap_or_default(),
            "--module" => args.module = it.next().unwrap_or_default(),
            "--app" => args.app_dir = it.next().unwrap_or_default(),
            other if !other.starts_with("--") => {
                if positional == 0 {
                    args.project_dir = other.to_string();
                }
                positional += 1;
            }
            other => eprintln!("忽略未知参数 {other}"),
        }
    }
    args
}
