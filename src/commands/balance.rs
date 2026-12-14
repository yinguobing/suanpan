use clap::Args;
use rust_decimal::Decimal;

use crate::balance;
use crate::db::surreal::Database;
use crate::error::{FinanceError, Result};
use crate::output::{print_empty_line, print_title, OutputFormat, OutputTable};

/// 查看账户余额
#[derive(Args)]
pub struct BalanceArgs {
    /// 只看某个账户（名称或 ID）
    #[arg(short, long)]
    pub account: Option<String>,

    /// 连余额为 0 的账户一起显示
    #[arg(long)]
    pub show_zero: bool,

    /// 显示账户 ID 而非名称
    #[arg(long)]
    pub show_ids: bool,
}

fn money(v: Decimal) -> String {
    format!("{:.2}", v)
}

pub async fn execute(db: &Database, args: BalanceArgs, output_format: OutputFormat) -> Result<()> {
    let accounts = db.list_accounts().await?;
    let rows = db.all_ledger_rows().await?;
    let mut balances = balance::compute(&accounts, &rows);

    if let Some(filter) = args.account.as_deref() {
        let filter = filter.trim();
        let matched: Vec<_> = balances
            .iter()
            .filter(|b| b.id == filter || b.name == filter)
            .cloned()
            .collect();
        if matched.is_empty() {
            return Err(FinanceError::Validation(format!(
                "未找到账户 '{}'",
                filter
            )));
        }
        balances = matched;
    } else if !args.show_zero {
        balances.retain(|b| b.balance != Decimal::ZERO);
    }

    // 余额从大到小；应收/应付（人账户）排在后面，读起来更顺
    balances.sort_by(|a, b| b.balance.cmp(&a.balance));

    if balances.is_empty() {
        match output_format {
            OutputFormat::Machine => println!("NO_DATA"),
            OutputFormat::Human => println!("没有余额不为零的账户"),
        }
        return Ok(());
    }

    let (positive, negative, net) = balance::summarize(&balances);

    match output_format {
        OutputFormat::Machine => {
            println!("ACCOUNT|OPENING|INFLOW|OUTFLOW|BALANCE");
            for b in &balances {
                let name = if args.show_ids { &b.id } else { &b.name };
                println!(
                    "{}|{}|{}|{}|{}",
                    name,
                    money(b.opening),
                    money(b.inflow),
                    money(b.outflow),
                    money(b.balance)
                );
            }
            println!("POSITIVE|{}", money(positive));
            println!("NEGATIVE|{}", money(negative));
            println!("NET|{}", money(net));
        }
        OutputFormat::Human => {
            print_title("账户余额", output_format);
            print_empty_line();

            let mut table = OutputTable::new(output_format);
            table.set_header(vec!["账户", "期初", "流入", "流出", "余额"]);
            for b in &balances {
                let name = if args.show_ids { &b.id } else { &b.name };
                table.add_row(vec![
                    name,
                    &format!("¥{}", money(b.opening)),
                    &format!("+{}", money(b.inflow)),
                    &format!("-{}", money(b.outflow)),
                    &format!("¥{}", money(b.balance)),
                ]);
            }
            table.print();

            print_empty_line();
            println!("正余额合计: ¥{}", money(positive));
            println!("负余额合计: ¥{}", money(negative));
            println!("净资产:     ¥{}", money(net));
            if accounts.iter().all(|a| a.opening_balance == Decimal::ZERO) {
                println!();
                println!("[提示] 所有账户期初余额都是 0，余额只反映账本记录。");
                println!("       给账户设一次期初：suanpan account opening <账户名> <金额> --date 2026-01-01");
            }
        }
    }

    Ok(())
}
