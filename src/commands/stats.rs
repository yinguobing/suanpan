use chrono::{Datelike, Local, NaiveDate};
use clap::Args;
use rust_decimal::Decimal;

use crate::db::surreal::{Database, HierarchicalCategoryStats, PeriodStats};
use crate::db::MonthlyStats;
use crate::error::Result;
use crate::output::{print_empty_line, print_title, OutputFormat, OutputTable};
use crate::time::{parse_date, parse_month};

/// 统计报表
#[derive(Args, Clone)]
pub struct StatsArgs {
    /// 月份（格式：YYYY-MM）
    #[arg(short, long, group = "time_range")]
    pub month: Option<String>,

    /// 起始日期（格式：YYYY-MM-DD）
    #[arg(long, group = "time_range")]
    pub from: Option<String>,

    /// 结束日期（格式：YYYY-MM-DD，需与 --from 同时使用）
    #[arg(long, requires = "from")]
    pub to: Option<String>,

    /// 按分类统计
    #[arg(long)]
    pub by_category: bool,

    /// 按账户统计
    #[arg(long)]
    pub by_account: bool,

    /// 指定账户统计（账户ID或名称）
    #[arg(long)]
    pub account: Option<String>,

    /// 显示分类 ID 而非名称
    #[arg(long)]
    pub show_ids: bool,
}

/// 统计视图：打印与 MCP 共用，不含任何格式化
pub enum StatsView {
    /// 月度统计（`--month` 或默认当月）
    Monthly(MonthlyStats),
    /// 自定义日期区间统计
    Period(PeriodStats),
    /// 层级分类统计（`--by-category`）
    Hierarchical {
        title: String,
        rows: Vec<HierarchicalCategoryStats>,
        /// 收入侧的分类汇总（与支出分开算占比）
        income_rows: Vec<HierarchicalCategoryStats>,
    },
    /// 账户统计（`--by-account` / `--account`）
    ByAccount {
        rows: Vec<crate::db::surreal::AccountStats>,
        single_account: bool,
    },
}

/// 把 `--from/--to/--month` 归一成时间区间。
///
/// 账户统计、分类统计、总体统计原先各抄了一份，口径一致：
/// - 有 `--from`：`[from 00:00, to 23:59:59]`，`--to` 缺省为今天
/// - 只有 `--month`：`[本月 1 日, 下月 1 日)`
/// - 都不给：不限区间
fn resolve_bounds(args: &StatsArgs) -> Result<crate::time::TimeRange> {
    if let Some(from) = &args.from {
        let from_date = parse_date(from)?;
        let to_date = match &args.to {
            Some(to_str) => parse_date(to_str)?,
            None => Local::now().date_naive(),
        };

        if from_date > to_date {
            return Err(crate::error::FinanceError::Validation(
                "起始日期不能晚于结束日期".to_string(),
            ));
        }

        let from_dt = from_date.and_hms_opt(0, 0, 0).unwrap().and_utc();
        let to_dt = to_date.and_hms_opt(23, 59, 59).unwrap().and_utc();
        Ok((Some(from_dt), Some(to_dt)))
    } else if let Some(month_str) = &args.month {
        let (year, month) = parse_month(month_str)?;
        let start = NaiveDate::from_ymd_opt(year, month, 1)
            .ok_or_else(|| crate::error::FinanceError::Validation("无效的日期".to_string()))?;
        let end = if month == 12 {
            NaiveDate::from_ymd_opt(year + 1, 1, 1)
        } else {
            NaiveDate::from_ymd_opt(year, month + 1, 1)
        }
        .ok_or_else(|| crate::error::FinanceError::Validation("无效的日期".to_string()))?;

        Ok((
            Some(start.and_hms_opt(0, 0, 0).unwrap().and_utc()),
            Some(end.and_hms_opt(0, 0, 0).unwrap().and_utc()),
        ))
    } else {
        Ok((None, None))
    }
}

/// 分类统计的标题（CLI 打印用）
fn hierarchical_title(args: &StatsArgs) -> Result<String> {
    if let Some(from) = &args.from {
        let from_date = parse_date(from)?;
        let to_date = match &args.to {
            Some(to_str) => parse_date(to_str)?,
            None => Local::now().date_naive(),
        };
        Ok(if from_date == to_date {
            format!("{} 分类统计", from_date)
        } else {
            format!("{} 至 {} 分类统计", from_date, to_date)
        })
    } else if let Some(month_str) = &args.month {
        let (year, month) = parse_month(month_str)?;
        Ok(format!("{}年{}月 分类统计", year, month))
    } else {
        Ok("全部分类统计".to_string())
    }
}

