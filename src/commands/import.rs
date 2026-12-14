use calamine::{open_workbook, Data, DataType, Reader, Xls, Xlsx};
use chrono::Local;
use clap::Args;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::path::Path;

use crate::db::surreal::Database;
use crate::error::Result;
use crate::models::transaction::Transaction;
use crate::models::types::{TxSource, TxType};
use crate::output::{print_empty_line, print_success, OutputFormat};

/// 数据来源类型
#[derive(clap::ValueEnum, Clone, Debug, Default)]
pub enum ImportSource {
    /// 随手记
    #[default]
    Suishouji,
    /// 支付宝
    Alipay,
    /// 微信支付
    Wechat,
    /// 通用 CSV
    Csv,
}

/// 导入交易记录
#[derive(Args)]
pub struct ImportArgs {
    /// 导入文件路径（支持 .xls, .xlsx, .csv）
    pub file: String,

    /// 数据来源类型
    #[arg(short, long, value_enum, default_value = "suishouji")]
    pub source: ImportSource,

    /// 指定要导入的 sheet 名称（XLS/XLSX 专用，不指定则导入所有 sheet）
    #[arg(long)]
    pub sheet: Option<String>,

    /// 预览模式（不实际导入，只显示识别结果）
    #[arg(long)]
    pub dry_run: bool,

    /// 跳过重复检测
    #[arg(long)]
    pub skip_dedup: bool,
}

/// 解析后的原始交易数据
#[derive(Debug)]
struct ParsedTransaction {
    timestamp: chrono::DateTime<chrono::Utc>,
    amount: Decimal,
    tx_type: TxType,
    account_from: String,
    account_to: Option<String>,
    category: String,
    description: Option<String>,
    currency: String,
}

