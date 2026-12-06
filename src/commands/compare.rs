use chrono::NaiveDate;
use clap::Args;
use rust_decimal::Decimal;

use crate::db::surreal::Database;
use crate::error::Result;
use crate::output::{print_empty_line, print_title, OutputFormat, OutputTable};
use crate::time::parse_month;

/// 时间段对比分析（环比/同比）
#[derive(Args)]
pub struct CompareArgs {
    /// 对比月份（格式：YYYY-MM）
    #[arg(short, long)]
    pub month: String,

    /// 对比类型（mom: 环比, yoy: 同比, both: 两者）
    #[arg(short, long, default_value = "both")]
    pub compare_type: String,
}

/// 对比数据（打印与 MCP 共用）
pub struct CompareView {
    pub year: i32,
    pub month: u32,
    pub compare_type: CompareType,
    /// 目标月份
    pub target: crate::db::surreal::PeriodStats,
    /// 环比：上个月的 (年, 月) 与数据
    pub mom: Option<((i32, u32), crate::db::surreal::PeriodStats)>,
    /// 同比：去年同月的数据
    pub yoy: Option<((i32, u32), crate::db::surreal::PeriodStats)>,
}

fn month_range(
    year: i32,
    month: u32,
) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    let start = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| crate::error::FinanceError::Validation("无效的日期".to_string()))?;
    let end = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .ok_or_else(|| crate::error::FinanceError::Validation("无效的日期".to_string()))?;
    Ok((
        start.and_hms_opt(0, 0, 0).unwrap().and_utc(),
        end.and_hms_opt(0, 0, 0).unwrap().and_utc(),
    ))
}

/// 解析参数、取数，不打印
pub async fn compute(db: &Database, args: &CompareArgs) -> Result<CompareView> {
    let (year, month) = parse_month(&args.month)?;
    let compare_type = parse_compare_type(&args.compare_type)?;

    let (target_start, target_end) = month_range(year, month)?;
    let target = db.get_stats_by_date_range(target_start, target_end).await?;

    let (mom, yoy) = match compare_type {
        CompareType::Yoy => (None, Some(yoy_pair(db, year, month).await?)),
        CompareType::Mom => (Some(mom_pair(db, year, month).await?), None),
        CompareType::Both => (
            Some(mom_pair(db, year, month).await?),
            Some(yoy_pair(db, year, month).await?),
        ),
    };

    Ok(CompareView {
        year,
        month,
        compare_type,
        target,
        mom,
        yoy,
    })
}

/// 上月 (年, 月) 与数据
async fn mom_pair(
    db: &Database,
    year: i32,
    month: u32,
) -> Result<((i32, u32), crate::db::surreal::PeriodStats)> {
    let (prev_year, prev_month) = if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    };
    let (start, end) = month_range(prev_year, prev_month)?;
    let stats = db.get_stats_by_date_range(start, end).await?;
    Ok(((prev_year, prev_month), stats))
}

/// 去年同月 (年, 月) 与数据
async fn yoy_pair(
    db: &Database,
    year: i32,
    month: u32,
) -> Result<((i32, u32), crate::db::surreal::PeriodStats)> {
    let (start, end) = month_range(year - 1, month)?;
    let stats = db.get_stats_by_date_range(start, end).await?;
    Ok(((year - 1, month), stats))
}

pub async fn execute(db: &Database, args: CompareArgs, output_format: OutputFormat) -> Result<()> {
    let view = compute(db, &args).await?;

    let title = match output_format {
        OutputFormat::Machine => format!("COMPARE:{}-{}", view.year, view.month),
        OutputFormat::Human => format!("{}年{}月 财务对比分析", view.year, view.month),
    };
    print_title(&title, output_format);
    print_empty_line();
    print_overview(&view.target, output_format);

    if let Some(((prev_year, prev_month), prev_stats)) = &view.mom {
        print_mom_comparison(
            *prev_year,
            *prev_month,
            &view.target,
            prev_stats,
            output_format,
        );
    }
    if let Some(((last_year, last_month), yoy_stats)) = &view.yoy {
        print_yoy_comparison(
            *last_year,
            *last_month,
            &view.target,
            yoy_stats,
            output_format,
        );
    }

    Ok(())
}

/// 对比类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareType {
    Mom,  // 环比（与上月对比）
    Yoy,  // 同比（与去年同月对比）
    Both, // 两者
}

