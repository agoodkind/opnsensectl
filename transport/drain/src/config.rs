use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub qemu_socket: PathBuf,
    pub bridge_socket: PathBuf,
}

impl Config {
    pub fn load(mut arguments: impl Iterator<Item = OsString>) -> Result<Self> {
        let usage = "Run transport-drain --config PATH.";
        ensure!(
            arguments.next().as_deref() == Some("--config".as_ref()),
            usage
        );
        let path = PathBuf::from(arguments.next().context(usage)?);
        ensure!(arguments.next().is_none(), usage);
        let text = fs::read_to_string(&path)
            .with_context(|| format!("Cannot read {}.", path.display()))?;
        let config: Self = toml::from_str(&text)
            .with_context(|| format!("Invalid configuration in {}.", path.display()))?;
        ensure!(
            config.qemu_socket.is_absolute(),
            "Set qemu_socket to an absolute path."
        );
        ensure!(
            config.bridge_socket.is_absolute(),
            "Set bridge_socket to an absolute path."
        );
        ensure!(
            config.qemu_socket != config.bridge_socket,
            "Set qemu_socket and bridge_socket to different paths."
        );
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_one_config_file_and_distinct_absolute_socket_paths() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("config.toml");
        let load = || Config::load(["--config".into(), path.clone().into_os_string()].into_iter());
        assert!(Config::load(std::iter::empty()).is_err());
        assert!(load().is_err());
        for text in [
            "qemu_socket = '/q'",
            "bridge_socket = '/b'",
            "qemu_socket = '/q'\nbridge_socket = 'b'",
            "qemu_socket = 'q'\nbridge_socket = '/b'",
            "qemu_socket = '/q'\nbridge_socket = '/q'",
        ] {
            fs::write(&path, text)?;
            assert!(load().is_err());
        }
        fs::write(path.as_path(), "qemu_socket = '/q'\nbridge_socket = '/b'")?;
        let config = load()?;
        assert_eq!(config.qemu_socket, PathBuf::from("/q"));
        assert_eq!(config.bridge_socket, PathBuf::from("/b"));
        Ok(())
    }
}