/// 解析参数、取数，不打印
pub async fn compute(db: &Database, args: &StatsArgs) -> Result<StatsView> {
    // 账户统计优先
    if args.by_account || args.account.is_some() {
        let (from_dt, to_dt) = resolve_bounds(args)?;

        // 账户参数可能是 ID 或名称
        let account_filter = if let Some(acc) = &args.account {
            if let Some(account) = db.get_account(acc).await? {
                Some(account.id)
            } else if let Some(account) = db.find_account_by_name(acc).await? {
                Some(account.id)
            } else {
                return Err(crate::error::FinanceError::Validation(format!(
                    "未找到账户: {}",
                    acc
                )));
            }
        } else {
            None
        };

        let rows = db
            .get_stats_by_account(account_filter.as_deref(), from_dt, to_dt)
            .await?;

        let rows: Vec<_> = if args.account.is_some() {
            rows.into_iter()
                .filter(|s| Some(&s.account_id) == account_filter.as_ref())
                .collect()
        } else {
            rows
        };

        return Ok(StatsView::ByAccount {
            rows,
            single_account: args.account.is_some(),
        });
    }

    // 层级分类统计
    if args.by_category {
        let (from_dt, to_dt) = resolve_bounds(args)?;
        let rows = db
            .get_hierarchical_category_stats_for(from_dt, to_dt, crate::models::TxType::Expense)
            .await?;
        let income_rows = db
            .get_hierarchical_category_stats_for(from_dt, to_dt, crate::models::TxType::Income)
            .await?;
        return Ok(StatsView::Hierarchical {
            title: hierarchical_title(args)?,
            rows,
            income_rows,
        });
    }

    // 自定义日期区间
    if args.from.is_some() {
        let (from_dt, to_dt) = resolve_bounds(args)?;
        let (from_dt, to_dt) = match (from_dt, to_dt) {
            (Some(from), Some(to)) => (from, to),
            _ => unreachable!("有 --from 时区间一定存在"),
        };
        let stats = db.get_stats_by_date_range(from_dt, to_dt).await?;
        return Ok(StatsView::Period(stats));
    }

    // 月度统计
    let now = Local::now();
    let (year, month) = match &args.month {
        Some(month_str) => parse_month(month_str)?,
        None => (now.year(), now.month()),
    };
    let stats = db.get_monthly_stats(year, month).await?;
    Ok(StatsView::Monthly(stats))
}

pub async fn execute(db: &Database, args: StatsArgs, output_format: OutputFormat) -> Result<()> {
    match compute(db, &args).await? {
        StatsView::Monthly(stats) => {
            print_monthly_stats(&stats, args.by_category, args.show_ids, output_format)
        }
        StatsView::Period(stats) => {
            print_period_stats(&stats, args.by_category, args.show_ids, output_format)
        }
        StatsView::Hierarchical {
            title,
            rows,
            income_rows,
        } => print_hierarchical_category_stats(
            &rows,
            &income_rows,
            &title,
            args.show_ids,
            output_format,
        ),
        StatsView::ByAccount {
            rows,
            single_account,
        } => print_account_stats(&rows, args.show_ids, single_account, output_format),
    }

    Ok(())
}
/// 打印月度统计结果
fn print_monthly_stats(
    stats: &MonthlyStats,
    by_category: bool,
    show_ids: bool,
    output_format: OutputFormat,
) {
    let title = match output_format {
        OutputFormat::Machine => format!("STATS:{}-{}", stats.year, stats.month),
        OutputFormat::Human => format!("{}年{}月 财务统计", stats.year, stats.month),
    };
    print_title(&title, output_format);
    print_empty_line();

    // 基本统计
    match output_format {
        OutputFormat::Machine => {
            println!("总收入: {}", stats.total_income);
            println!("总支出: {}", stats.total_expense);
            println!("净收支: {}", stats.net);
            println!("交易笔数: {}", stats.transaction_count);
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["项目", "金额"]);
            table.add_row(vec!["总收入", &format!("¥{}", stats.total_income)]);
            table.add_row(vec!["总支出", &format!("¥{}", stats.total_expense)]);

            let net_color = if stats.net >= Decimal::ZERO { "+" } else { "" };
            table.add_row(vec!["净收支", &format!("{}¥{}", net_color, stats.net)]);
            table.add_row(vec!["交易笔数", &stats.transaction_count.to_string()]);
            table.print();
        }
    }

    // 分类统计
    if by_category {
        print_empty_line();
        if !stats.category_breakdown.is_empty() {
            print_category_breakdown(
                &stats.category_breakdown,
                stats.total_expense,
                show_ids,
                output_format,
            );
        } else {
            match output_format {
                OutputFormat::Machine => println!("NO_CATEGORY_DATA"),
                OutputFormat::Human => println!("[信息] 暂无分类数据"),
            }
        }
    }
}

