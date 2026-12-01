//! Receiving email. While the mail server is on, oxploy listens on port 25 and keeps what
//! arrives for any domain whose MX record points to the mail server's hostname, in
//! `mail.db`: see [`store`](super::store).
//!
//! Each message is kept as it arrived, under the two fields a server that takes a message
//! for good adds on top, as RFC 5321 asks: `Return-Path`, the sender of the envelope, and
//! `Received`, which server it came from and when, and whether over TLS. Its subject,
//! sender and text are read from it when shown.
//!
//! Once there is a certificate for the mail server's hostname, sending servers may
//! encrypt the conversation with `STARTTLS`: see [`certificate`](super::certificate).

use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mail_parser::MessageParser;
use toasty::Db;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use topcoat::context::{Cx, app_context};

use super::certificate::{CertificateStatus, Certificates};
use super::smtp::{self, Envelope, Recipient};
use super::store::{Email, MailStore};
use super::{MailServer, receives_for};
use crate::features::caddy::Caddy;
use crate::features::project::now;

/// The port other mail servers deliver to.
const DEFAULT_PORT: u16 = 25;

/// How many of the latest messages are listed.
pub const LISTED: usize = 20;

/// How many sending servers may talk to this one at once.
const MAX_SESSIONS: usize = 32;

/// How much of a message's text is shown.
const MAX_TEXT: usize = 20_000;

/// Whether oxploy listens for email.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listening {
    /// The mail server is off.
    Off,
    On,
    /// Only root may listen on a port under 1024, unless given the capability to.
    Denied,
    /// Another program listens on the port.
    Taken,
    Failed(String),
}

/// A message received, as the page shows it.
#[derive(Debug)]
pub struct Received {
    pub id: u64,
    /// When it arrived, in seconds since the Unix epoch.
    pub at: i64,
    /// The sending server's address.
    pub peer: String,
    /// The name the sending server greeted with.
    pub helo: String,
    /// The sender as the sending server named it, empty for a bounce.
    pub from: String,
    /// The recipients as the sending server named them.
    pub to: Vec<String>,
    /// The TLS it came over, as in `version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`, or
    /// `None` when it came unencrypted.
    pub tls: Option<String>,
    /// The Subject field.
    pub subject: Option<String>,
    /// The From field, as `Name <address>`.
    pub sender: Option<String>,
    /// The message's text: its plain text part, or its HTML turned into text.
    pub text: String,
    /// The message as it was kept.
    pub message: Vec<u8>,
}

/// The part of the mail server that receives email, shared by every request.
#[derive(Clone)]
pub struct Receiver {
    shared: Arc<Shared>,
}

