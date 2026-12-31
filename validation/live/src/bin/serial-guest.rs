use anyhow::Result;
use anyhow::bail;
use serial_trials::guest;
use serial_trials::guest::Operation;
#[cfg(feature = "rust-services")]
#[path = "serial-guest/workload.rs"]
mod workload;

fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        #[cfg(feature = "rust-services")]
        [cmd, socket] if cmd == "echo" => {
            serial_trials::echo::server(std::path::Path::new(socket))?
        }
        [cmd] if cmd == "owners" => println!(
            "{}",
            serde_json::to_string(&serial_trials::ownership::snapshot()?)?
        ),
        #[cfg(feature = "rust-services")]
        [cmd, marker] if cmd == "blocked-command" => workload::parent(marker)?,
        #[cfg(feature = "rust-services")]
        [cmd, marker, parent] if cmd == "blocked-child" => {
            workload::child(marker, parent.parse()?)?
        }
        #[cfg(feature = "rust-services")]
        [cmd, first, second] if cmd == "command-members" => {
            workload::members(first.parse()?, second.parse()?)?
        }
        [cmd] if cmd == "trace-descriptor" => serial_trials::trace::descriptor()?,
        [cmd, trace, pid, fd] if cmd == "trace-counts" => {
            serial_trials::trace::count(trace, pid.parse()?, fd.parse()?)?
        }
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
            "Use serial-guest owners, symbols, progress KEY, inspect KEY, trace-descriptor, trace-counts TRACE PID FD or retire KEY RECORD"
        ),
    }
    Ok(())
}
