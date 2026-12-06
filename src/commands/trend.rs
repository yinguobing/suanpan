use chrono::{Local, NaiveDate};
use clap::Args;
use rust_decimal::Decimal;

use crate::db::surreal::{Database, TrendPeriod, TrendStats};
use crate::error::Result;
use crate::output::{print_empty_line, print_title, OutputFormat, OutputTable};
use crate::time::parse_date;

/// 趋势分析
#[derive(Args)]
pub struct TrendArgs {
    /// 周期类型（day: 日, week: 周, month: 月, quarter: 季度, year: 年）
    #[arg(short, long, default_value = "month")]
    pub period: String,

    /// 起始日期（格式：YYYY-MM-DD）
    #[arg(long)]
    pub from: Option<String>,

    /// 结束日期（格式：YYYY-MM-DD，需与 --from 同时使用）
    #[arg(long, requires = "from")]
    pub to: Option<String>,

    /// 按分类展示趋势
    #[arg(long)]
    pub by_category: bool,

    /// 显示分类/账户 ID 而非名称
    #[arg(long)]
    pub show_ids: bool,
}

/// 分类趋势：(分类路径, [(周期标签, 金额)])
pub type CategoryTrends = Vec<(String, Vec<(String, Decimal)>)>;

/// 趋势数据（打印与 MCP 共用，不含任何格式化）
pub struct TrendView {
    pub period: TrendPeriod,
    pub from_date: NaiveDate,
    pub to_date: NaiveDate,
    pub stats: Vec<TrendStats>,
    /// 仅在 `--by-category` 时填充
    pub category_trends: Option<CategoryTrends>,
}

/// 解析参数、取数，不打印
pub async fn compute(db: &Database, args: &TrendArgs) -> Result<TrendView> {
    let period: TrendPeriod = args.period.parse()?;

    // 解析日期范围
    let (from_date, to_date) = if let Some(from_str) = &args.from {
        let from = parse_date(from_str)?;
        let to = match &args.to {
            Some(to_str) => parse_date(to_str)?,
            None => Local::now().date_naive(),
        };

        if from > to {
            return Err(crate::error::FinanceError::Validation(
                "起始日期不能晚于结束日期".to_string(),
            ));
        }

        (from, to)
    } else {
        // 默认最近6个月
        let today = Local::now().date_naive();
        let from = today
            .checked_sub_months(chrono::Months::new(6))
            .unwrap_or(today);
        (from, today)
    };

    let from_dt = from_date.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let to_dt = to_date.and_hms_opt(23, 59, 59).unwrap().and_utc();

    let stats = db.get_trend_stats(period, from_dt, to_dt).await?;

    let category_trends = if args.by_category {
        Some(db.get_category_trend_stats(period, from_dt, to_dt).await?)
    } else {
        None
    };

    Ok(TrendView {
        period,
        from_date,
        to_date,
        stats,
        category_trends,
    })
}

pub async fn execute(db: &Database, args: TrendArgs, output_format: OutputFormat) -> Result<()> {
    let view = compute(db, &args).await?;

    print_trend_stats(
        &view.stats,
        &view.period,
        view.from_date,
        view.to_date,
        output_format,
    );

    if let Some(category_trends) = &view.category_trends {
        print_category_trends(category_trends, &view.period, args.show_ids, output_format);
    }

    Ok(())
}