/// 打印自定义日期范围统计结果
fn print_period_stats(
    stats: &PeriodStats,
    by_category: bool,
    show_ids: bool,
    output_format: OutputFormat,
) {
    let from_str = stats.from.format("%Y-%m-%d").to_string();
    let to_str = stats.to.format("%Y-%m-%d").to_string();

    let title = if from_str == to_str {
        match output_format {
            OutputFormat::Machine => format!("STATS:{}", from_str),
            OutputFormat::Human => format!("{} 财务统计", from_str),
        }
    } else {
        match output_format {
            OutputFormat::Machine => format!("STATS:{}:{}", from_str, to_str),
            OutputFormat::Human => format!("{} 至 {} 财务统计", from_str, to_str),
        }
    };

    print_title(&title, output_format);
    print_empty_line();

    // 基本统计
    match output_format {
        OutputFormat::Machine => {
            println!("总收入: {}", stats.total_income);
            println!("总支出: {}", stats.total_expense);
            let net = stats.total_income - stats.total_expense;
            println!("净收支: {}", net);
            println!("交易笔数: {}", stats.transaction_count);
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["项目", "金额"]);
            table.add_row(vec!["总收入", &format!("¥{}", stats.total_income)]);
            table.add_row(vec!["总支出", &format!("¥{}", stats.total_expense)]);

            let net = stats.total_income - stats.total_expense;
            let net_color = if net >= Decimal::ZERO { "+" } else { "" };
            table.add_row(vec!["净收支", &format!("{}¥{}", net_color, net)]);
            table.add_row(vec!["交易笔数", &stats.transaction_count.to_string()]);
            table.print();
        }
    }

    // 分类统计
    if by_category && !stats.category_breakdown.is_empty() {
        print_empty_line();
        print_category_breakdown(
            &stats.category_breakdown,
            stats.total_expense,
            show_ids,
            output_format,
        );
    }
}

/// 打印分类统计表格
fn print_category_breakdown(
    category_breakdown: &std::collections::HashMap<String, (String, Decimal)>,
    total_expense: Decimal,
    show_ids: bool,
    output_format: OutputFormat,
) {
    print_title("支出分类占比", output_format);
    print_empty_line();

    let mut categories: Vec<_> = category_breakdown.iter().collect();
    // 按金额降序排序
    categories.sort_by_key(|b| std::cmp::Reverse(b.1 .1));

    match output_format {
        OutputFormat::Machine => {
            println!("分类|金额|占比");
            for (category_id, (category_name, amount)) in categories {
                let percentage = if total_expense > Decimal::ZERO {
                    (*amount / total_expense * Decimal::from(100)).round_dp(1)
                } else {
                    Decimal::ZERO
                };
                let display_name = if show_ids { category_id } else { category_name };
                println!("{}|{}|{}%", display_name, amount, percentage);
            }
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["分类", "金额", "占比"]);

            for (category_id, (category_name, amount)) in categories {
                let percentage = if total_expense > Decimal::ZERO {
                    (*amount / total_expense * Decimal::from(100)).round_dp(1)
                } else {
                    Decimal::ZERO
                };
                let display_name = if show_ids { category_id } else { category_name };
                table.add_row(vec![
                    display_name,
                    &format!("¥{}", amount),
                    &format!("{}%", percentage),
                ]);
            }
            table.print();
        }
    }
}

/// 打印层级分类统计
fn print_hierarchical_category_stats(
    stats: &[HierarchicalCategoryStats],
    income_stats: &[HierarchicalCategoryStats],
    title: &str,
    show_ids: bool,
    output_format: OutputFormat,
) {
    print_title(title, output_format);
    print_empty_line();

    let has_expense = stats.iter().any(|s| s.total_amount != Decimal::ZERO);
    let has_income = income_stats.iter().any(|s| s.total_amount != Decimal::ZERO);

    if !has_expense && !has_income {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("暂无数据"),
        }
        return;
    }

    if has_expense {
        print_category_section(stats, "分类", "总支出", "总计", show_ids, output_format);
    }

    if has_income {
        if has_expense {
            print_empty_line();
        }
        print_category_section(
            income_stats,
            "收入分类",
            "总收入",
            "收入总计",
            show_ids,
            output_format,
        );
    }
}

