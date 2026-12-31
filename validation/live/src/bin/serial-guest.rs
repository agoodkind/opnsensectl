use anyhow::Result;
use anyhow::bail;
use serial_trials::guest;
use serial_trials::guest::Operation;

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [cmd] if cmd == "owners" => println!(
            "{}",
            serde_json::to_string(&serial_trials::ownership::snapshot()?)?
        ),
        [cmd] if cmd == "symbols" => println!("{}", guest::kernel_symbols()?),
        [cmd, key] if cmd == "progress" || cmd == "inspect" => {
            let operation = if cmd == "inspect" {
                Operation::Inspect
            } else {
                Operation::Progress
            };
            let info = guest::upload(key.parse()?, operation)?;
            println!("{}", serde_json::to_string(&info)?);
        }
        [cmd, key, expected] if cmd == "retire" => {
            guest::upload(
                key.parse()?,
                Operation::Retire(serde_json::from_str(expected)?),
            )?;
        }
        _ => bail!(
            "Use serial-guest owners, symbols, progress KEY, inspect KEY or retire KEY RECORD"
        ),
    }
    Ok(())
}
