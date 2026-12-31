use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use opnsense_upgrade::Event;
use opnsense_upgrade::Level;
use opnsense_upgrade::Observer;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const SMTP2GO: &str = "https://api.smtp2go.com/v3/email/send";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    api_key_env: String,
    from: String,
    alert_email: String,
    subject_prefix: String,
    bind_iface: Option<String>,
    min_level: Severity,
    #[cfg(test)]
    #[serde(skip)]
    local_sink: Option<String>,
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
    async fn deliver(&self, endpoint: &str, body: &[u8], interface: Option<&str>) -> Result<()> {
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
        #[cfg(test)]
        request.args(["--noproxy", "*"]);
        if let Some(interface) = interface {
            request.args(["--interface", interface]);
        }
        let mut child = request
            .arg(endpoint)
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

    fn destination(&self) -> Result<(&str, String)> {
        #[cfg(test)]
        if let Some(url) = self.local_sink.as_deref() {
            return Ok((url, "local-test-key".to_owned()));
        }
        let key = std::env::var(&self.api_key_env)
            .context("Read the SMTP2GO API key from the configured environment variable")?;
        ensure!(!key.is_empty(), "Set a nonempty SMTP2GO API key");
        Ok((SMTP2GO, key))
    }

    async fn send(&self, event: &Event, level: Level) -> Result<()> {
        let (endpoint, key) = self.destination()?;
        let body = self.message(event, level, &key)?;
        match (
            self.deliver(endpoint, &body, None).await,
            self.bind_iface.as_deref(),
        ) {
            (Err(error), Some(interface)) => {
                eprintln!("Default route failed. {error:#}. Retrying on {interface}.");
                self.deliver(endpoint, &body, Some(interface)).await
            }
            (result, _) => result,
        }
    }

    fn message(&self, event: &Event, level: Level, key: &str) -> Result<Vec<u8>> {
        let marker = if event.resolve { "RECOVERED: " } else { "" };
        let level = format!("{level:?}").to_uppercase();
        let subject = format!("{} {level}: {marker}{}", self.subject_prefix, event.message);
        Ok(serde_json::to_vec(&json!({
            "api_key":key, "sender":self.from, "to":[self.alert_email],
            "subject":subject.trim(),"text_body":format!("VM {}\n{}\n{marker}{}",event.vmid,event.kind,event.message),
        }))?)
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
            config
                .destination()
                .context("Set the configured SMTP2GO API key environment variable")?;
        }
        Ok(Self {
            email,
            active: HashMap::new(),
        })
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
        let Some(email) = &self.email else {
            return Ok(());
        };
        // A failed or canceled delivery must leave the transition available for retry.
        match self.active.entry((event.kind, event.vmid.clone())) {
            Entry::Vacant(entry) if !event.resolve && severity(event.level) >= email.min_level => {
                email.send(event, event.level).await?;
                entry.insert(event.level);
            }
            Entry::Occupied(entry) if event.resolve => {
                let level = match entry.get() {
                    Level::Info => Level::Warn,
                    prior => *prior,
                };
                email.send(event, level).await?;
                entry.remove();
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncReadExt;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    struct Sink {
        listener: TcpListener,
        notifications: Notifications,
    }

    impl Sink {
        async fn new(retry: bool) -> Result<Self> {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let email = Email {
                api_key_env: "OPNSENSECTL_NOTIFICATION_TEST_KEY".to_owned(),
                from: "alerts@example.invalid".to_owned(),
                alert_email: "sink@example.invalid".to_owned(),
                subject_prefix: "OPNsense".to_owned(),
                bind_iface: retry.then(|| "127.0.0.1".to_owned()),
                min_level: Severity::Warn,
                local_sink: Some(format!("http://{}", listener.local_addr()?)),
            };
            Ok(Self {
                listener,
                notifications: Notifications::new(Some(email))?,
            })
        }

        async fn notify(&mut self, event: &Event, replies: &[bool]) -> Result<Vec<Value>> {
            let delivery = self.notifications.notify(event);
            tokio::pin!(delivery);
            let mut messages = Vec::new();
            let result = timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        result = &mut delivery => break result,
                        connection = self.listener.accept() => {
                            let (stream, _) = connection?;
                            let accepted = replies.get(messages.len()).context("Unexpected notification")?;
                            messages.push(receive(stream, *accepted).await?);
                        }
                    }
                }
            }).await?;
            assert_eq!(messages.len(), replies.len());
            if replies.last() == Some(&false) {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("did not accept the notification")
                );
            } else {
                result?;
            }
            Ok(messages)
        }
    }

    async fn receive(socket: tokio::net::TcpStream, accepted: bool) -> Result<Value> {
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        let mut size = None;
        loop {
            line.clear();
            ensure!(
                stream.read_line(&mut line).await? > 0,
                "Truncated HTTP headers"
            );
            if line.trim().is_empty() {
                break;
            }
            if let Some((header, value)) = line.split_once(':')
                && header.eq_ignore_ascii_case("Content-Length")
            {
                size = Some(value.trim().parse()?);
            }
        }
        let mut body = vec![0; size.context("Missing HTTP content length")?];
        stream.read_exact(&mut body).await?;
        let reply = serde_json::to_vec(&json!({"data":{"succeeded":u8::from(accepted)}}))?;
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.len()
        );
        stream.get_mut().write_all(headers.as_bytes()).await?;
        stream.get_mut().write_all(&reply).await?;
        let mut message: Value = serde_json::from_slice(&body)?;
        ensure!(
            message["api_key"] == "local-test-key",
            "Unexpected fixture key"
        );
        message["api_key"].take();
        Ok(message)
    }

    fn alert() -> Event {
        Event {
            kind: "validate",
            vmid: "162".to_owned(),
            level: Level::Error,
            message: "Validation failed".to_owned(),
            resolve: false,
        }
    }

    #[tokio::test]
    async fn filter_before_raising_and_resolve_only_delivered_alerts() -> Result<()> {
        let mut sink = Sink::new(false).await?;
        let mut event = alert();
        event.level = Level::Info;
        sink.notify(&event, &[]).await?;
        event.resolve = true;
        sink.notify(&event, &[]).await?;

        event.resolve = false;
        event.level = Level::Warn;
        let sent = sink.notify(&event, &[true]).await?;
        assert_eq!(sent[0]["subject"], "OPNsense WARN: Validation failed");
        sink.notify(&event, &[]).await?;

        event.vmid = "163".into();
        let independent = sink.notify(&event, &[true]).await?;
        assert_eq!(
            independent[0]["text_body"],
            "VM 163\nvalidate\nValidation failed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_delivery_preserves_retry_and_original_recovery_severity() -> Result<()> {
        let mut sink = Sink::new(false).await?;
        let mut event = alert();
        let rejected = sink.notify(&event, &[false]).await?;
        let sent = sink.notify(&event, &[true]).await?;
        assert_eq!(sent, rejected);
        assert_eq!(sent[0]["sender"], "alerts@example.invalid");
        assert_eq!(sent[0]["to"], json!(["sink@example.invalid"]));
        assert_eq!(sent[0]["subject"], "OPNsense ERROR: Validation failed");
        assert_eq!(sent[0]["text_body"], "VM 162\nvalidate\nValidation failed");
        sink.notify(&event, &[]).await?;

        event.resolve = true;
        event.level = Level::Info;
        event.message = "Validation passed".into();
        let failed = sink.notify(&event, &[false]).await?;
        let recovered = sink.notify(&event, &[true]).await?;
        assert_eq!(recovered, failed);
        assert_eq!(
            recovered[0]["subject"],
            "OPNsense ERROR: RECOVERED: Validation passed"
        );
        assert_eq!(
            recovered[0]["text_body"],
            "VM 162\nvalidate\nRECOVERED: Validation passed"
        );
        sink.notify(&event, &[]).await?;
        sink.notify(&alert(), &[true]).await?;
        Ok(())
    }

    #[tokio::test]
    async fn retry_once_on_the_configured_interface() -> Result<()> {
        let mut sink = Sink::new(true).await?;
        let rejected = sink.notify(&alert(), &[false, false]).await?;
        let sent = sink.notify(&alert(), &[false, true]).await?;
        assert_eq!(sent[0], sent[1]);
        assert_eq!(rejected, sent);
        sink.notify(&alert(), &[]).await?;
        Ok(())
    }
}