pub async fn execute(db: &Database, args: ImportArgs, output_format: OutputFormat) -> Result<()> {
    let path = Path::new(&args.file);

    if !path.exists() {
        return Err(crate::error::FinanceError::Parse(format!(
            "文件不存在: {}",
            args.file
        )));
    }

    // 根据文件扩展名和来源类型选择解析器
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let transactions = match ext.as_str() {
        "xls" | "xlsx" => parse_excel(path, &args, output_format).await?,
        "csv" => parse_csv(path, &args, output_format).await?,
        _ => {
            // 根据来源类型推断格式
            match args.source {
                ImportSource::Suishouji | ImportSource::Alipay | ImportSource::Wechat => {
                    // 尝试作为 Excel 解析
                    parse_excel(path, &args, output_format).await?
                }
                ImportSource::Csv => parse_csv(path, &args, output_format).await?,
            }
        }
    };

    if transactions.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_TRANSACTIONS_FOUND"),
            OutputFormat::Human => println!("未识别到任何交易记录"),
        }
        return Ok(());
    }

    // 显示预览
    match output_format {
        OutputFormat::Machine => println!("FOUND:{}", transactions.len()),
        OutputFormat::Human => println!("\n[信息] 识别到 {} 条交易记录\n", transactions.len()),
    }

    if args.dry_run {
        // 预览模式：显示前 10 条
        match output_format {
            OutputFormat::Machine => {
                println!("DRY_RUN");
                for (i, tx) in transactions.iter().take(10).enumerate() {
                    println!(
                        "{}.{}|{}|{:?}|{}|{}|{}|{}|{}",
                        i + 1,
                        tx.timestamp.to_rfc3339(),
                        tx.tx_type,
                        tx.amount,
                        tx.account_from,
                        tx.account_to.as_deref().unwrap_or("-"),
                        tx.category,
                        tx.description.as_deref().unwrap_or(""),
                        tx.currency
                    );
                }
            }
            OutputFormat::Human => {
                println!("【预览模式 - 前 10 条】");
                for (i, tx) in transactions.iter().take(10).enumerate() {
                    println!(
                        "{:2}. {} | {:?} | ¥{} | {} -> {} | {} | {}",
                        i + 1,
                        tx.timestamp.with_timezone(&Local).format("%Y-%m-%d %H:%M"),
                        tx.tx_type,
                        tx.amount,
                        tx.account_from,
                        tx.account_to.as_deref().unwrap_or("-"),
                        tx.category,
                        tx.description.as_deref().unwrap_or("")
                    );
                }
            }
        }
        if transactions.len() > 10 {
            match output_format {
                OutputFormat::Machine => println!("MORE:{}", transactions.len() - 10),
                OutputFormat::Human => println!("... 还有 {} 条", transactions.len() - 10),
            }
        }
        print_empty_line();
        match output_format {
            OutputFormat::Machine => println!("DRY_RUN_COMPLETE"),
            OutputFormat::Human => println!("取消 --dry-run 参数以实际导入"),
        }
        return Ok(());
    }

    // 检查重复（如果未跳过）
    let mut imported = 0;
    let mut skipped = 0;

    // 去重按「次数」算：库里已有 N 条同键记录，文件里有 M 条，就只导入 M-N 条。
    // 这样同一秒的两笔真实消费不会被误杀，重复导入同一份文件也不会翻倍。
    let existing_counts = if args.skip_dedup {
        std::collections::HashMap::new()
    } else {
        // 上限取一个足够大的值（SurrealDB 不接受 usize::MAX，会变成 -1）
        let existing = db.list_transactions(1_000_000).await?;
        // 库里存的是账户 ID，解析出来的是账户名，比较前要统一成名字
        let accounts = db.list_accounts().await?;
        let account_names: std::collections::HashMap<String, String> =
            accounts.into_iter().map(|a| (a.id, a.name)).collect();
        let mut counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for tx in &existing {
            *counts
                .entry(dedup_key(
                    &tx.timestamp.to_owned().into_inner().to_rfc3339(),
                    &tx.amount.to_string(),
                    account_names
                        .get(&tx.account_from_id)
                        .map(|s| s.as_str())
                        .unwrap_or(&tx.account_from_id),
                    tx.description.as_deref().unwrap_or(""),
                ))
                .or_insert(0) += 1;
        }
        counts
    };
    let mut existing_counts = existing_counts;

    // 逐条落库；中途失败就把这次已经写进去的记录删掉，避免留下半截
    let mut created: Vec<String> = Vec::new();
    for tx in transactions {
        let key = dedup_key(
            &tx.timestamp.to_rfc3339(),
            &tx.amount.to_string(),
            &tx.account_from,
            tx.description.as_deref().unwrap_or(""),
        );
        if let Some(left) = existing_counts.get_mut(&key) {
            if *left > 0 {
                *left -= 1;
                skipped += 1;
                continue;
            }
        }

        match import_single_transaction(db, tx).await {
            Ok(id) => {
                created.push(id);
                imported += 1;
            }
            Err(e) => {
                if !created.is_empty() {
                    let _ = db.delete_by_short_ids(&created).await;
                    match output_format {
                        OutputFormat::Machine => println!("ROLLBACK:{}", created.len()),
                        OutputFormat::Human => println!(
                            "[回滚] 已删除本次导入的 {} 条记录",
                            created.len()
                        ),
                    }
                }
                return Err(e);
            }
        }
    }

    match output_format {
        OutputFormat::Machine => println!("IMPORTED:{}:SKIPPED:{}", imported, skipped),
        OutputFormat::Human => {
            print_success(
                &format!("导入完成: {} 条成功, {} 条跳过（重复）", imported, skipped),
                output_format,
            );
        }
    }

    Ok(())
}

/// 去重键：时间 + 金额 + 账户 + 备注
fn dedup_key(time: &str, amount: &str, account: &str, description: &str) -> String {
    format!("{}-{}-{}-{}", time, amount, account, description)
}