struct Shared {
    port: u16,
    store: MailStore,
    /// The certificate STARTTLS presents. `None` in tests, which have no Caddy.
    certificates: Option<Certificates>,
    listening: Mutex<Listening>,
    /// The task that accepts connections, while it listens.
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Receiver {
    /// Listens for email when the mail server is on, as `db` says, with a certificate
    /// from Let's Encrypt, whose checks `caddy` answers. The port is `OXPLOY_SMTP_PORT`,
    /// or 25.
    pub async fn start(db: &Db, caddy: Caddy) -> Receiver {
        let port = std::env::var("OXPLOY_SMTP_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        let receiver = Receiver::on_port(
            port,
            MailStore::in_data_dir(),
            Some(Certificates::start(caddy)),
        );
        if let Ok(Some(server)) = MailServer::get_in(db).await {
            receiver.listen(&server.host).await;
        }
        receiver
    }

    /// A receiver that listens on `port` once told to, and keeps messages in `store`.
    fn on_port(port: u16, store: MailStore, certificates: Option<Certificates>) -> Receiver {
        Receiver {
            shared: Arc::new(Shared {
                port,
                store,
                certificates,
                listening: Mutex::new(Listening::Off),
                task: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Returns the receiver as registered on the router.
    pub fn get(cx: &Cx) -> &Receiver {
        app_context::<Receiver>(cx)
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }

    pub fn listening(&self) -> Listening {
        lock(&self.shared.listening).clone()
    }

    /// The certificate STARTTLS presents for `host`.
    pub fn certificate(&self, host: &str) -> CertificateStatus {
        self.shared
            .certificates
            .as_ref()
            .map(|certificates| certificates.status(host))
            .unwrap_or_default()
    }

    /// The latest messages received, the newest first, or why they cannot be read.
    pub async fn received(&self) -> Result<Vec<Received>, String> {
        let emails = self.shared.store.latest(LISTED).await?;
        Ok(emails
            .into_iter()
            .map(|(id, email)| read(id, email))
            .collect())
    }

    /// Listens for email for the mail server at `host`, in place of any earlier listener,
    /// and holds a certificate for it.
    pub async fn listen(&self, host: &str) {
        if let Some(certificates) = &self.shared.certificates {
            certificates.hold_for(Some(host));
        }
        let mut task = self.shared.task.lock().await;
        stop(&mut task).await;
        let listening = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, self.shared.port)).await {
            Ok(listener) => {
                *task = Some(tokio::spawn(accept(
                    listener,
                    host.to_owned(),
                    self.shared.clone(),
                )));
                Listening::On
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Listening::Denied,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => Listening::Taken,
            Err(error) => Listening::Failed(error.to_string()),
        };
        *lock(&self.shared.listening) = listening;
    }

    /// Stops listening. Conversations under way finish.
    pub async fn stop(&self) {
        stop(&mut *self.shared.task.lock().await).await;
        *lock(&self.shared.listening) = Listening::Off;
        if let Some(certificates) = &self.shared.certificates {
            certificates.hold_for(None);
        }
    }
}

/// Stops the task that accepts connections, and waits until it let go of the port.
async fn stop(task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = task.take() {
        task.abort();
        let _ = task.await;
    }
}

/// Accepts sending servers, each in a conversation of its own.
async fn accept(listener: TcpListener, host: String, shared: Arc<Shared>) {
    let sessions = Arc::new(Semaphore::new(MAX_SESSIONS));
    let host: Arc<str> = host.into();
    loop {
        let Ok((mut stream, peer)) = listener.accept().await else {
            // Out of file descriptors, say: waiting beats trying again at once.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(permit) = sessions.clone().try_acquire_owned() else {
            tokio::spawn(async move {
                let _ = stream.write_all(b"421 Too busy, try again later\r\n").await;
            });
            continue;
        };
        let session = Session {
            host: host.clone(),
            shared: shared.clone(),
        };
        tokio::spawn(async move {
            let _ = smtp::converse(stream, peer.ip(), &session).await;
            drop(permit);
        });
    }
}

/// What a conversation needs of the receiver.
struct Session {
    host: Arc<str>,
    shared: Arc<Shared>,
}

impl smtp::Server for Session {
    fn host(&self) -> &str {
        &self.host
    }

    fn tls(&self) -> Option<TlsAcceptor> {
        self.shared.certificates.as_ref()?.acceptor(&self.host)
    }

    async fn recipient(&self, domain: &str) -> Recipient {
        receives_for(domain, &self.host).await
    }

    async fn keep(&self, envelope: Envelope) -> bool {
        let received_at = now();
        let mut message = trace(&envelope, &self.host, received_at).into_bytes();
        message.extend_from_slice(&envelope.data);
        let email = Email {
            received_at,
            peer: envelope.peer.to_string(),
            helo: envelope.helo,
            mail_from: envelope.from,
            rcpt_to: envelope.to,
            message,
        };
        match self.shared.store.keep(email).await {
            Ok(_) => true,
            Err(error) => {
                eprintln!("oxploy: could not keep an email: {error}");
                false
            }
        }
    }
}

/// The `Return-Path` and `Received` fields this server puts on top of a message it
/// received at `host`, at `received_at` seconds since the Unix epoch. `ESMTPS` says it
/// came over TLS, as RFC 3848 names it, followed by the TLS used.
fn trace(envelope: &Envelope, host: &str, received_at: i64) -> String {
    let protocol = match (&envelope.tls, envelope.extended) {
        (Some(tls), _) => format!("ESMTPS ({tls})"),
        (None, true) => "ESMTP".to_owned(),
        (None, false) => "SMTP".to_owned(),
    };
    let date = Timestamp::from_second(received_at)
        .map(|moment| moment.to_zoned(TimeZone::UTC))
        .ok()
        .and_then(|moment| jiff::fmt::rfc2822::to_string(&moment).ok())
        .unwrap_or_default();
    format!(
        "Return-Path: <{}>\r\nReceived: from {} ([{}])\r\n\tby {host} with {protocol};\r\n\t{date}\r\n",
        envelope.from, envelope.helo, envelope.peer
    )
}

/// Reads what the page shows of a message.
fn read(id: u64, email: Email) -> Received {
    let message = MessageParser::default().parse(&email.message);
    let subject = message
        .as_ref()
        .and_then(|message| message.subject())
        .map(str::to_owned);
    let sender = message
        .as_ref()
        .and_then(|message| message.from())
        .and_then(|from| from.first())
        .map(|mailbox| match (mailbox.name(), mailbox.address()) {
            (Some(name), Some(address)) => format!("{name} <{address}>"),
            (name, address) => name.or(address).unwrap_or_default().to_owned(),
        })
        .filter(|sender| !sender.is_empty());
    let text = message
        .as_ref()
        .and_then(|message| message.body_text(0))
        .map(|text| text.chars().take(MAX_TEXT).collect())
        .unwrap_or_default();
    Received {
        id,
        at: email.received_at,
        tls: tls_of(&email.message),
        peer: email.peer,
        helo: email.helo,
        from: email.mail_from,
        to: email.rcpt_to,
        subject,
        sender,
        text,
        message: email.message,
    }
}

/// The TLS a message came over, as the `Received` field this server put on top of it
/// says. Its last ` with ` is this server's: the name the sender greeted with comes
/// before, and could hold one too.
fn tls_of(message: &[u8]) -> Option<String> {
    let top = String::from_utf8_lossy(&message[..message.len().min(4096)]);
    let (trace, _) = top.split_once(";\r\n")?;
    let (_, protocol) = trace.rsplit_once(" with ")?;
    Some(
        protocol
            .strip_prefix("ESMTPS (")?
            .strip_suffix(')')?
            .to_owned(),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpStream;

    use super::*;
    use crate::features::mail_server::store::TestStore;

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn email_sent_over_the_network_is_kept() {
        let test = TestStore::new();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let receiver = Receiver::on_port(port, test.store.clone(), None);
        // gmail.com's MX records point to this name, so this server takes email for it.
        receiver.listen("gmail-smtp-in.l.google.com").await;
        assert_eq!(receiver.listening(), Listening::On);

        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut replies = Vec::new();
        replies.push(lines.next_line().await.unwrap().unwrap());
        for command in [
            "HELO sender.example",
            "MAIL FROM:<ana@sender.example>",
            "RCPT TO:<someone@gmail.com>",
            "RCPT TO:<someone@example.com>",
            "DATA",
            "Subject: Hello\r\n\r\nA message.\r\n.",
            "QUIT",
        ] {
            write
                .write_all(format!("{command}\r\n").as_bytes())
                .await
                .unwrap();
            replies.push(lines.next_line().await.unwrap().unwrap());
        }
        let codes: Vec<&str> = replies.iter().map(|reply| &reply[..3]).collect();
        assert_eq!(
            codes,
            ["220", "250", "250", "250", "550", "354", "250", "221"]
        );

        receiver.stop().await;
        assert_eq!(receiver.listening(), Listening::Off);
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

        // A receiver started again, as after a restart, finds it in the database.
        let received = Receiver::on_port(port, test.store.clone(), None)
            .received()
            .await
            .unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].from, "ana@sender.example");
        assert_eq!(received[0].to, ["someone@gmail.com"]);
        assert_eq!(received[0].peer, "127.0.0.1");
        assert_eq!(received[0].subject.as_deref(), Some("Hello"));
        let kept = String::from_utf8_lossy(&received[0].message);
        assert!(kept.starts_with(
            "Return-Path: <ana@sender.example>\r\nReceived: from sender.example ([127.0.0.1])\r\n\tby gmail-smtp-in.l.google.com with SMTP;\r\n\t"
        ));
        assert!(kept.ends_with("\r\nSubject: Hello\r\n\r\nA message.\r\n"));
    }

    #[test]
    fn the_trace_fields_say_where_a_message_came_from() {
        let mut envelope = Envelope {
            peer: "209.85.220.41".parse().unwrap(),
            helo: "mail-sor-f41.google.com".to_owned(),
            extended: true,
            tls: None,
            from: "ana@gmail.com".to_owned(),
            to: vec!["oi@test.example.com".to_owned()],
            data: Vec::new(),
        };
        assert_eq!(
            trace(&envelope, "mail.example.com", 1_764_597_731),
            concat!(
                "Return-Path: <ana@gmail.com>\r\n",
                "Received: from mail-sor-f41.google.com ([209.85.220.41])\r\n",
                "\tby mail.example.com with ESMTP;\r\n",
                "\tMon, 1 Dec 2025 14:02:11 +0000\r\n",
            )
        );

        assert_eq!(
            tls_of(trace(&envelope, "mail.example.com", 0).as_bytes()),
            None
        );

        envelope.tls = Some("version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384".to_owned());
        assert!(trace(&envelope, "mail.example.com", 1_764_597_731).contains(
            "\tby mail.example.com with ESMTPS (version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384);\r\n"
        ));
        assert_eq!(
            tls_of(trace(&envelope, "mail.example.com", 0).as_bytes()).as_deref(),
            Some("version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384")
        );

        // A sender cannot pass for encrypted through the name it greets with.
        envelope.tls = None;
        envelope.helo = "x with ESMTPS (version=TLSv1.3 cipher=FAKE)".to_owned();
        assert_eq!(
            tls_of(trace(&envelope, "mail.example.com", 0).as_bytes()),
            None
        );
    }

    #[test]
    fn a_message_is_read_for_the_page() {
        let received = read(
            1,
            Email {
                received_at: 0,
                peer: "192.0.2.1".to_owned(),
                helo: "mail-sor-f41.google.com".to_owned(),
                mail_from: "ana@example.com".to_owned(),
                rcpt_to: vec!["oi@test.example.com".to_owned()],
                message: concat!(
                    "Return-Path: <ana@example.com>\r\n",
                    "From: =?UTF-8?Q?Ana_Concei=C3=A7=C3=A3o?= <ana@example.com>\r\n",
                    "Subject: =?UTF-8?B?T2zDoQ==?=\r\n",
                    "Content-Type: text/plain; charset=utf-8\r\n",
                    "\r\n",
                    "Tudo bem?\r\n",
                )
                .as_bytes()
                .to_vec(),
            },
        );
        assert_eq!(received.subject.as_deref(), Some("Olá"));
        assert_eq!(
            received.sender.as_deref(),
            Some("Ana Conceição <ana@example.com>")
        );
        assert_eq!(received.text.trim_end(), "Tudo bem?");
    }
}