/// 打印趋势统计
fn print_trend_stats(
    stats: &[TrendStats],
    period: &TrendPeriod,
    from_date: NaiveDate,
    to_date: NaiveDate,
    output_format: OutputFormat,
) {
    let period_name = match period {
        TrendPeriod::Day => "日",
        TrendPeriod::Week => "周",
        TrendPeriod::Month => "月",
        TrendPeriod::Quarter => "季度",
        TrendPeriod::Year => "年",
    };

    let title = match output_format {
        OutputFormat::Machine => format!("TREND:{}:{}:{}", period_name, from_date, to_date),
        OutputFormat::Human => format!("{}趋势分析 ({} 至 {})", period_name, from_date, to_date),
    };
    print_title(&title, output_format);
    print_empty_line();

    if stats.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("暂无数据"),
        }
        return;
    }

    // 计算总计
    let mut total_income = Decimal::ZERO;
    let mut total_expense = Decimal::ZERO;
    let mut total_count = 0usize;

    for stat in stats {
        total_income += stat.income;
        total_expense += stat.expense;
        total_count += stat.transaction_count;
    }

    match output_format {
        OutputFormat::Machine => {
            println!("时间周期|收入|支出|净收支|笔数");
            for stat in stats {
                let net = stat.income - stat.expense;
                println!(
                    "{}|{}|{}|{}|{}",
                    stat.period_label, stat.income, stat.expense, net, stat.transaction_count
                );
            }
            // 总计行
            let total_net = total_income - total_expense;
            println!(
                "总计|{}|{}|{}|{}",
                total_income, total_expense, total_net, total_count
            );
        }
        OutputFormat::Human => {
            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["时间周期", "收入", "支出", "净收支", "笔数"]);

            for stat in stats {
                let net = stat.income - stat.expense;
                let net_str = format_net(net);

                table.add_row(vec![
                    &stat.period_label,
                    &format!("¥{}", stat.income),
                    &format!("¥{}", stat.expense),
                    &net_str,
                    &stat.transaction_count.to_string(),
                ]);
            }

            // 添加总计行
            let total_net = total_income - total_expense;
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
                &format_net(total_net),
                &total_count.to_string(),
            ]);

            table.print();
        }
    }

    // 计算平均值
    let avg_income = if !stats.is_empty() {
        total_income / Decimal::from(stats.len())
    } else {
        Decimal::ZERO
    };
    let avg_expense = if !stats.is_empty() {
        total_expense / Decimal::from(stats.len())
    } else {
        Decimal::ZERO
    };

    print_empty_line();
    match output_format {
        OutputFormat::Machine => {
            println!("平均值: 收入:{}|支出:{}", avg_income, avg_expense);
        }
        OutputFormat::Human => {
            println!("平均值: 收入 ¥{} | 支出 ¥{}", avg_income, avg_expense);
        }
    }
}

/// 打印分类趋势
fn print_category_trends(
    trends: &[(String, Vec<(String, Decimal)>)],
    period: &TrendPeriod,
    show_ids: bool,
    output_format: OutputFormat,
) {
    let period_name = match period {
        TrendPeriod::Day => "日",
        TrendPeriod::Week => "周",
        TrendPeriod::Month => "月",
        TrendPeriod::Quarter => "季度",
        TrendPeriod::Year => "年",
    };

    print_empty_line();
    let title = match output_format {
        OutputFormat::Machine => format!("CATEGORY_TREND:{}", period_name),
        OutputFormat::Human => format!("分类{}度支出趋势", period_name),
    };
    print_title(&title, output_format);
    print_empty_line();

    if trends.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("暂无分类数据"),
        }
        return;
    }

    // 获取所有时间周期（以第一个分类的时间序列为准）
    let periods: Vec<String> = trends
        .first()
        .map(|(_, data)| data.iter().map(|(p, _)| p.clone()).collect())
        .unwrap_or_default();

    if periods.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("暂无数据"),
        }
        return;
    }

    match output_format {
        OutputFormat::Machine => {
            // 打印表头
            let mut header = vec!["分类".to_string()];
            header.extend(periods.iter().cloned());
            println!("{}", header.join("|"));

            // 为每个分类添加一行
            for (category_id, data) in trends {
                let display_name = if show_ids {
                    category_id.clone()
                } else {
                    // 简化显示：只显示最后一部分
                    category_id
                        .split('/')
                        .next_back()
                        .unwrap_or(category_id)
                        .to_string()
                };

                let mut row = vec![display_name];
                for (_, amount) in data {
                    if *amount > Decimal::ZERO {
                        row.push(amount.to_string());
                    } else {
                        row.push("-".to_string());
                    }
                }
                println!("{}", row.join("|"));
            }
        }
        OutputFormat::Human => {
            // 创建表格
            let mut table = OutputTable::new(output_format);
            let mut headers = vec!["分类".to_string()];
            headers.extend(periods.iter().cloned());
            table.set_header(headers.iter().map(|s| s.as_str()).collect());

            // 为每个分类添加一行
            for (category_id, data) in trends {
                let display_name = if show_ids {
                    category_id.clone()
                } else {
                    // 简化显示：只显示最后一部分
                    category_id
                        .split('/')
                        .next_back()
                        .unwrap_or(category_id)
                        .to_string()
                };

                let mut row = vec![display_name];
                for (_, amount) in data {
                    if *amount > Decimal::ZERO {
                        row.push(format!("¥{}", amount));
                    } else {
                        row.push("-".to_string());
                    }
                }
                table.add_row(row.iter().map(|s| s.as_str()).collect());
            }

            table.print();
        }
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