async fn import_single_transaction(db: &Database, tx: ParsedTransaction) -> Result<String> {
    // 查找或创建账户、分类
    let account_from = db.find_or_create_account_by_name(&tx.account_from).await?;
    let account_to_id = if let Some(ref to) = tx.account_to {
        let acc = db.find_or_create_account_by_name(to).await?;
        Some(acc.id)
    } else {
        None
    };
    let category = db.find_or_create_category_by_path(&tx.category).await?;

    let transaction = Transaction::new(
        tx.amount,
        tx.currency,
        tx.tx_type,
        account_from.id,
        account_to_id,
        category.id,
        tx.description,
    )
    .with_timestamp(tx.timestamp)
    .with_source(TxSource::CsvImport);

    let created = db.create_transaction(transaction).await?;
    let short_id = created
        .id
        .as_ref()
        .map(|rid| {
            rid.to_string()
                .split(':')
                .nth(1)
                .map(|s| s.chars().take(12).collect::<String>())
                .unwrap_or_default()
        })
        .unwrap_or_default();

    Ok(short_id)
}

/// 解析 Excel 文件
async fn parse_excel(
    path: &Path,
    args: &ImportArgs,
    output_format: OutputFormat,
) -> Result<Vec<ParsedTransaction>> {
    let mut result = Vec::new();

    // 尝试作为 XLSX 打开
    if let Ok(mut workbook) = open_workbook::<Xlsx<_>, _>(path) {
        let sheet_names = workbook.sheet_names().to_vec();
        for sheet_name in &sheet_names {
            if let Some(ref target) = args.sheet {
                if sheet_name != target {
                    continue;
                }
            }
            if let Ok(range) = workbook.worksheet_range(sheet_name) {
                match output_format {
                    OutputFormat::Machine => println!("SHEET:{}", sheet_name),
                    OutputFormat::Human => println!("[文件] 正在解析 sheet: {}", sheet_name),
                }
                let rows: Vec<Vec<Data>> = range.rows().map(|r| r.to_vec()).collect();
                if !rows.is_empty() {
                    let txs = parse_sheet_rows(&rows, args)?;
                    result.extend(txs);
                }
            }
        }
    } else if let Ok(mut workbook) = open_workbook::<Xls<_>, _>(path) {
        let sheet_names = workbook.sheet_names().to_vec();
        for sheet_name in &sheet_names {
            if let Some(ref target) = args.sheet {
                if sheet_name != target {
                    continue;
                }
            }
            if let Ok(range) = workbook.worksheet_range(sheet_name) {
                match output_format {
                    OutputFormat::Machine => println!("SHEET:{}", sheet_name),
                    OutputFormat::Human => println!("[文件] 正在解析 sheet: {}", sheet_name),
                }
                let rows: Vec<Vec<Data>> = range.rows().map(|r| r.to_vec()).collect();
                if !rows.is_empty() {
                    let txs = parse_sheet_rows(&rows, args)?;
                    result.extend(txs);
                }
            }
        }
    } else {
        return Err(crate::error::FinanceError::Parse(
            "无法打开 Excel 文件".to_string(),
        ));
    }

    Ok(result)
}

/// 解析 sheet 行数据
fn parse_sheet_rows(rows: &[Vec<Data>], args: &ImportArgs) -> Result<Vec<ParsedTransaction>> {
    match args.source {
        ImportSource::Suishouji => parse_suishouji_sheet(rows),
        ImportSource::Alipay => parse_alipay_sheet(rows),
        ImportSource::Wechat => parse_wechat_sheet(rows),
        ImportSource::Csv => parse_generic_sheet(rows),
    }
}

