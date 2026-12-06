//! 手动测锁的小工具：占住账本锁 N 秒，另开一个终端跑 `suanpan add` 看提示。
//!
//! ```bash
//! cargo run --release --example hold_lock -- <数据目录> 5
//! ```

use std::time::Duration;

use suanpan::lock::{LedgerLock, LockMode};

fn main() -> anyhow::Result<()> {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".to_string());
    let secs: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);

    let lock = LedgerLock::acquire(
        std::path::Path::new(&dir),
        LockMode::Write,
        "hold_lock example",
        Duration::from_secs(5),
    )?;
    println!("已持锁 {:?}，保持 {} 秒…", lock.path(), secs);
    std::thread::sleep(Duration::from_secs(secs));
    println!("释放");
    Ok(())
}
