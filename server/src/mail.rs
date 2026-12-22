//! Email through the operator's SMTP server. Email is optional: without it,
//! invitation and password reset links are shown to the administrator to pass
//! on instead.
use std::time::Duration;

use anyhow::{Context, anyhow};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, MessageBuilder, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
        extension::ClientId,
    },
};
use uuid::Uuid;

use crate::{http::AppState, secrets::InstanceKey, settings::Settings};

const SEND_TIMEOUT: Duration = Duration::from_secs(20);

/// The encryption context of the stored SMTP password.
pub const SMTP_PASSWORD_CONTEXT: &str = "smtp:password";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// Plain connection upgraded with STARTTLS, which must succeed.
    StartTls,
    /// TLS from the first byte (usually port 465).
    Tls,
    /// No encryption, for a relay on the same host or network.
    None,
}

impl Security {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "starttls" => Some(Self::StartTls),
            "tls" => Some(Self::Tls),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StartTls => "starttls",
            Self::Tls => "tls",
            Self::None => "none",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::StartTls => 587,
            Self::Tls => 465,
            Self::None => 25,
        }
    }
}

/// A ready-to-use SMTP configuration. Its messages share its connections:
/// one stays open for the next message while the `Smtp` lives, and closes
/// when it is dropped.
#[derive(Debug, Clone)]
pub struct Smtp {
    host: String,
    port: u16,
    from: Mailbox,
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl Smtp {
    /// The configured server, or `None` when email is off. The server
    /// introduces itself to it as `hello_name`.
    pub fn from_settings(
        settings: &Settings,
        key: &InstanceKey,
        hello_name: &str,
    ) -> anyhow::Result<Option<Self>> {
        let (Some(host), Some(from)) = (&settings.smtp_host, &settings.smtp_from) else {
            return Ok(None);
        };
        let security = Security::parse(&settings.smtp_security)
            .with_context(|| format!("unknown SMTP security {:?}", settings.smtp_security))?;
        let port = match settings.smtp_port {
            Some(port) => u16::try_from(port).context("the SMTP port is out of range")?,
            None => security.default_port(),
        };
        let credentials = match (&settings.smtp_username, &settings.smtp_password_encrypted) {
            (Some(username), Some(sealed)) => {
                let password = key
                    .decrypt(SMTP_PASSWORD_CONTEXT, sealed)
                    .context("could not decrypt the SMTP password")?;
                Some((
                    username.clone(),
                    String::from_utf8(password).context("the SMTP password is not UTF-8")?,
                ))
            }
            (Some(username), None) => Some((username.clone(), String::new())),
            _ => None,
        };
        let tls = match security {
            Security::StartTls => Tls::Required(TlsParameters::new(host.clone())?),
            Security::Tls => Tls::Wrapper(TlsParameters::new(host.clone())?),
            Security::None => Tls::None,
        };
        let mut transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
            .port(port)
            .tls(tls)
            .timeout(Some(SEND_TIMEOUT))
            .hello_name(ClientId::Domain(hello_name.to_owned()));
        if let Some((username, password)) = credentials {
            transport = transport.credentials(Credentials::new(username, password));
        }
        Ok(Some(Self {
            host: host.clone(),
            port,
            from: from.parse().context("the SMTP sender address is invalid")?,
            transport: transport.build(),
        }))
    }

    /// Sends a plain-text message.
    pub async fn send(&self, to: &str, subject: &str, body: String) -> anyhow::Result<()> {
        let message = self
            .message(to, subject)?
            .header(ContentType::TEXT_PLAIN)
            .body(body)
            .context("could not build the message")?;
        self.transmit(message).await
    }

    /// Sends `email`: its text, with its HTML as the alternative and its
    /// attachment, when it has them.
    pub async fn send_email(&self, to: &str, email: &Email) -> anyhow::Result<()> {
        let text = SinglePart::builder()
            .header(ContentType::TEXT_PLAIN)
            .body(email.text.clone());
        let body = match &email.html {
            Some(html) => MultiPart::alternative().singlepart(text).singlepart(
                SinglePart::builder()
                    .header(ContentType::TEXT_HTML)
                    .body(html.clone()),
            ),
            None => MultiPart::mixed().singlepart(text),
        };
        let body = match &email.attachment {
            Some(attachment) => MultiPart::mixed().multipart(body).singlepart(
                lettre::message::Attachment::new(attachment.filename.clone()).body(
                    attachment.body.clone(),
                    ContentType::parse(&attachment.content_type)
                        .context("invalid attachment type")?,
                ),
            ),
            None => body,
        };
        let message = self
            .message(to, &email.subject)?
            .multipart(body)
            .context("could not build the message")?;
        self.transmit(message).await
    }

    /// The headers every message has. Mail servers such as Gmail refuse a
    /// message without a Message-ID.
    fn message(&self, to: &str, subject: &str) -> anyhow::Result<MessageBuilder> {
        let id = format!("<{}@{}>", Uuid::new_v4(), self.from.email.domain());
        Ok(Message::builder()
            .message_id(Some(id))
            .from(self.from.clone())
            .to(to
                .parse()
                .with_context(|| format!("{to} is not a valid recipient"))?)
            .subject(subject))
    }

    async fn transmit(&self, message: Message) -> anyhow::Result<()> {
        // The error's own text already includes its source, so the source
        // isn't kept: it would be shown twice.
        self.transport.send(message).await.map_err(|error| {
            anyhow!(
                "the SMTP server {}:{} refused or failed: {error}",
                self.host,
                self.port
            )
        })?;
        Ok(())
    }
}

/// A message with text, and optionally HTML and one attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
    pub attachment: Option<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// How a one-time link reached its recipient.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Delivery {
    /// Whether the link was emailed.
    pub emailed: bool,
    /// The link, when it wasn't emailed and the administrator must pass it on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Why email failed, when it was configured but didn't work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_error: Option<String>,
}

