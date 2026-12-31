use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_upgrade::Event;
use opnsense_upgrade::Level;
use opnsense_upgrade::Observer;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    api_key_env: String,
    from: String,
    alert_email: String,
    subject_prefix: String,
    bind_iface: Option<String>,
    min_level: Severity,
}

#[derive(Clone, Copy, PartialEq, PartialOrd, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Info,
    Warn,
    Error,
}

fn severity(level: Level) -> Severity {
    match level {
        Level::Info => Severity::Info,
        Level::Warn => Severity::Warn,
        Level::Error => Severity::Error,
    }
}

impl Email {
    async fn deliver(&self, body: &[u8], interface: Option<&str>) -> Result<()> {
        let mut request = Command::new("/usr/bin/curl");
        request.args([
            "--disable",
            "--silent",
            "--fail",
            "--max-time",
            "14",
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ]);
        if let Some(interface) = interface {
            request.args(["--interface", interface]);
        }
        let mut child = request
            .arg("https://api.smtp2go.com/v3/email/send")
            .env_remove(&self.api_key_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Start the SMTP2GO request")?;
        child
            .stdin
            .take()
            .context("Open the notification input")?
            .write_all(body)
            .await?;
        let output = child.wait_with_output().await?;
        ensure!(
            output.status.success(),
            "SMTP2GO request failed with {}",
            output.status
        );
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        ensure!(
            reply["data"]["succeeded"] == 1,
            "SMTP2GO did not accept the notification"
        );
        Ok(())
    }

    async fn send(&self, event: &Event, level: Level) -> Result<()> {
        if severity(level) < self.min_level {
            return Ok(());
        }
        let key = std::env::var(&self.api_key_env)
            .context("Read the SMTP2GO API key from the configured environment variable")?;
        ensure!(!key.is_empty(), "Set a nonempty SMTP2GO API key");
        let marker = if event.resolve { "RECOVERED: " } else { "" };
        let level = format!("{level:?}").to_uppercase();
        let subject = format!("{} {level}: {marker}{}", self.subject_prefix, event.message);
        let body = serde_json::to_vec(&json!({
            "api_key":key, "sender":self.from, "to":[self.alert_email],
            "subject":subject.trim(),"text_body":format!("VM {}\n{}\n{marker}{}",event.vmid,event.kind,event.message),
        }))?;
        match (self.deliver(&body, None).await, self.bind_iface.as_deref()) {
            (Err(error), Some(interface)) => {
                eprintln!("Default route failed. {error:#}. Retrying on {interface}.");
                self.deliver(&body, Some(interface)).await
            }
            (result, _) => result,
        }
    }
}

pub struct Notifications {
    email: Option<Email>,
    active: HashMap<(&'static str, String), Level>,
}

impl Notifications {
    pub fn new(email: Option<Email>) -> Result<Self> {
        if let Some(config) = &email {
            ensure!(
                !config.api_key_env.is_empty()
                    && !config.api_key_env.contains(['=', '\0'])
                    && !config.from.is_empty()
                    && !config.alert_email.is_empty(),
                "Configure the sender, recipient and API key environment variable"
            );
            ensure!(
                std::env::var(&config.api_key_env).is_ok_and(|s| !s.is_empty()),
                "Set the configured SMTP2GO API key environment variable"
            );
        }
        Ok(Self {
            email,
            active: HashMap::new(),
        })
    }

    fn transition(&mut self, event: &Event) -> Option<Level> {
        let key = (event.kind, event.vmid.clone());
        if event.resolve {
            let prior = self.active.remove(&key)?;
            return Some(if prior == Level::Info {
                Level::Warn
            } else {
                prior
            });
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = self.active.entry(key) {
            entry.insert(event.level);
            return Some(event.level);
        }
        None
    }
}
impl Observer for Notifications {
    fn event(&mut self, event: &Event) {
        eprintln!(
            "vmid={} {} {:?} {}",
            event.vmid, event.kind, event.level, event.message
        );
    }
    async fn notify(&mut self, event: &Event) -> Result<()> {
        if let Some(level) = self.transition(event)
            && let Some(email) = &self.email
        {
            email.send(event, level).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolve_only_raised_alerts_at_the_original_severity() -> Result<()> {
        let mut notifications = Notifications::new(None)?;
        let mut event = Event {
            kind: "validate",
            vmid: "162".into(),
            level: Level::Error,
            message: "Validation failed".into(),
            resolve: false,
        };
        assert_eq!(notifications.transition(&event), Some(Level::Error));
        assert_eq!(notifications.transition(&event), None);
        event.resolve = true;
        event.level = Level::Info;
        assert_eq!(notifications.transition(&event), Some(Level::Error));
        assert_eq!(notifications.transition(&event), None);
        Ok(())
    }
}