/// 解析 CSV 文件
async fn parse_csv(
    path: &Path,
    args: &ImportArgs,
    _output_format: OutputFormat,
) -> Result<Vec<ParsedTransaction>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| crate::error::FinanceError::Parse(format!("读取 CSV 失败: {}", e)))?;

    // 简单 CSV 解析（按行分割）
    let lines: Vec<_> = content.lines().collect();
    if lines.is_empty() {
        return Ok(Vec::new());
    }

    // 转换为类似 Excel 的格式
    let rows: Vec<Vec<Data>> = lines
        .iter()
        .map(|line| {
            line.split(',')
                .map(|cell| Data::String(cell.to_string()))
                .collect()
        })
        .collect();

    // 根据来源类型解析
    match args.source {
        ImportSource::Suishouji => parse_suishouji_sheet(&rows),
        ImportSource::Alipay => parse_alipay_sheet(&rows),
        ImportSource::Wechat => parse_wechat_sheet(&rows),
        ImportSource::Csv => parse_generic_sheet(&rows),
    }
}

/// 解析随手记格式
fn parse_suishouji_sheet(rows: &[Vec<Data>]) -> Result<Vec<ParsedTransaction>> {
    let mut result = Vec::new();

    // 随手记字段：交易类型, 分类, 子分类, 账户1, 账户2, 金额, 日期, 成员, 项目, 商家, 备注
    let mut header_idx: HashMap<String, usize> = HashMap::new();
    let mut header_row = 0;

    for (i, row) in rows.iter().enumerate() {
        for (j, cell) in row.iter().enumerate() {
            if let Data::String(s) = cell {
                let s = s.trim();
                if s == "日期" || s == "时间" {
                    header_idx.insert("time".to_string(), j);
                    header_row = i;
                } else if s == "交易类型" || s == "类型" {
                    header_idx.insert("tx_type".to_string(), j);
                } else if s == "金额" {
                    header_idx.insert("amount".to_string(), j);
                } else if s == "账户1" {
                    header_idx.insert("account1".to_string(), j);
                } else if s == "账户2" {
                    header_idx.insert("account2".to_string(), j);
                } else if s == "分类" {
                    header_idx.insert("category".to_string(), j);
                } else if s == "子分类" {
                    header_idx.insert("subcategory".to_string(), j);
                } else if s == "备注" {
                    header_idx.insert("note".to_string(), j);
                } else if s == "项目" {
                    header_idx.insert("project".to_string(), j);
                } else if s == "商家" {
                    header_idx.insert("merchant".to_string(), j);
                }
            }
        }
        if header_idx.contains_key("time") && header_idx.contains_key("amount") {
            break;
        }
    }

    // 解析数据行
    for row in &rows[header_row + 1..] {
        if row.is_empty() {
            continue;
        }

        let get_str = |key: &str| -> Option<String> {
            header_idx.get(key).and_then(|&idx| {
                row.get(idx).and_then(|cell| match cell {
                    Data::String(s) => {
                        let s = s.trim();
                        if s.is_empty() || s == "NaN" {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    }
                    Data::Float(f) => Some(f.to_string()),
                    Data::Int(i) => Some(i.to_string()),
                    _ => None,
                })
            })
        };

        let time_str = match get_str("time") {
            Some(s) => s,
            _ => continue,
        };

        let amount_str = match get_str("amount") {
            Some(s) => s,
            _ => continue,
        };

        // 解析时间
        let timestamp = parse_datetime(&time_str)?;

        // 交易类型（支出/收入/转账/余额变更/负债变更/债权变更）
        let tx_type_str = get_str("tx_type").unwrap_or_else(|| "支出".to_string());
        let tx_type = match tx_type_str.as_str() {
            "收入" => TxType::Income,
            "转账" => TxType::Transfer,
            "余额变更" => TxType::Transfer, // 映射为转账
            "负债变更" => TxType::DebtChange,
            "债权变更" => TxType::CreditChange,
            _ => TxType::Expense,
        };

        // 解析金额（随手记金额可能有正负号，负数表示退款）
        let amount: Decimal = amount_str
            .replace("¥", "")
            .replace("￥", "")
            .replace(",", "")
            .parse()
            .map_err(|_| {
                crate::error::FinanceError::Parse(format!("无法解析金额: {}", amount_str))
            })?;

        // 账户1（来源账户）
        let account_from = get_str("account1").unwrap_or_else(|| "现金".to_string());

        // 账户2（目标账户，转账时使用）
        let account_to = get_str("account2");

        // 分类（组合分类和子分类）
        let category = match (get_str("category"), get_str("subcategory")) {
            (Some(cat), Some(sub)) if !sub.is_empty() => format!("{}/{}", cat, sub),
            (Some(cat), _) => cat,
            _ => "其他".to_string(),
        };

        // 备注（合并备注、项目、商家）
        let mut parts = Vec::new();
        if let Some(note) = get_str("note") {
            parts.push(note);
        }
        if let Some(project) = get_str("project") {
            parts.push(project);
        }
        if let Some(merchant) = get_str("merchant") {
            parts.push(merchant);
        }
        let description = if parts.is_empty() {
            None
        } else {
            Some(parts.join(" / "))
        };

        result.push(ParsedTransaction {
            timestamp,
            amount,
            tx_type,
            account_from,
            account_to,
            category,
            description,
            currency: "CNY".to_string(),
        });
    }

    Ok(result)
}

/// 解析支付宝格式（简化版）
fn parse_alipay_sheet(rows: &[Vec<Data>]) -> Result<Vec<ParsedTransaction>> {
    // TODO: 实现支付宝格式解析
    println!("[WARN] 支付宝格式解析暂未实现，使用通用格式");
    parse_generic_sheet(rows)
}

/// 解析微信格式（简化版）
fn parse_wechat_sheet(rows: &[Vec<Data>]) -> Result<Vec<ParsedTransaction>> {
    // TODO: 实现微信格式解析
    println!("[WARN] 微信格式解析暂未实现，使用通用格式");
    parse_generic_sheet(rows)
}

/// 通用格式解析
fn parse_generic_sheet(rows: &[Vec<Data>]) -> Result<Vec<ParsedTransaction>> {
    let mut result = Vec::new();

    // 尝试找到包含时间/金额/类型的列
    for row in rows.iter().skip(1) {
        if row.len() < 3 {
            continue;
        }

        // 简单启发式：找看起来像日期、金额、类型的列
        let mut time_col = None;
        let mut amount_col = None;
        let mut type_col = None;
        let mut desc_col = None;

        for (i, cell) in row.iter().enumerate() {
            let s = match cell {
                Data::String(s) => s.as_str(),
                _ => continue,
            };

            // 检测时间
            if time_col.is_none()
                && (s.contains('-') || s.contains('/'))
                && s.len() >= 8
                && parse_datetime(s).is_ok()
            {
                time_col = Some(i);
            }

            // 检测金额
            if amount_col.is_none()
                && (s.parse::<f64>().is_ok() || s.chars().any(|c| c.is_ascii_digit()))
            {
                amount_col = Some(i);
            }

            // 检测类型
            if type_col.is_none() {
                let lower = s.to_lowercase();
                if lower.contains("支出")
                    || lower.contains("收入")
                    || lower.contains("expense")
                    || lower.contains("income")
                    || lower.contains("transfer")
                {
                    type_col = Some(i);
                }
            }

            // 检测描述
            if desc_col.is_none() && s.len() > 2 && s.parse::<f64>().is_err() {
                desc_col = Some(i);
            }
        }

        // 如果找到必要字段，尝试解析
        if let (Some(t_idx), Some(a_idx)) = (time_col, amount_col) {
            if let (Some(time_str), Some(amount_str)) = (
                row.get(t_idx).and_then(|c| c.as_string()),
                row.get(a_idx).and_then(|c| c.as_string()),
            ) {
                if let Ok(timestamp) = parse_datetime(&time_str) {
                    if let Ok((amount, tx_type)) = parse_amount_and_type(
                        &amount_str,
                        type_col
                            .and_then(|i| row.get(i))
                            .and_then(|c| c.as_string())
                            .as_deref(),
                    ) {
                        result.push(ParsedTransaction {
                            timestamp,
                            amount,
                            tx_type,
                            account_from: "未知账户".to_string(),
                            account_to: None,
                            category: "其他".to_string(),
                            description: desc_col
                                .and_then(|i| row.get(i))
                                .and_then(|c| c.as_string().map(|s| s.to_string())),
                            currency: "CNY".to_string(),
                        });
                    }
                }
            }
        }
    }

    Ok(result)
}

/// 解析时间字符串（随手记格式为本地时间，需要转换为 UTC）
fn parse_datetime(s: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone;

    // 尝试多种格式
    let formats = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%d",
        "%Y/%m/%d",
        "%Y年%m月%d日 %H:%M",
        "%Y年%m月%d日",
    ];

    // 先尝试作为带时区的 RFC3339 格式解析
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }

    // 作为本地时间（东八区北京时间）解析
    let beijing = chrono::FixedOffset::east_opt(8 * 3600).unwrap();

    for fmt in &formats {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            let local_dt = beijing.from_local_datetime(&dt).single().unwrap();
            return Ok(local_dt.with_timezone(&chrono::Utc));
        }
    }

    // 尝试解析日期（没有时间），默认 00:00
    for fmt in &["%Y-%m-%d", "%Y/%m/%d", "%Y年%m月%d日"] {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(s, fmt) {
            let dt = d.and_hms_opt(0, 0, 0).unwrap();
            let local_dt = beijing.from_local_datetime(&dt).single().unwrap();
            return Ok(local_dt.with_timezone(&chrono::Utc));
        }
    }

    // 如果是 Excel 序列号（数字）
    if let Ok(days) = s.parse::<f64>() {
        // Excel 日期从 1899-12-30 开始，结果是 UTC 时间
        let base = chrono::NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
        let days = days as i64;
        if let Some(date) = base.checked_add_signed(chrono::Duration::days(days)) {
            let dt = date.and_hms_opt(0, 0, 0).unwrap();
            return Ok(chrono::DateTime::from_naive_utc_and_offset(dt, chrono::Utc));
        }
    }

    Err(crate::error::FinanceError::Parse(format!(
        "无法解析时间: {}",
        s
    )))
}