/// 打印一组（支出或收入）的层级分类表
fn print_category_section(
    stats: &[HierarchicalCategoryStats],
    header: &str,
    total_label: &str,
    machine_total_label: &str,
    show_ids: bool,
    output_format: OutputFormat,
) {
    match output_format {
        OutputFormat::Machine => {
            println!("{}|直接金额|汇总金额|占比", header);
            print_hierarchical_machine(stats, show_ids, "");

            // 打印总计
            let total: Decimal = stats.iter().map(|s| s.total_amount).sum();
            println!("{}|{}|{}|100%", machine_total_label, total, total);
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec![header, "直接金额", "汇总金额", "占比"]);

            // 递归添加行
            fn add_rows(
                table: &mut OutputTable,
                stats: &[HierarchicalCategoryStats],
                show_ids: bool,
                indent: usize,
            ) {
                for stat in stats {
                    // 跳过金额为0的分类
                    if stat.total_amount == Decimal::ZERO && stat.direct_amount == Decimal::ZERO {
                        continue;
                    }

                    // 缩进前缀
                    let prefix = "  ".repeat(indent);
                    let display_name = if show_ids {
                        format!("{}{}", prefix, stat.category_id)
                    } else {
                        format!("{}{}", prefix, stat.category_name)
                    };

                    // 直接金额（不为0时显示，负数表示退款）
                    let direct_str = if stat.direct_amount != Decimal::ZERO {
                        format!("¥{}", stat.direct_amount)
                    } else {
                        "-".to_string()
                    };

                    // 汇总金额（与直接金额不同或有子分类时显示）
                    let total_str =
                        if stat.total_amount != stat.direct_amount || !stat.children.is_empty() {
                            format!("¥{}", stat.total_amount)
                        } else {
                            "-".to_string()
                        };

                    // 占比显示（正数为支出，负数为退款）
                    let percentage_str = format!("{}%", stat.percentage);

                    table.add_row(vec![
                        &display_name,
                        &direct_str,
                        &total_str,
                        &percentage_str,
                    ]);

                    // 递归添加子分类
                    if !stat.children.is_empty() {
                        add_rows(table, &stat.children, show_ids, indent + 1);
                    }
                }
            }

            add_rows(&mut table, stats, show_ids, 0);
            table.print();

            // 打印总计（净额，已扣除退款）
            let total: Decimal = stats.iter().map(|s| s.total_amount).sum();
            print_empty_line();
            println!("{}: ¥{}", total_label, total);
        }
    }
}

/// 机器可读格式的层级分类统计
fn print_hierarchical_machine(stats: &[HierarchicalCategoryStats], show_ids: bool, prefix: &str) {
    for stat in stats {
        if stat.total_amount == Decimal::ZERO && stat.direct_amount == Decimal::ZERO {
            continue;
        }

        let display_name = if show_ids {
            format!("{}{}", prefix, stat.category_id)
        } else {
            format!("{}{}", prefix, stat.category_name)
        };

        let direct_str = if stat.direct_amount != Decimal::ZERO {
            stat.direct_amount.to_string()
        } else {
            "-".to_string()
        };

        let total_str = if stat.total_amount != stat.direct_amount || !stat.children.is_empty() {
            stat.total_amount.to_string()
        } else {
            "-".to_string()
        };

        println!(
            "{}|{}|{}|{}%",
            display_name, direct_str, total_str, stat.percentage
        );

        if !stat.children.is_empty() {
            let new_prefix = format!("{}/", display_name);
            print_hierarchical_machine(&stat.children, show_ids, &new_prefix);
        }
    }
}

