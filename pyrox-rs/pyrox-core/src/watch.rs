//! 文件监听：发现磁盘上的配置文件或业务代码发生变化时，发出"需要重新加载"的信号。
//!
//! 本模块只负责"发现变化并发出信号"。收到信号后如何重新加载，由调用方决定。
//!
//! 信号是 `()`：只表示"有东西变了"，不携带是哪个文件变了的信息。配置热更新
//! 需要的是"重新读一遍"，而不是针对单个文件的增量处理，所以不需要事件详情。

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::JoinHandle;

use notify::{EventKind, RecursiveMode, Watcher};
use tokio::sync::mpsc::Sender;

/// 监听若干目录，文件发生变化时向 `tx` 发送消息。
/// 监听器在自己的线程上运行，这个线程在返回的 JoinHandle 对应的任务结束前一直存活，
/// 调用方应当保持这个 JoinHandle 存活，不要 drop 它（drop 不会终止线程，但会让线程句柄丢失）。
///
/// 只监听目录这一层（不含子目录）。目录下文件的新建与修改会触发信号，
/// 删除、访问等其他事件不触发。监听器创建失败或某个目录无法监听时返回 `Err`，
/// 此时不会启动监听线程。
pub fn watch_dirs(dirs: Vec<PathBuf>, tx: Sender<()>) -> Result<JoinHandle<()>, String> {
    // 监听器必须在它自己的线程上创建，并一直活到那个线程结束（见下面的注释）。
    // 所以创建与 `watch` 都发生在线程里，这里用一条 std 通道等它报告"已开始监听"。
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let handle = std::thread::Builder::new()
        .name("pyrox-watch".to_string())
        .spawn(move || {
            // 监听器绑定为这个线程函数的局部变量。它只在作用域结束时被 drop，
            // 而下面的 `loop` 永不返回，作用域永远不会结束，所以它一直活着。
            // 注意：不要把创建监听器的那段代码抽成另一个函数再返回 `()`，
            // 那样监听器会在那个函数返回时被 drop。
            let mut watcher = match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return };
                if matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    // 通道满时直接丢弃这次信号，不阻塞监听线程。
                    let _ = tx.try_send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("创建文件监听器失败: {err}")));
                    return;
                }
            };

            for dir in &dirs {
                // 后端未必拒绝不存在的路径（macOS 的 FSEvents 就接受），所以先自己检查，
                // 保证"目录不存在"一定是一个带路径的 Err。
                if !dir.is_dir() {
                    let _ = ready_tx.send(Err(format!("监听目录不存在: {}", dir.display())));
                    return;
                }
                if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                    let _ = ready_tx.send(Err(format!("无法监听目录 {}: {err}", dir.display())));
                    return;
                }
            }

            // 到这里监听已经开始，可以通知调用方了。
            // 调用方已经不等了（比如它自己超时放弃），那就没必要继续占着监听器。
            if ready_tx.send(Ok(())).is_err() {
                return;
            }

            // 永不返回地停在这里，让 `watcher` 活到线程结束。
            // `park` 允许被虚假唤醒，所以必须套在 `loop` 里。
            loop {
                std::thread::park();
            }
        })
        .map_err(|err| format!("启动文件监听线程失败: {err}"))?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(msg)) => Err(msg),
        // 线程没报告结果就结束了（目前不可能走到这里，panic 除外）。
        Err(_) => Err("文件监听线程在开始监听前意外结束".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::watch_dirs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;

    /// 在系统临时目录下建一个名字随机的子目录，避免并行测试之间互相干扰。
    fn temp_subdir(tag: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("pyrox-core-watch-{tag}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[tokio::test]
    async fn creating_a_file_sends_a_signal() {
        let dir = temp_subdir("create");

        let (tx, mut rx) = mpsc::channel(16);
        // `watcher` 必须一直活到测试结束：收到消息之前 drop 它的话，监听线程的句柄会丢失。
        let watcher = watch_dirs(vec![dir.clone()], tx).expect("start watcher");

        std::fs::write(dir.join("config.yaml"), b"routes: []\n").expect("write file");

        let received = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("signal within 5s");
        assert_eq!(received, Some(()));

        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn modifying_an_existing_file_sends_a_signal() {
        let dir = temp_subdir("modify");
        let file = dir.join("config.yaml");
        std::fs::write(&file, b"routes: []\n").expect("write file");

        let (tx, mut rx) = mpsc::channel(16);
        let watcher = watch_dirs(vec![dir.clone()], tx).expect("start watcher");

        std::fs::write(&file, b"routes:\n  - id: a\n").expect("rewrite file");

        let received = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("signal within 5s");
        assert_eq!(received, Some(()));

        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_dir_is_an_error_mentioning_the_path() {
        let missing = std::env::temp_dir().join("pyrox-core-watch-does-not-exist");

        let (tx, _rx) = mpsc::channel(16);
        let err = watch_dirs(vec![missing.clone()], tx).expect_err("missing dir must fail");

        assert!(err.contains(&missing.display().to_string()), "error should mention the path, got: {err}");
    }
}
