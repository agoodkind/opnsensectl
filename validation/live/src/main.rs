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
        #[cfg(feature = "rust-services")]
        [cmd, socket] if cmd == "echo-client" => {
            serial_trials::echo::client(Path::new(socket), None)?
        }
        #[cfg(feature = "rust-services")]
        [cmd, socket, control] if cmd == "echo-client" => {
            serial_trials::echo::client(Path::new(socket), Some(Path::new(control)))?
        }
        #[cfg(feature = "rust-services")]
        [cmd, socket] if cmd == "reject-service" => serial_trials::echo::reject(Path::new(socket))?,
        [cmd, dir] if cmd == "journal" => {
            print!("{}", serial_trials::report::journal(Path::new(dir))?)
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
        #[cfg(feature = "management-cases")]
        [cmd, dir] if cmd == "transfer-cases" => serial_trials::transfers::run(Path::new(dir))?,
        #[cfg(feature = "management-cases")]
        [cmd, dir, case] if cmd == "stalls" => {
            serial_trials::stalls::run(Path::new(dir), case, None)?
        }
        #[cfg(feature = "management-cases")]
        [cmd, dir, case, executable] if cmd == "stalls" => {
            serial_trials::stalls::run(Path::new(dir), case, Some(Path::new(executable)))?
        }
        #[cfg(feature = "management-cases")]
        [cmd, dir, case] if cmd == "upload-lifecycle" => {
            serial_trials::transfers::lifecycle(Path::new(dir), case)?
        }
        #[cfg(feature = "management-cases")]
        [cmd, dir, case] if cmd == "interrupt" => {
            serial_trials::interrupt::run(Path::new(dir), case)?
        }
        #[cfg(feature = "management-cases")]
        [cmd, dir, case] if cmd == "concurrent" => {
            serial_trials::transfers::streams(Path::new(dir), case)?
        }
        [cmd, dir, helper] if cmd == "cancel-command" => {
            serial_trials::cases::cancel_command(Path::new(dir), helper)?
        }
        [cmd, dir] if cmd == "boundaries" => serial_trials::cases::boundaries(Path::new(dir))?,
        [cmd, dir, original] if cmd == "configuration" => {
            serial_trials::cases::configuration(Path::new(dir), Path::new(original))?
        }
        [cmd, dir] if cmd == "control" => serial_trials::runner::control(Path::new(dir))?,
        [cmd, dir, first, last] if cmd == "run" => {
            serial_trials::runner::run(Path::new(dir), first.parse()?, last.parse()?)?
        }
        _ => bail!(
            "Use serial-trials create MEDIA PUBLIC_KEY SIGNATURE, prepare GUEST_BINARY [BASELINE_INPUTS], run DIR FIRST LAST, control DIR, cycle DIR COUNT, cancel-command DIR HELPER, transfer-cases DIR, upload-lifecycle DIR CASE, concurrent DIR CASE, interrupt DIR CASE, stalls DIR CASE [EXECUTABLE], boundaries DIR, configuration DIR ORIGINAL, journal TRIAL_DIR or summary DIR ..."
        ),
    }
    Ok(ExitCode::SUCCESS)
}
