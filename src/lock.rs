//! 账本锁
//!
//! 背景（2026-12-06 实测）：算盘用的嵌入式 SurrealKV 没有跨进程写保护。
//! 同一份 `data.db` 上多进程并发写入会互相踩，不只报错，还会留下
//! 重复实体（比如 8 个同名根分类），之后那条分类路径的记账会永久失败。
//!
//! 因此：**所有写操作串行化，读操作可以并行**。
//! - CLI：写命令取排他锁，读命令取共享锁
//! - MCP server：常驻进程不长期持锁，**每次工具调用**按需取锁后立刻释放，
//!   这样 server 活着的时候 CLI 依然能正常记账/查账。
//!
//! 锁基于 `std::fs::File` 的 advisory file lock（flock/LockFileEx），
//! 进程崩溃时内核自动释放，不会留下脏锁。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{FinanceError, Result};

/// 锁文件默认放在数据目录下，跟着 data.db 走
pub const LOCK_FILE_NAME: &str = "suanpan.lock";

/// 加锁模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// 共享锁：多个读者可同时持有（list / stats / trend ...）
    Read,
    /// 排他锁：独占写入（add / update / remove / import ...）
    Write,
}

impl LockMode {
    fn as_str(&self) -> &'static str {
        match self {
            LockMode::Read => "read",
            LockMode::Write => "write",
        }
    }
}

/// 持锁句柄，drop 时自动释放
pub struct LedgerLock {
    file: File,
    path: PathBuf,
}

impl LedgerLock {
    /// 尝试取锁，最多等 `wait`。超时返回可读的"谁占着"错误。
    pub fn acquire(data_dir: &Path, mode: LockMode, owner: &str, wait: Duration) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| FinanceError::Validation(format!("无法创建数据目录: {e}")))?;
        let path = data_dir.join(LOCK_FILE_NAME);

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| FinanceError::Validation(format!("无法打开锁文件 {path:?}: {e}")))?;

        let deadline = Instant::now() + wait;
        loop {
            let attempt = match mode {
                LockMode::Read => file.try_lock_shared(),
                LockMode::Write => file.try_lock(),
            };
            match attempt {
                Ok(()) => break,
                Err(e) => {
                    let busy = matches!(e, std::fs::TryLockError::WouldBlock);
                    if !busy {
                        return Err(FinanceError::Validation(format!(
                            "账本加锁失败（{mode:?}）: {e}"
                        )));
                    }
                    if Instant::now() >= deadline {
                        let holder = read_holder(&mut file);
                        return Err(FinanceError::Validation(format!(
                            "账本正被占用（{}），请稍后重试。{}",
                            if mode == LockMode::Write {
                                "另一个进程在写"
                            } else {
                                "另一个进程在写，读操作要等它结束"
                            },
                            holder
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }

        // 写锁才更新持有者信息，避免读锁互相覆盖
        if mode == LockMode::Write {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(
                file,
                "pid={} owner={} mode={} since={}",
                std::process::id(),
                owner,
                mode.as_str(),
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
            );
            let _ = file.flush();
        }

        Ok(Self { file, path })
    }

    /// 数据目录（CLI 与 MCP 共用）
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LedgerLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// 读出锁文件里记的持有者信息，用在报错里
fn read_holder(file: &mut File) -> String {
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = String::new();
    let _ = file.read_to_string(&mut buf);
    let buf = buf.trim();
    if buf.is_empty() {
        String::new()
    } else {
        format!("（{buf}）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("suanpan-lock-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_lock_is_exclusive() {
        let dir = tmp_dir("exclusive");
        let first =
            LedgerLock::acquire(&dir, LockMode::Write, "test-1", Duration::from_millis(0)).unwrap();
        let second =
            LedgerLock::acquire(&dir, LockMode::Write, "test-2", Duration::from_millis(50));
        assert!(second.is_err());
        drop(first);
        let third = LedgerLock::acquire(&dir, LockMode::Write, "test-3", Duration::from_millis(0));
        assert!(third.is_ok());
    }

    #[test]
    fn readers_share_and_block_writer() {
        let dir = tmp_dir("shared");
        let r1 = LedgerLock::acquire(&dir, LockMode::Read, "reader-1", Duration::from_millis(0))
            .unwrap();
        let r2 = LedgerLock::acquire(&dir, LockMode::Read, "reader-2", Duration::from_millis(0));
        assert!(r2.is_ok());
        let w = LedgerLock::acquire(&dir, LockMode::Write, "writer", Duration::from_millis(50));
        assert!(w.is_err());
        drop(r1);
        drop(r2);
        let w = LedgerLock::acquire(&dir, LockMode::Write, "writer", Duration::from_millis(0));
        assert!(w.is_ok());
    }
}