/// 一组对比数值：(项目, 本月, 对比期, 变化, 变化率%)
///
/// 口径与 CLI 打印一致：收入/支出按对比期正数为基准，净收支用|对比期|做分母，
/// 笔数按对比期笔数；基准为 0 时变化率记 0。
pub fn comparison_values(
    target: &crate::db::surreal::PeriodStats,
    base: &crate::db::surreal::PeriodStats,
) -> Vec<(&'static str, Decimal, Decimal, Decimal, Decimal)> {
    let pct = |change: Decimal, base_value: Decimal| {
        if base_value > Decimal::ZERO {
            (change / base_value * Decimal::from(100)).round_dp(1)
        } else {
            Decimal::ZERO
        }
    };

    let income_change = target.total_income - base.total_income;
    let expense_change = target.total_expense - base.total_expense;

    let target_net = target.total_income - target.total_expense;
    let base_net = base.total_income - base.total_expense;
    let net_change = target_net - base_net;
    let net_pct = if base_net != Decimal::ZERO {
        (net_change / base_net.abs() * Decimal::from(100)).round_dp(1)
    } else {
        Decimal::ZERO
    };

    let count_change = target.transaction_count as i64 - base.transaction_count as i64;
    let count_pct = pct(
        Decimal::from(count_change),
        Decimal::from(base.transaction_count as i64),
    );

    vec![
        (
            "收入",
            target.total_income,
            base.total_income,
            income_change,
            pct(income_change, base.total_income),
        ),
        (
            "支出",
            target.total_expense,
            base.total_expense,
            expense_change,
            pct(expense_change, base.total_expense),
        ),
        ("净收支", target_net, base_net, net_change, net_pct),
        (
            "交易笔数",
            Decimal::from(target.transaction_count as i64),
            Decimal::from(base.transaction_count as i64),
            Decimal::from(count_change),
            count_pct,
        ),
    ]
}

/// 打印概览
fn print_overview(stats: &crate::db::surreal::PeriodStats, output_format: OutputFormat) {
    match output_format {
        OutputFormat::Machine => {
            println!("OVERVIEW");
            println!("项目|金额|笔数");
            println!("总收入|{}|{}", stats.total_income, stats.transaction_count);
            println!("总支出|{}|", stats.total_expense);
            let net = stats.total_income - stats.total_expense;
            println!("净收支|{}|", net);
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["项目", "金额", "笔数"]);
            table.add_row(vec![
                "总收入",
                &format!("¥{}", stats.total_income),
                &stats.transaction_count.to_string(),
            ]);
            table.add_row(vec!["总支出", &format!("¥{}", stats.total_expense), ""]);

            let net = stats.total_income - stats.total_expense;
            let net_str = if net >= Decimal::ZERO {
                format!("+¥{}", net)
            } else {
                format!("-¥{}", net.abs())
            };
            table.add_row(vec!["净收支", &net_str, ""]);

            table.print();
            print_empty_line();
        }
    }
}

