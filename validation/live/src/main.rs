use anyhow::Result;
use anyhow::bail;
use std::process::ExitCode;

mod provision;

fn main() -> Result<ExitCode> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [cmd, media, key, signature] if cmd == "create" => {
            provision::create(media, key, signature)?
        }
        _ => bail!("Use serial-trials create MEDIA PUBLIC_KEY SIGNATURE"),
    }
    Ok(ExitCode::SUCCESS)
}