/// 解析金额和类型
fn parse_amount_and_type(amount_str: &str, type_hint: Option<&str>) -> Result<(Decimal, TxType)> {
    // 清理金额字符串
    let cleaned = amount_str
        .replace("¥", "")
        .replace("￥", "")
        .replace(",", "")
        .replace(" ", "");

    let amount: Decimal = cleaned
        .parse()
        .map_err(|_| crate::error::FinanceError::Parse(format!("无法解析金额: {}", amount_str)))?;

    // 根据类型提示或金额符号判断
    let tx_type = match type_hint {
        Some(t) => {
            let lower = t.to_lowercase();
            if lower.contains("收入") || lower.contains("income") || lower.contains("收款") {
                TxType::Income
            } else if lower.contains("转账") || lower.contains("transfer") {
                TxType::Transfer
            } else {
                TxType::Expense
            }
        }
        None => {
            // 默认支出（随手记通常金额是正数，通过类型列区分收支）
            TxType::Expense
        }
    };

    Ok((amount, tx_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_datetime_various_formats() {
        // 标准格式
        assert!(parse_datetime("2025-04-09 12:30:00").is_ok());
        assert!(parse_datetime("2025-04-09").is_ok());
        assert!(parse_datetime("2025/04/09 12:30").is_ok());

        // 中文格式
        assert!(parse_datetime("2025年04月09日").is_ok());

        // 无效格式
        assert!(parse_datetime("invalid").is_err());
    }

    #[test]
    fn test_parse_amount_and_type() {
        use rust_decimal_macros::dec;

        // 普通金额
        let (amount, tx_type) = parse_amount_and_type("100.50", Some("支出")).unwrap();
        assert_eq!(amount, dec!(100.50));
        assert!(matches!(tx_type, TxType::Expense));

        // 带货币符号
        let (amount, _) = parse_amount_and_type("¥1,234.56", None).unwrap();
        assert_eq!(amount, dec!(1234.56));

        // 收入
        let (_, tx_type) = parse_amount_and_type("5000", Some("收入")).unwrap();
        assert!(matches!(tx_type, TxType::Income));
    }

    /// 测试退款处理：负数金额应保持原类型，用于表示退款
    #[test]
    fn test_refund_handling_in_suishouji() {
        use calamine::Data;
        use rust_decimal_macros::dec;

        // 模拟随手记格式的数据行：支出退款（负数金额）
        let refund_expense_rows = vec![
            vec![
                Data::String("日期".to_string()),
                Data::String("交易类型".to_string()),
                Data::String("金额".to_string()),
                Data::String("账户1".to_string()),
                Data::String("分类".to_string()),
            ],
            vec![
                Data::String("2025-04-10 14:30".to_string()),
                Data::String("支出".to_string()),
                Data::String("-100.00".to_string()), // 支出退款：负数
                Data::String("支付宝".to_string()),
                Data::String("购物".to_string()),
            ],
        ];

        let result = parse_suishouji_sheet(&refund_expense_rows).unwrap();
        assert_eq!(result.len(), 1);

        // 验证：支出退款应保持支出类型，金额为负数
        let tx = &result[0];
        assert_eq!(tx.amount, dec!(-100.00), "支出退款应保持负金额");
        assert!(
            matches!(tx.tx_type, TxType::Expense),
            "支出退款应保持支出类型"
        );

        // 模拟收入退款（负数金额）
        let refund_income_rows = vec![
            vec![
                Data::String("日期".to_string()),
                Data::String("交易类型".to_string()),
                Data::String("金额".to_string()),
                Data::String("账户1".to_string()),
                Data::String("分类".to_string()),
            ],
            vec![
                Data::String("2025-04-10 14:30".to_string()),
                Data::String("收入".to_string()),
                Data::String("-500.00".to_string()), // 收入退款：负数
                Data::String("工资卡".to_string()),
                Data::String("工资".to_string()),
            ],
        ];

        let result = parse_suishouji_sheet(&refund_income_rows).unwrap();
        assert_eq!(result.len(), 1);

        // 验证：收入退款应保持收入类型，金额为负数
        let tx = &result[0];
        assert_eq!(tx.amount, dec!(-500.00), "收入退款应保持负金额");
        assert!(
            matches!(tx.tx_type, TxType::Income),
            "收入退款应保持收入类型"
        );

        // 测试正常正数金额不受影响
        let normal_rows = vec![
            vec![
                Data::String("日期".to_string()),
                Data::String("交易类型".to_string()),
                Data::String("金额".to_string()),
                Data::String("账户1".to_string()),
                Data::String("分类".to_string()),
            ],
            vec![
                Data::String("2025-04-10 14:30".to_string()),
                Data::String("支出".to_string()),
                Data::String("50.00".to_string()), // 正常支出
                Data::String("现金".to_string()),
                Data::String("餐饮".to_string()),
            ],
        ];

        let result = parse_suishouji_sheet(&normal_rows).unwrap();
        assert_eq!(result.len(), 1);
        let tx = &result[0];
        assert_eq!(tx.amount, dec!(50.00), "正常支出应保持正金额");
        assert!(
            matches!(tx.tx_type, TxType::Expense),
            "正常支出应保持支出类型"
        );
    }

    #[test]
    fn test_parse_amount_and_type_with_negative() {
        use rust_decimal_macros::dec;

        // 测试负数金额被保留
        let (amount, tx_type) = parse_amount_and_type("-100.50", Some("支出")).unwrap();
        assert_eq!(amount, dec!(-100.50), "负数金额应被保留");
        assert!(matches!(tx_type, TxType::Expense));

        // 正数金额
        let (amount, _) = parse_amount_and_type("100.50", Some("支出")).unwrap();
        assert_eq!(amount, dec!(100.50), "正数金额应被保留");
    }
}
