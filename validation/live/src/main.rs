use anyhow::Result;
use anyhow::bail;
use serial_trials::report::summarize;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

mod provision;

fn main() -> Result<ExitCode> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [cmd, media, key, signature] if cmd == "create" => {
            provision::create(media, key, signature)?
        }
        [cmd, dirs @ ..] if cmd == "summary" => {
            let report = summarize(&dirs.iter().map(PathBuf::from).collect::<Vec<_>>())?;
            println!("{}", serde_json::to_string(&report)?);
            if !report.passed() {
                return Ok(ExitCode::FAILURE);
            }
        }
        [cmd, helper] if cmd == "prepare" => serial_trials::setup::prepare(helper, None)?,
        [cmd, helper, inputs] if cmd == "prepare" => {
            serial_trials::setup::prepare(helper, Some(Path::new(inputs)))?
        }
        [cmd, dir, count] if cmd == "cycle" => {
            serial_trials::lifecycle::cycles(Path::new(dir), count.parse()?)?
        }
        [cmd, dir] if cmd == "control" => serial_trials::runner::control(Path::new(dir))?,
        [cmd, dir, first, last] if cmd == "run" => {
            serial_trials::runner::run(Path::new(dir), first.parse()?, last.parse()?)?
        }
        _ => bail!(
            "Use serial-trials create MEDIA PUBLIC_KEY SIGNATURE, prepare GUEST_BINARY [BASELINE_INPUTS], run DIR FIRST LAST, control DIR, cycle DIR COUNT or summary DIR ..."
        ),
    }
    Ok(ExitCode::SUCCESS)
}