/// 打印环比对比
fn print_mom_comparison(
    prev_year: i32,
    prev_month: u32,
    target_stats: &crate::db::surreal::PeriodStats,
    prev_stats: &crate::db::surreal::PeriodStats,
    output_format: OutputFormat,
) {
    let title = match output_format {
        OutputFormat::Machine => format!("MOM:{}-{}", prev_year, prev_month),
        OutputFormat::Human => format!("环比对比（vs {}年{}月）", prev_year, prev_month),
    };
    print_title(&title, output_format);
    print_empty_line();

    match output_format {
        OutputFormat::Machine => {
            println!("项目|本月|上月|变化|变化率");

            // 收入对比
            let income_change = target_stats.total_income - prev_stats.total_income;
            let income_change_pct = if prev_stats.total_income > Decimal::ZERO {
                (income_change / prev_stats.total_income * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "收入|{}|{}|{}|{}%",
                target_stats.total_income,
                prev_stats.total_income,
                income_change,
                income_change_pct
            );

            // 支出对比
            let expense_change = target_stats.total_expense - prev_stats.total_expense;
            let expense_change_pct = if prev_stats.total_expense > Decimal::ZERO {
                (expense_change / prev_stats.total_expense * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "支出|{}|{}|{}|{}%",
                target_stats.total_expense,
                prev_stats.total_expense,
                expense_change,
                expense_change_pct
            );

            // 净收支对比
            let target_net = target_stats.total_income - target_stats.total_expense;
            let prev_net = prev_stats.total_income - prev_stats.total_expense;
            let net_change = target_net - prev_net;
            let net_change_pct = if prev_net != Decimal::ZERO {
                (net_change / prev_net.abs() * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "净收支|{}|{}|{}|{}%",
                target_net, prev_net, net_change, net_change_pct
            );

            // 交易笔数对比
            let count_change =
                target_stats.transaction_count as i64 - prev_stats.transaction_count as i64;
            let count_change_pct = if prev_stats.transaction_count > 0 {
                (Decimal::from(count_change) / Decimal::from(prev_stats.transaction_count)
                    * Decimal::from(100))
                .round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "交易笔数|{}|{}|{}|{}%",
                target_stats.transaction_count,
                prev_stats.transaction_count,
                count_change,
                count_change_pct
            );
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["项目", "本月", "上月", "变化", "变化率"]);

            // 收入对比
            let income_change = target_stats.total_income - prev_stats.total_income;
            let income_change_pct = if prev_stats.total_income > Decimal::ZERO {
                (income_change / prev_stats.total_income * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "收入",
                &format!("¥{}", target_stats.total_income),
                &format!("¥{}", prev_stats.total_income),
                &format_change(income_change),
                &format_change_pct(income_change_pct),
            ]);

            // 支出对比
            let expense_change = target_stats.total_expense - prev_stats.total_expense;
            let expense_change_pct = if prev_stats.total_expense > Decimal::ZERO {
                (expense_change / prev_stats.total_expense * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "支出",
                &format!("¥{}", target_stats.total_expense),
                &format!("¥{}", prev_stats.total_expense),
                &format_change(expense_change),
                &format_change_pct(expense_change_pct),
            ]);

            // 净收支对比
            let target_net = target_stats.total_income - target_stats.total_expense;
            let prev_net = prev_stats.total_income - prev_stats.total_expense;
            let net_change = target_net - prev_net;
            let net_change_pct = if prev_net != Decimal::ZERO {
                (net_change / prev_net.abs() * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "净收支",
                &format_net(target_net),
                &format_net(prev_net),
                &format_change(net_change),
                &format_change_pct(net_change_pct),
            ]);

            // 交易笔数对比
            let count_change =
                target_stats.transaction_count as i64 - prev_stats.transaction_count as i64;
            let count_change_pct = if prev_stats.transaction_count > 0 {
                (Decimal::from(count_change) / Decimal::from(prev_stats.transaction_count)
                    * Decimal::from(100))
                .round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "交易笔数",
                &target_stats.transaction_count.to_string(),
                &prev_stats.transaction_count.to_string(),
                &format!("{:+}", count_change),
                &format_change_pct(count_change_pct),
            ]);

            table.print();
        }
    }

    print_empty_line();
}

/// 打印同比对比
fn print_yoy_comparison(
    last_year: i32,
    month: u32,
    target_stats: &crate::db::surreal::PeriodStats,
    yoy_stats: &crate::db::surreal::PeriodStats,
    output_format: OutputFormat,
) {
    let title = match output_format {
        OutputFormat::Machine => format!("YOY:{}-{}", last_year, month),
        OutputFormat::Human => format!("同比对比（vs {}年{}月）", last_year, month),
    };
    print_title(&title, output_format);
    print_empty_line();

    match output_format {
        OutputFormat::Machine => {
            println!("项目|本月|去年同期|变化|变化率");

            // 收入对比
            let income_change = target_stats.total_income - yoy_stats.total_income;
            let income_change_pct = if yoy_stats.total_income > Decimal::ZERO {
                (income_change / yoy_stats.total_income * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "收入|{}|{}|{}|{}%",
                target_stats.total_income, yoy_stats.total_income, income_change, income_change_pct
            );

            // 支出对比
            let expense_change = target_stats.total_expense - yoy_stats.total_expense;
            let expense_change_pct = if yoy_stats.total_expense > Decimal::ZERO {
                (expense_change / yoy_stats.total_expense * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "支出|{}|{}|{}|{}%",
                target_stats.total_expense,
                yoy_stats.total_expense,
                expense_change,
                expense_change_pct
            );

            // 净收支对比
            let target_net = target_stats.total_income - target_stats.total_expense;
            let yoy_net = yoy_stats.total_income - yoy_stats.total_expense;
            let net_change = target_net - yoy_net;
            let net_change_pct = if yoy_net != Decimal::ZERO {
                (net_change / yoy_net.abs() * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "净收支|{}|{}|{}|{}%",
                target_net, yoy_net, net_change, net_change_pct
            );

            // 交易笔数对比
            let count_change =
                target_stats.transaction_count as i64 - yoy_stats.transaction_count as i64;
            let count_change_pct = if yoy_stats.transaction_count > 0 {
                (Decimal::from(count_change) / Decimal::from(yoy_stats.transaction_count)
                    * Decimal::from(100))
                .round_dp(1)
            } else {
                Decimal::ZERO
            };
            println!(
                "交易笔数|{}|{}|{}|{}%",
                target_stats.transaction_count,
                yoy_stats.transaction_count,
                count_change,
                count_change_pct
            );
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["项目", "本月", "去年同期", "变化", "变化率"]);

            // 收入对比
            let income_change = target_stats.total_income - yoy_stats.total_income;
            let income_change_pct = if yoy_stats.total_income > Decimal::ZERO {
                (income_change / yoy_stats.total_income * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "收入",
                &format!("¥{}", target_stats.total_income),
                &format!("¥{}", yoy_stats.total_income),
                &format_change(income_change),
                &format_change_pct(income_change_pct),
            ]);

            // 支出对比
            let expense_change = target_stats.total_expense - yoy_stats.total_expense;
            let expense_change_pct = if yoy_stats.total_expense > Decimal::ZERO {
                (expense_change / yoy_stats.total_expense * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "支出",
                &format!("¥{}", target_stats.total_expense),
                &format!("¥{}", yoy_stats.total_expense),
                &format_change(expense_change),
                &format_change_pct(expense_change_pct),
            ]);

            // 净收支对比
            let target_net = target_stats.total_income - target_stats.total_expense;
            let yoy_net = yoy_stats.total_income - yoy_stats.total_expense;
            let net_change = target_net - yoy_net;
            let net_change_pct = if yoy_net != Decimal::ZERO {
                (net_change / yoy_net.abs() * Decimal::from(100)).round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "净收支",
                &format_net(target_net),
                &format_net(yoy_net),
                &format_change(net_change),
                &format_change_pct(net_change_pct),
            ]);

            // 交易笔数对比
            let count_change =
                target_stats.transaction_count as i64 - yoy_stats.transaction_count as i64;
            let count_change_pct = if yoy_stats.transaction_count > 0 {
                (Decimal::from(count_change) / Decimal::from(yoy_stats.transaction_count)
                    * Decimal::from(100))
                .round_dp(1)
            } else {
                Decimal::ZERO
            };
            table.add_row(vec![
                "交易笔数",
                &target_stats.transaction_count.to_string(),
                &yoy_stats.transaction_count.to_string(),
                &format!("{:+}", count_change),
                &format_change_pct(count_change_pct),
            ]);

            table.print();
        }
    }

    print_empty_line();
}

/// 格式化变化（带符号）
fn format_change(change: Decimal) -> String {
    if change >= Decimal::ZERO {
        format!("+¥{}", change)
    } else {
        format!("-¥{}", change.abs())
    }
}

/// 格式化变化率（带符号和百分比）
fn format_change_pct(change_pct: Decimal) -> String {
    if change_pct >= Decimal::ZERO {
        format!("+{}%", change_pct)
    } else {
        format!("{}%", change_pct)
    }
}

/// 格式化净收支（带符号）
fn format_net(net: Decimal) -> String {
    if net >= Decimal::ZERO {
        format!("+¥{}", net)
    } else {
        format!("-¥{}", net.abs())
    }
}

/// 解析对比类型
fn parse_compare_type(compare_type: &str) -> Result<CompareType> {
    match compare_type.to_lowercase().as_str() {
        "mom" | "m" | "环比" => Ok(CompareType::Mom),
        "yoy" | "y" | "同比" => Ok(CompareType::Yoy),
        "both" | "b" | "all" | "全部" => Ok(CompareType::Both),
        _ => Err(crate::error::FinanceError::Validation(format!(
            "无效的对比类型: {}，支持 mom/yoy/both",
            compare_type
        ))),
    }
}
