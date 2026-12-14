use anyhow::Result;
use clap::Parser;
use dirs::data_dir;
use std::path::PathBuf;

use suanpan::commands::{
    account, add, balance, category, compare, import, list, migrate, remove, report, stats, tag,
    trend, update, Cli, Commands,
};
use suanpan::db::surreal::Database;
use suanpan::lock::{LedgerLock, LockMode};
use suanpan::output::OutputFormat;

/// 取锁最长等待：正常情况锁是毫秒级的，等这么久说明有长事务
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let output_format = OutputFormat::from(cli.human_readable);

    // 获取数据目录
    let data_dir = get_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;

    // MCP server 自己按需取锁，不在这里占着
    #[cfg(feature = "mcp")]
    if let Commands::Mcp = cli.command {
        suanpan::mcp::run(&data_dir).await?;
        return Ok(());
    }

    // 读命令共享锁、写命令排他锁：嵌入式 SurrealKV 扛不住多进程并发写
    let mode = if needs_write(&cli.command) {
        LockMode::Write
    } else {
        LockMode::Read
    };
    let _lock = LedgerLock::acquire(&data_dir, mode, &owner_name(&cli.command), LOCK_WAIT)?;

    // 初始化数据库
    let db_path = data_dir.join("data.db");

    // 导入前自动备份一份（dry-run 不备份）：导入是唯一会大批写账本的操作
    if let Commands::Import(args) = &cli.command {
        if !args.dry_run {
            if let Err(e) = backup_ledger(&data_dir, &db_path) {
                eprintln!("[警告] 备份失败（继续导入）: {}", e);
            }
        }
    }

    let db = Database::new(&db_path).await?;

    // 执行命令
    match cli.command {
        Commands::Account { command } => account::execute(&db, command, output_format).await?,
        Commands::Add(args) => add::execute(&db, args, output_format).await?,
        Commands::Balance(args) => balance::execute(&db, args, output_format).await?,
        Commands::Category { command } => category::execute(&db, command, output_format).await?,
        Commands::Compare(args) => compare::execute(&db, args, output_format).await?,
        Commands::Import(args) => import::execute(&db, args, output_format).await?,
        Commands::List(args) => list::execute(&db, args, output_format).await?,
        Commands::Migrate(args) => migrate::execute(&db, args, output_format).await?,
        Commands::Remove(args) => remove::execute(&db, args, output_format).await?,
        Commands::Report(args) => report::execute(&db, args, output_format).await?,
        Commands::Stats(args) => stats::execute(&db, args, output_format).await?,
        Commands::Tag { command } => tag::execute(&db, command, output_format).await?,
        Commands::Trend(args) => trend::execute(&db, args, output_format).await?,
        Commands::Update(args) => update::execute(&db, args, output_format).await?,
        #[cfg(feature = "mcp")]
        Commands::Mcp => unreachable!("MCP 在取锁前已经处理"),
    }

    Ok(())
}

/// 导入前把 data.db 复制到 `backups/data.db.<时间戳>`。
///
/// SurrealKV 的数据目录是 `data.db` 这个目录而不是单文件，所以按目录递归复制。
fn backup_ledger(data_dir: &std::path::Path, db_path: &std::path::Path) -> std::io::Result<()> {
    use std::process::Command as Proc;

    let backups = data_dir.join("backups");
    std::fs::create_dir_all(&backups)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let dest = backups.join(format!("data.db.{}", stamp));

    let status = Proc::new("cp").arg("-a").arg(db_path).arg(&dest).status()?;
    if !status.success() {
        return Err(std::io::Error::other("cp 返回非零"));
    }
    eprintln!("[备份] {}", dest.display());
    Ok(())
}

/// 写命令需要排他锁，读命令共享锁即可
fn needs_write(command: &Commands) -> bool {
    use suanpan::commands::account::AccountCommands;
    use suanpan::commands::category::CategoryCommands;
    use suanpan::commands::tag::TagCommands;

    match command {
        // 只读
        Commands::Balance(_)
        | Commands::List(_)
        | Commands::Stats(_)
        | Commands::Trend(_)
        | Commands::Compare(_)
        | Commands::Report(_) => false,
        Commands::Account { command } => !matches!(command, AccountCommands::List),
        Commands::Category { command } => !matches!(
            command,
            CategoryCommands::List(_) | CategoryCommands::Tree(_)
        ),
        Commands::Tag { command } => !matches!(command, TagCommands::List),
        // 写
        Commands::Add(_)
        | Commands::Update(_)
        | Commands::Remove(_)
        | Commands::Import(_)
        | Commands::Migrate(_) => true,
        #[cfg(feature = "mcp")]
        Commands::Mcp => false,
    }
}

/// 锁文件里记的操作名，报错时能看出是谁占着
fn owner_name(command: &Commands) -> String {
    match command {
        Commands::Add(_) => "suanpan add",
        Commands::Balance(_) => "suanpan balance",
        Commands::List(_) => "suanpan list",
        Commands::Stats(_) => "suanpan stats",
        Commands::Trend(_) => "suanpan trend",
        Commands::Compare(_) => "suanpan compare",
        Commands::Report(_) => "suanpan report",
        Commands::Update(_) => "suanpan update",
        Commands::Remove(_) => "suanpan remove",
        Commands::Import(_) => "suanpan import",
        Commands::Migrate(_) => "suanpan migrate",
        Commands::Account { .. } => "suanpan account",
        Commands::Category { .. } => "suanpan category",
        Commands::Tag { .. } => "suanpan tag",
        #[cfg(feature = "mcp")]
        Commands::Mcp => "suanpan mcp",
    }
    .to_string()
}

fn get_data_dir() -> Result<PathBuf> {
    let base_dir = data_dir().ok_or_else(|| anyhow::anyhow!("无法获取数据目录"))?;
    let new_dir = base_dir.join("suanpan");
    let old_dir = base_dir.join("finance-cli");

    // 如果新目录不存在且旧目录存在，执行迁移
    if !new_dir.exists() && old_dir.exists() {
        println!("[信息] 检测到旧版本数据，正在迁移...");
        std::fs::create_dir_all(&new_dir)?;

        // 复制所有文件
        for entry in std::fs::read_dir(&old_dir)? {
            let entry = entry?;
            let src = entry.path();
            let dst = new_dir.join(entry.file_name());
            if src.is_file() {
                std::fs::copy(&src, &dst)?;
            }
        }
        println!("[OK] 数据迁移完成！旧数据保留在: {}", old_dir.display());
        println!();
    }

    Ok(new_dir)
}