/// Emails `link` if SMTP is configured; otherwise (or if sending fails)
/// returns it for the administrator to pass on.
pub async fn deliver_link(
    state: &AppState,
    settings: &Settings,
    to: &str,
    subject: &str,
    body: String,
    link: String,
) -> Delivery {
    let failure = match Smtp::from_settings(settings, &state.instance_key, &hello_name(state)) {
        Ok(None) => None,
        Ok(Some(smtp)) => match smtp.send(to, subject, body).await {
            Ok(()) => {
                return Delivery {
                    emailed: true,
                    link: None,
                    email_error: None,
                };
            }
            Err(error) => Some(error),
        },
        Err(error) => Some(error),
    };
    if let Some(error) = &failure {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not send email; showing the link instead"
        );
    }
    Delivery {
        emailed: false,
        link: Some(link),
        email_error: failure
            .map(|_| "the email could not be sent; check the email settings".to_owned()),
    }
}

/// The name the server introduces itself with to the SMTP server.
pub fn hello_name(state: &AppState) -> String {
    state
        .config
        .public_url
        .host_str()
        .unwrap_or("localhost")
        .to_owned()
}

pub fn invitation_message(instance_name: &str, inviter: &str, link: &str) -> (String, String) {
    (
        format!("You're invited to {instance_name}"),
        format!(
            "{inviter} invited you to {instance_name}, the MeshRMM server for your organization.\n\n\
             Accept the invitation and choose a password here:\n{link}\n\n\
             The link works once and expires in 7 days. If you weren't expecting it, ignore this email.\n"
        ),
    )
}

pub fn password_reset_message(instance_name: &str, link: &str, hours: i64) -> (String, String) {
    (
        format!("Reset your {instance_name} password"),
        format!(
            "Someone asked to reset the password for your {instance_name} account.\n\n\
             Choose a new password here:\n{link}\n\n\
             The link works once and expires in {hours} hour{plural}. If you didn't ask, ignore this email; \
             your password hasn't changed.\n",
            plural = if hours == 1 { "" } else { "s" }
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_names_round_trip_with_default_ports() {
        for security in [Security::StartTls, Security::Tls, Security::None] {
            assert_eq!(Security::parse(security.as_str()), Some(security));
        }
        assert_eq!(Security::parse("ssl"), None);
        assert_eq!(Security::StartTls.default_port(), 587);
        assert_eq!(Security::Tls.default_port(), 465);
    }

    #[tokio::test]
    async fn a_refusal_quotes_the_server_once() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"554 go away\r\n").await.unwrap();
        });
        let smtp = Smtp {
            host: "127.0.0.1".to_owned(),
            port,
            from: "rmm@example.com".parse().unwrap(),
            transport: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
                .port(port)
                .build(),
        };
        let error = smtp
            .send("ada@example.com", "Hello", "Hi".to_owned())
            .await
            .unwrap_err();
        let shown = format!("{error:#}");
        assert_eq!(shown.matches("go away").count(), 1, "{shown}");
        assert!(shown.contains("554"), "{shown}");
    }

    #[test]
    fn messages_include_the_link() {
        let (subject, body) =
            invitation_message("Acme IT", "ada@example.com", "https://x/invite#t");
        assert_eq!(subject, "You're invited to Acme IT");
        assert!(body.contains("https://x/invite#t"));
        let (_, body) = password_reset_message("Acme IT", "https://x/reset#t", 1);
        assert!(body.contains("expires in 1 hour."), "{body}");
    }
}