/// 打印账户统计结果
fn print_account_stats(
    account_stats: &[crate::db::surreal::AccountStats],
    show_ids: bool,
    single_account: bool,
    output_format: OutputFormat,
) {
    if account_stats.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("\n[报表] 没有找到账户统计数据\n"),
        }
        return;
    }

    // 如果是单账户统计，简化标题
    let title = if single_account && account_stats.len() == 1 {
        let stats = &account_stats[0];
        let display_name = if show_ids {
            &stats.account_id
        } else {
            &stats.account_name
        };
        match output_format {
            OutputFormat::Machine => format!("ACCOUNT_STATS:{}", display_name),
            OutputFormat::Human => format!("账户「{}」统计", display_name),
        }
    } else {
        match output_format {
            OutputFormat::Machine => "ACCOUNT_STATS".to_string(),
            OutputFormat::Human => "账户统计".to_string(),
        }
    };

    print_title(&title, output_format);
    print_empty_line();

    // 计算总计
    let mut total_income = Decimal::ZERO;
    let mut total_expense = Decimal::ZERO;
    let mut total_count = 0usize;

    for stats in account_stats {
        total_income += stats.total_income;
        total_expense += stats.total_expense;
        total_count += stats.transaction_count;
    }

    match output_format {
        OutputFormat::Machine => {
            println!("账户|总收入|总支出|净流入|交易笔数");
            for stats in account_stats {
                let display_name = if show_ids {
                    &stats.account_id
                } else {
                    &stats.account_name
                };
                println!(
                    "{}|{}|{}|{}|{}",
                    display_name,
                    stats.total_income,
                    stats.total_expense,
                    stats.net_flow,
                    stats.transaction_count
                );
            }
            // 添加总计行（只在多账户时显示）
            if !single_account {
                let net_total = total_income - total_expense;
                println!(
                    "总计|{}|{}|{}|{}",
                    total_income, total_expense, net_total, total_count
                );
            }
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["账户", "总收入", "总支出", "净流入", "交易笔数"]);

            for stats in account_stats {
                let net_color = if stats.net_flow >= Decimal::ZERO {
                    "+"
                } else {
                    ""
                };
                let display_name = if show_ids {
                    &stats.account_id
                } else {
                    &stats.account_name
                };

                table.add_row(vec![
                    display_name,
                    &format!("¥{}", stats.total_income),
                    &format!("¥{}", stats.total_expense),
                    &format!("{}{}¥{}", net_color, "", stats.net_flow),
                    &stats.transaction_count.to_string(),
                ]);
            }

            // 添加总计行（只在多账户时显示）
            if !single_account {
                let net_total = total_income - total_expense;
                let net_color = if net_total >= Decimal::ZERO { "+" } else { "" };
                table.add_row(vec![
                    "─────────",
                    "─────────",
                    "─────────",
                    "─────────",
                    "─────────",
                ]);
                table.add_row(vec![
                    "总计",
                    &format!("¥{}", total_income),
                    &format!("¥{}", total_expense),
                    &format!("{}{}¥{}", net_color, "", net_total),
                    &total_count.to_string(),
                ]);
            }

            table.print();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_month_valid() {
        assert_eq!(parse_month("2025-04").unwrap(), (2025, 4));
        assert_eq!(parse_month("2024-12").unwrap(), (2024, 12));
        assert_eq!(parse_month("2023-01").unwrap(), (2023, 1));
    }

    #[test]
    fn test_parse_month_invalid_format() {
        assert!(parse_month("2025/04").is_err());
        assert!(parse_month("2025").is_err());
        assert!(parse_month("04-2025").is_err());
        assert!(parse_month("invalid").is_err());
    }

    #[test]
    fn test_parse_month_invalid_month() {
        assert!(parse_month("2025-00").is_err());
        assert!(parse_month("2025-13").is_err());
        assert!(parse_month("2025-99").is_err());
    }

    #[test]
    fn test_parse_month_invalid_year() {
        assert!(parse_month("invalid-04").is_err());
    }

    #[test]
    fn test_parse_date_valid() {
        let date = parse_date("2025-04-15").unwrap();
        assert_eq!(date.year(), 2025);
        assert_eq!(date.month(), 4);
        assert_eq!(date.day(), 15);

        assert_eq!(parse_date("2024-12-31").unwrap().to_string(), "2024-12-31");
        assert_eq!(parse_date("2023-01-01").unwrap().to_string(), "2023-01-01");
    }

    #[test]
    fn test_parse_date_invalid_format() {
        assert!(parse_date("2025/04/15").is_err());
        assert!(parse_date("2025-04").is_err()); // 缺少日
        assert!(parse_date("invalid").is_err());
    }

    #[test]
    fn test_parse_date_invalid_date() {
        assert!(parse_date("2025-02-30").is_err()); // 2月没有30日
        assert!(parse_date("2025-13-01").is_err()); // 没有13月
        assert!(parse_date("2025-00-15").is_err()); // 没有0月
    }
}
