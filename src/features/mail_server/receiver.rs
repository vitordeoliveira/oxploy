//! Receiving email. While the mail server is on, oxploy listens on port 25 and keeps what
//! arrives for the mailboxes of the organizations' domains, and for the server's own
//! postmaster and abuse, in `mail.db`: see
//! [`email`](crate::features::email) and [`store`](super::store). Any other address is
//! refused before the message is sent.
//!
//! Each message is kept as it arrived, under the two fields a server that takes a message
//! for good adds on top, as RFC 5321 asks: `Return-Path`, the sender of the envelope, and
//! `Received`, which server it came from and when, and whether over TLS. Its subject,
//! sender and text are read from it when shown.
//!
//! Once there is a certificate for the mail server's hostname, sending servers may
//! encrypt the conversation with `STARTTLS`: see [`certificate`](super::certificate).
//!
//! Before keeping a message, oxploy checks who sent it, with SPF, DKIM and DMARC, and
//! writes what it found between those two fields: see
//! [`authentication`](super::authentication). One that fails DMARC is refused, or kept
//! as spam, when the domain of its `From` field asks so.
//!
//! A message to a return path, `bounce+<token>@<domain>`, is about a message this server
//! sent: a notice that it was not delivered marks it failed and tells the inbox it came
//! from, and anything else, such as an automatic reply, goes to that inbox. See
//! [`bounce`](super::bounce).
//!
//! Once whoever runs the server picks a blocklist, each sending server's address is
//! looked up in it as it connects: one it lists is refused there, or its messages kept as
//! spam, as the server is set. See [`blocklist`](super::blocklist).
//!
//! Once a message is kept, the members of each inbox it went to get a copy at their own
//! address, and a member's reply to a copy, at `reply+<token>@<domain>`, is sent on to
//! whoever wrote, as the inbox. See [`forward`](super::forward).
//!
//! A DMARC report among what arrives is read, and what it says kept for the domain it is
//! about. See [`dmarc`](super::dmarc).

use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use hickory_resolver::TokioResolver;
use mail_auth::MessageAuthenticator;
use mail_parser::MessageParser;
use toasty::Db;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use topcoat::context::{Cx, app_context};

use super::MailServer;
use super::authentication::{self, Authentication, Disposition};
use super::blocklist::{self, Answer};
use super::bounce;
use super::certificate::{CertificateStatus, Certificates};
use super::dmarc;
use super::forward;
use super::sender::Sender;
use super::smtp::{self, Envelope, Kept, Recipient, Screening};
use super::store::{Email, MailStore};
pub use super::store::Folder;
use crate::features::caddy::Caddy;
use crate::features::email::{self, Delivery};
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
    /// What the checks of who sent it found. `None` for a message received before
    /// oxploy checked.
    pub authentication: Option<Authentication>,
    /// The Subject field.
    pub subject: Option<String>,
    /// The From field, as `Name <address>`.
    pub sender: Option<String>,
    /// The message's text: its plain text part, or its HTML turned into text.
    pub text: String,
    /// The message as it was kept.
    pub message: Vec<u8>,
    /// Why it is spam, such as who marked it so, or `None` while it is not.
    pub spam: Option<String>,
    /// Whether it carries files.
    pub has_files: bool,
}

/// A page of an inbox's folder: its messages, the newest first, and how many it holds in
/// all.
#[derive(Debug)]
pub struct Page {
    pub messages: Vec<Received>,
    pub total: usize,
}

/// The part of the mail server that receives email, shared by every request.
#[derive(Clone)]
pub struct Receiver {
    shared: Arc<Shared>,
}

struct Shared {
    port: u16,
    store: MailStore,
    /// Where the mailboxes are, to tell which addresses receive email.
    db: Db,
    /// The certificate STARTTLS presents. `None` in tests, which have no Caddy.
    certificates: Option<Certificates>,
    /// Checks who sent each message. `None` when this server's DNS resolver cannot be
    /// set up, and in tests, which keep off the network.
    authenticator: Option<MessageAuthenticator>,
    /// Asks the blocklist, once one is picked. `None` when this server's DNS resolver
    /// cannot be set up.
    resolver: Option<TokioResolver>,
    /// Sends the copies for the members of each inbox, and their replies.
    sender: Sender,
    listening: Mutex<Listening>,
    /// The task that accepts connections, while it listens.
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Receiver {
    /// Listens for email when the mail server is on, as `db` says, with a certificate
    /// from Let's Encrypt, whose checks `caddy` answers, and has `sender` send the copies
    /// for members. The port is `OXPLOY_SMTP_PORT`, or 25.
    pub async fn start(db: &Db, caddy: Caddy, sender: Sender) -> Receiver {
        let port = std::env::var("OXPLOY_SMTP_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        let authenticator = match super::authenticator() {
            Ok(authenticator) => Some(authenticator),
            Err(error) => {
                eprintln!("oxploy: cannot check who sends email: {error}");
                None
            }
        };
        let receiver = Receiver::new(
            port,
            MailStore::in_data_dir(),
            db.clone(),
            Some(Certificates::start(caddy)),
            authenticator,
            sender,
        );
        if let Ok(Some(server)) = MailServer::get_in(db).await {
            receiver.listen(&server.host).await;
        }
        // The DMARC reports that came while oxploy was off, or before it read them.
        tokio::spawn(dmarc::catch_up(receiver.shared.store.clone(), db.clone()));
        receiver
    }

    /// A receiver that listens on `port` once told to, for the mailboxes in `db`, keeps
    /// messages in `store`, and has `sender` send the copies for members.
    pub(super) fn new(
        port: u16,
        store: MailStore,
        db: Db,
        certificates: Option<Certificates>,
        authenticator: Option<MessageAuthenticator>,
        sender: Sender,
    ) -> Receiver {
        Receiver {
            shared: Arc::new(Shared {
                port,
                store,
                db,
                certificates,
                authenticator,
                resolver: super::resolver().ok(),
                sender,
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

    /// The latest messages received for an address at one of `domains`, the newest
    /// first, or why they cannot be read.
    pub async fn received_for(&self, domains: Vec<String>) -> Result<Vec<Received>, String> {
        let emails = self.shared.store.latest_to(domains, LISTED).await?;
        Ok(emails
            .into_iter()
            .map(|(id, email)| read(id, email))
            .collect())
    }

    /// The latest messages in `folder` of the inbox at `address`, the newest first, for
    /// tests.
    #[cfg(test)]
    pub async fn received_at(&self, address: &str, folder: Folder) -> Result<Vec<Received>, String> {
        Ok(self.page_at(address, folder, 0, 50).await?.messages)
    }

    /// The messages of page `page` of `folder` of the inbox at `address`, `per_page` a
    /// page, the first page 0, or why they cannot be read.
    pub async fn page_at(&self, address: &str, folder: Folder, page: usize, per_page: usize) -> Result<Page, String> {
        let ids = self.shared.store.inbox_ids(vec![address.to_owned()], folder).await?.remove(0);
        let total = ids.len();
        let shown: Vec<u64> = ids.into_iter().skip(page * per_page).take(per_page).collect();
        let emails = self.shared.store.emails(shown).await?;
        Ok(Page {
            messages: emails.into_iter().map(|(id, email)| read(id, email)).collect(),
            total,
        })
    }

    /// How many messages of each inbox of `addresses` the person of `user_id` has not
    /// read: in its inbox, and in its spam. Or why they cannot be counted.
    pub async fn unread(&self, addresses: Vec<String>, user_id: u64) -> Result<Vec<(usize, usize)>, String> {
        let read = self.shared.store.read_by(user_id).await?;
        let inbox = self.shared.store.inbox_ids(addresses.clone(), Folder::Inbox).await?;
        let spam = self.shared.store.inbox_ids(addresses, Folder::Spam).await?;
        let count = |ids: &Vec<u64>| ids.iter().filter(|id| !read.contains(id)).count();
        Ok(inbox.iter().zip(&spam).map(|(inbox, spam)| (count(inbox), count(spam))).collect())
    }

    /// The DMARC reports about `domain` whose time ends at `since` or after, the newest
    /// first, or why they cannot be read.
    pub async fn dmarc_reports(&self, domain: &str, since: i64) -> Result<Vec<dmarc::Report>, String> {
        self.shared.store.reports_about(domain.to_ascii_lowercase(), since).await
    }

    /// The IDs of the messages the person of `user_id` read, or why they cannot be read.
    pub async fn read_by(&self, user_id: u64) -> Result<std::collections::HashSet<u64>, String> {
        self.shared.store.read_by(user_id).await
    }

    /// Marks the message of `id` read, or unread, for the person of `user_id`, if it went
    /// to the inbox at `address`. Returns whether it did, or why it cannot.
    pub async fn set_read(&self, address: &str, id: u64, user_id: u64, read: bool) -> Result<bool, String> {
        if self.shared.store.one_for(address.to_owned(), id).await?.is_none() {
            return Ok(false);
        }
        if read {
            self.shared.store.mark_read(id, user_id, now()).await?;
        } else {
            self.shared.store.mark_unread(id, user_id).await?;
        }
        Ok(true)
    }

    /// Who read the message of `id` in the panel, by user ID, with when, the first first,
    /// or why it cannot be read.
    pub async fn readers(&self, id: u64) -> Result<Vec<(u64, i64)>, String> {
        self.shared.store.readers(id).await
    }

    /// The message of `id`, if it went to the inbox at `address`, or why it cannot be
    /// read.
    pub async fn received_in(&self, address: &str, id: u64) -> Result<Option<Received>, String> {
        let email = self.shared.store.one_for(address.to_owned(), id).await?;
        Ok(email.map(|email| read(id, email)))
    }

    /// Marks the message of `id` as spam, saying why, or as not spam with `None`, if it
    /// went to the inbox at `address`. Returns whether it did, or why it cannot.
    pub async fn set_spam(&self, address: &str, id: u64, spam: Option<String>) -> Result<bool, String> {
        self.shared.store.set_spam(address.to_owned(), id, spam).await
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

    async fn screen(&self, peer: IpAddr) -> Screening {
        let Ok(Some(server)) = MailServer::get_in(&self.shared.db).await else {
            return Screening::Clear;
        };
        let (Some(zone), Some(resolver)) = (&server.blocklist, &self.shared.resolver) else {
            return Screening::Clear;
        };
        let Answer::Listed(codes) = blocklist::look_up(resolver, zone, peer).await else {
            return Screening::Clear;
        };
        if server.refuses_listed() {
            eprintln!("oxploy: refused a sending server at {peer}: {}", blocklist::why(zone, &codes));
            Screening::Refused(blocklist::refusal(zone, peer, &codes))
        } else {
            Screening::Listed(blocklist::why(zone, &codes))
        }
    }

    fn tls(&self) -> Option<TlsAcceptor> {
        self.shared.certificates.as_ref()?.acceptor(&self.host)
    }

    async fn recipient(&self, address: &str) -> Recipient {
        // A return path is taken only for a message this server sent from its domain, the
        // address members reply at only for a copy sent to one, and neither by a catch-all.
        if address.rsplit_once('@').is_some_and(|(local, _)| bounce::is_reserved(local)) {
            let (token, of_copy) = match (bounce::token_of(address), forward::reply_token_of(address)) {
                (Some(token), _) => (token, false),
                (None, Some(token)) => (token, true),
                (None, None) => return Recipient::NoSuchAddress,
            };
            return match self.shared.store.by_token(token).await {
                Ok(Some((_, sent)))
                    if same_domain(address, &sent.mail_from) && (!of_copy || sent.copy_of.is_some()) =>
                {
                    Recipient::Here
                }
                Ok(_) => Recipient::NoSuchAddress,
                Err(error) => {
                    eprintln!("oxploy: could not look up the return path {address}: {error}");
                    Recipient::Unknown
                }
            };
        }
        match email::delivery(&self.shared.db, &self.host, address).await {
            Ok(Delivery::Mailbox(_) | Delivery::Server(_) | Delivery::CatchAll(_)) => Recipient::Here,
            Ok(Delivery::NoSuchMailbox) => Recipient::NoSuchAddress,
            Ok(Delivery::OtherDomain) => Recipient::NotHere,
            Err(error) => {
                eprintln!("oxploy: could not look up the mailbox of {address}: {error}");
                Recipient::Unknown
            }
        }
    }

    async fn keep(&self, envelope: Envelope) -> Kept {
        let authentication = match &self.shared.authenticator {
            Some(authenticator) => {
                Some(authentication::check(authenticator, &envelope, &self.host).await)
            }
            None => None,
        };
        self.keep_checked(envelope, authentication).await
    }
}

impl Session {
    /// Keeps the message of `envelope`, of whose sender the checks found
    /// `authentication`, unless its domain asks to reject it, or it is a reply to a copy
    /// that its member did not send.
    async fn keep_checked(&self, envelope: Envelope, authentication: Option<Authentication>) -> Kept {
        let disposition = authentication
            .as_ref()
            .map_or(Disposition::Deliver, Authentication::disposition);
        let domain = authentication
            .as_ref()
            .map(|authentication| authentication.dmarc.domain.clone())
            .unwrap_or_default();
        if disposition == Disposition::Reject {
            eprintln!(
                "oxploy: refused an email from {} ([{}]): it fails DMARC, and {domain} asks to reject what fails",
                envelope.helo, envelope.peer
            );
            return Kept::Refused(format!("The message fails DMARC, and {domain} asks to reject what fails"));
        }
        let quarantined = (disposition == Disposition::Quarantine)
            .then(|| format!("It failed DMARC, and {domain} asks to quarantine what fails"));
        let spam = match (quarantined, envelope.listed.clone()) {
            (Some(quarantined), Some(listed)) => Some(format!("{listed}. {quarantined}")),
            (quarantined, listed) => quarantined.or(listed),
        };
        let received_at = now();
        let mut message =
            trace(&envelope, &self.host, received_at, authentication.as_ref()).into_bytes();
        message.extend_from_slice(&envelope.data);
        // The inbox of each recipient, as when it was taken, each once, the messages this
        // server sent whose return path it went to, and the copies it replies to.
        let mut delivered_to: Vec<String> = Vec::new();
        let mut returned = Vec::new();
        let mut replied = Vec::new();
        for address in &envelope.to {
            if let Some(token) = bounce::token_of(address) {
                if let Ok(Some(found)) = self.shared.store.by_token(token).await
                    && !returned.iter().any(|(id, _)| *id == found.0)
                {
                    returned.push(found);
                }
                continue;
            }
            if let Some(token) = forward::reply_token_of(address) {
                match self.shared.store.by_token(token).await {
                    Ok(Some(found)) if found.1.copy_of.is_some() && !replied.iter().any(|(id, _)| *id == found.0) => {
                        replied.push(found);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("oxploy: could not look up the copy a reply answers: {error}");
                        return Kept::Later;
                    }
                }
                continue;
            }
            if let Ok(Delivery::Mailbox(inbox) | Delivery::Server(inbox) | Delivery::CatchAll(inbox)) =
                email::delivery(&self.shared.db, &self.host, address).await
                && !delivered_to.contains(&inbox)
            {
                delivered_to.push(inbox);
            }
        }
        // A member's reply to a copy goes on to whoever wrote, once the checks say the
        // member sent it. Otherwise it is refused.
        let mut answers = Vec::new();
        for (_, copy) in &replied {
            match forward::reply(&self.shared.sender, &self.host, copy, &envelope.data, authentication.as_ref()).await {
                Ok(Some(answer)) => answers.push(answer),
                Ok(None) => {}
                Err(kept) => {
                    if let Kept::Refused(why) = &kept {
                        eprintln!("oxploy: refused a reply to a copy from {}: {why}", envelope.from);
                    }
                    return kept;
                }
            }
        }
        // What the members of each inbox get a copy of: what came for it, but not what
        // comes back to a copy's return path, such as a member's out-of-office reply.
        let mut copied_for = delivered_to.clone();
        let report = if returned.is_empty() { None } else { bounce::read_report(&envelope.data) };
        // What comes back that is no notice of failure, such as an automatic reply, goes to
        // the inbox the message came from. A notice stays out of it: the inbox hears of
        // the failure in plain words instead.
        if report.is_none() {
            for (_, sent) in &returned {
                if let Ok(Some(inbox)) = bounce::inbox_of(&self.shared.db, &self.host, &sent.mail_from).await
                    && !delivered_to.contains(&inbox)
                {
                    delivered_to.push(inbox.clone());
                    if sent.copy_of.is_none() && !copied_for.contains(&inbox) {
                        copied_for.push(inbox);
                    }
                }
            }
        }
        let email = Email {
            received_at,
            peer: envelope.peer.to_string(),
            helo: envelope.helo,
            mail_from: envelope.from,
            rcpt_to: envelope.to,
            message,
            delivered_to,
            spam,
        };
        let copied = (email.spam.is_none() && !copied_for.is_empty()).then(|| email.clone());
        let dmarc_report = authentication.as_ref().and_then(dmarc::passed_as).is_some() && dmarc::may_hold_report(&email.message);
        let id = match self.shared.store.keep(email).await {
            Ok(id) => id,
            Err(error) => {
                eprintln!("oxploy: could not keep an email: {error}");
                return Kept::Later;
            }
        };
        // Once it is kept, so that a sender trying again does not count it twice.
        for answer in answers {
            if let Err(error) = self.shared.sender.send_by(&answer.from, vec![answer.to], answer.message, answer.author).await {
                eprintln!("oxploy: could not send on a member's reply: {error}");
                return Kept::Later;
            }
        }
        if dmarc_report {
            tokio::spawn(dmarc::catch_up(self.shared.store.clone(), self.shared.db.clone()));
        }
        if let Some(copied) = copied
            && let Err(error) = forward::copies(&self.shared.sender, &self.host, id, &copied, &copied_for).await
        {
            eprintln!("oxploy: could not send the members their copy of an email: {error}");
        }
        if let Some(report) = &report {
            for (id, sent) in &returned {
                match self.shared.store.fail(*id, report.reply.clone(), report.mx.clone(), now()).await {
                    Ok(true) => {
                        if let Err(error) = bounce::tell(&self.shared.sender, sent, &report.reply, &report.mx).await {
                            eprintln!("oxploy: could not tell the sender an email failed: {error}");
                        }
                    }
                    Ok(false) => {}
                    Err(error) => eprintln!("oxploy: could not mark an email failed: {error}"),
                }
            }
        }
        Kept::Yes
    }
}

#[cfg(test)]
pub use super::store::TestStore;

#[cfg(test)]
impl Receiver {
    /// A receiver that never listens and keeps messages in `store`, for the tests of
    /// other modules. The copies it queues for members wait, sent nowhere.
    pub fn for_tests(store: &TestStore, db: Db) -> Receiver {
        let sender = Sender::nowhere(store.store.clone(), db.clone());
        Receiver::new(0, store.store.clone(), db, None, None, sender)
    }

    /// Keeps `message` from `from`, as if received for the inboxes `to`, for the tests of
    /// other modules. Returns its ID.
    pub async fn keep_for_tests(&self, from: &str, to: &[&str], message: &str) -> u64 {
        let to: Vec<String> = to.iter().map(|address| (*address).to_owned()).collect();
        let email = Email {
            received_at: now(),
            peer: "192.0.2.1".to_owned(),
            helo: "sender.example".to_owned(),
            mail_from: from.to_owned(),
            rcpt_to: to.clone(),
            message: message.as_bytes().to_vec(),
            delivered_to: to,
            spam: None,
        };
        self.shared.store.keep(email).await.unwrap()
    }
}

/// Whether `address` is at the domain of `other`, whatever their case.
fn same_domain(address: &str, other: &str) -> bool {
    let domain = |address: &str| address.rsplit_once('@').map(|(_, domain)| domain.trim_end_matches('.').to_ascii_lowercase());
    domain(address).is_some() && domain(address) == domain(other)
}

/// The fields this server puts on top of a message it received at `host`, at
/// `received_at` seconds since the Unix epoch: `Return-Path`, then
/// `Authentication-Results` once it checked who sent it, then `Received`. `ESMTPS` says
/// it came over TLS, as RFC 3848 names it, followed by the TLS used.
fn trace(
    envelope: &Envelope,
    host: &str,
    received_at: i64,
    authentication: Option<&Authentication>,
) -> String {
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
    let checks = authentication
        .map(|authentication| authentication.field(host))
        .unwrap_or_default();
    format!(
        "Return-Path: <{}>\r\n{checks}Received: from {} ([{}])\r\n\tby {host} with {protocol};\r\n\t{date}\r\n",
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
    let trace = trace_of(&email.message);
    let has_files = message
        .as_ref()
        .is_some_and(|message| message.attachments().any(|part| !(part.is_inline() && part.content_id().is_some())));
    Received {
        id,
        at: email.received_at,
        tls: trace.tls,
        authentication: trace.authentication,
        peer: email.peer,
        helo: email.helo,
        from: email.mail_from,
        to: email.rcpt_to,
        subject,
        sender,
        text,
        message: email.message,
        spam: email.spam,
        has_files,
    }
}

/// What the checks of who sent `message`, as this server keeps it, found. `None` for a
/// message kept before oxploy checked.
pub(super) fn checks_of(message: &[u8]) -> Option<Authentication> {
    trace_of(message).authentication
}

/// What this server wrote on top of a message, read back.
#[derive(Debug, Default, PartialEq, Eq)]
struct Trace {
    authentication: Option<Authentication>,
    tls: Option<String>,
}

/// Reads the fields [`trace`] put on top of a message. Nothing the sender wrote comes
/// between them, so none of it can pass for this server's: a message kept before oxploy
/// checked who sent it has its `Received` field right after `Return-Path`.
fn trace_of(message: &[u8]) -> Trace {
    let top = String::from_utf8_lossy(&message[..message.len().min(16 * 1024)]);
    let mut lines = top.split("\r\n");
    if !lines
        .next()
        .is_some_and(|line| line.starts_with("Return-Path:"))
    {
        return Trace::default();
    }
    let mut line = lines.next().unwrap_or_default();
    let mut authentication = None;
    if line.starts_with("Authentication-Results:") {
        // Each line of the field but its last ends with a semicolon.
        let mut field = vec![line];
        while line.ends_with(';') {
            line = lines.next().unwrap_or_default();
            field.push(line);
        }
        authentication = Authentication::read(&field);
        line = lines.next().unwrap_or_default();
    }
    if !line.starts_with("Received:") {
        return Trace::default();
    }
    // The line after `from <helo> ([<peer>])`: `by <host> with <protocol>;`.
    let tls = lines
        .next()
        .and_then(|by| by.strip_suffix(';'))
        .and_then(|by| by.rsplit_once(" with "))
        .and_then(|(_, protocol)| protocol.strip_prefix("ESMTPS (")?.strip_suffix(')'))
        .map(str::to_owned);
    Trace {
        authentication,
        tls,
    }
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
    use crate::db::TestDb;
    use crate::features::email::{EmailDomain, Mailbox, MailboxMember};
    use crate::features::mail_server::store::{Outgoing, OutgoingState, TestStore};
    use crate::features::suppression::Suppression;

    /// A receiver on a free port of this machine, for the mailbox `oi@example.com`.
    async fn receiver(
        store: &MailStore,
        db: &Db,
        authenticator: Option<MessageAuthenticator>,
    ) -> (Receiver, u16) {
        let domain = EmailDomain::add(db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();
        Mailbox::add(db, 1, domain.id, "oi").await.unwrap().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let receiver = Receiver::new(port, store.clone(), db.clone(), None, authenticator, Sender::nowhere(store.clone(), db.clone()));
        receiver.listen("mail.example.com").await;
        assert_eq!(receiver.listening(), Listening::On);
        (receiver, port)
    }

    /// Sends `commands` to the server at `port`, one a line, and returns the code of the
    /// greeting and of each reply.
    async fn talk(port: u16, commands: &[&str]) -> Vec<String> {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut codes = vec![lines.next_line().await.unwrap().unwrap()[..3].to_owned()];
        for command in commands {
            write
                .write_all(format!("{command}\r\n").as_bytes())
                .await
                .unwrap();
            codes.push(lines.next_line().await.unwrap().unwrap()[..3].to_owned());
        }
        codes
    }

    const MESSAGE: [&str; 11] = [
        "HELO sender.example",
        "MAIL FROM:<ana@sender.example>",
        "RCPT TO:<OI@Example.com>",
        "RCPT TO:<nobody@example.com>",
        "RCPT TO:<oi@elsewhere.example>",
        "RCPT TO:<postmaster@example.com>",
        "RCPT TO:<abuse@mail.example.com>",
        "RCPT TO:<oi@mail.example.com>",
        "DATA",
        "Subject: Hello\r\n\r\nA message.\r\n.",
        "QUIT",
    ];

    #[tokio::test]
    async fn email_for_a_mailbox_is_kept_and_for_other_addresses_refused() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        let (receiver, port) = receiver(&test.store, &db.db, None).await;
        assert_eq!(
            talk(port, &MESSAGE).await,
            [
                "220", "250", "250", "250", "550", "550", "250", "250", "550", "354", "250", "221"
            ]
        );

        receiver.stop().await;
        assert_eq!(receiver.listening(), Listening::Off);
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

        // A receiver started again, as after a restart, finds it in mail.db.
        let again = Receiver::new(port, test.store.clone(), db.db.clone(), None, None, Sender::nowhere(test.store.clone(), db.db.clone()));
        let received = again.received().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].from, "ana@sender.example");
        assert_eq!(
            received[0].to,
            [
                "OI@Example.com",
                "postmaster@example.com",
                "abuse@mail.example.com"
            ]
        );
        assert_eq!(received[0].peer, "127.0.0.1");
        assert_eq!(received[0].subject.as_deref(), Some("Hello"));
        let kept = String::from_utf8_lossy(&received[0].message);
        assert!(kept.starts_with(
            "Return-Path: <ana@sender.example>\r\nReceived: from sender.example ([127.0.0.1])\r\n\tby mail.example.com with SMTP;\r\n\t"
        ));
        assert!(kept.ends_with("\r\nSubject: Hello\r\n\r\nA message.\r\n"));

        // Its organization lists it by its domain, and another's does not.
        assert_eq!(
            again
                .received_for(vec!["example.com".to_owned()])
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            again
                .received_for(vec!["other.example".to_owned()])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn who_sent_a_message_is_checked_before_it_is_kept() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        let (receiver, port) = receiver(
            &test.store,
            &db.db,
            super::super::authenticator().ok(),
        )
        .await;
        talk(port, &MESSAGE).await;
        receiver.stop().await;

        let received = receiver.received().await.unwrap();
        let kept = String::from_utf8_lossy(&received[0].message);
        // sender.example has no DNS, so there is no SPF record to check, and the message
        // has neither a signature nor a From field.
        assert!(
            kept.starts_with(concat!(
                "Return-Path: <ana@sender.example>\r\n",
                "Authentication-Results: mail.example.com;\r\n",
                "\tspf=none smtp.mailfrom=sender.example;\r\n",
                "\tdkim=none;\r\n",
                "\tdmarc=none\r\n",
                "Received: from sender.example ([127.0.0.1])\r\n",
                "\tby mail.example.com with SMTP;\r\n\t",
            )),
            "{kept}"
        );
        let checks = received[0].authentication.as_ref().unwrap();
        assert_eq!(checks.spf.result, "none");
        assert_eq!(checks.dmarc.result, "none");
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn a_message_that_fails_dmarc_gets_what_its_domain_asks() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        let (receiver, port) = receiver(&test.store, &db.db, super::super::authenticator().ok()).await;
        // From this machine, which neither domain's SPF names, and unsigned: both fail
        // DMARC. paypal.com asks to reject what fails, apple.com to quarantine it. The TXT
        // records of apple.com are too big for UDP, so this asks over TCP too.
        let forged = |domain: &'static str| {
            [
                "HELO sender.example".to_owned(),
                format!("MAIL FROM:<service@{domain}>"),
                "RCPT TO:<oi@example.com>".to_owned(),
                "DATA".to_owned(),
                format!("From: service@{domain}\r\nSubject: Pay now\r\n\r\nPay now.\r\n."),
            ]
        };
        let codes = async |commands: [String; 5]| {
            let commands: Vec<&str> = commands.iter().map(String::as_str).collect();
            talk(port, &commands).await
        };
        let rejected = codes(forged("paypal.com")).await;
        let quarantined = codes(forged("apple.com")).await;
        receiver.stop().await;

        assert_eq!(rejected.last().map(String::as_str), Some("550"), "{rejected:?}");
        assert_eq!(quarantined.last().map(String::as_str), Some("250"), "{quarantined:?}");
        let inbox = receiver.received_at("oi@example.com", Folder::Inbox).await.unwrap();
        let spam = receiver.received_at("oi@example.com", Folder::Spam).await.unwrap();
        assert!(inbox.is_empty(), "the rejected one is not kept, the other is spam: {inbox:?}");
        assert_eq!(spam.len(), 1);
        assert_eq!(
            spam[0].spam.as_deref(),
            Some("It failed DMARC, and apple.com asks to quarantine what fails")
        );
    }

    #[tokio::test]
    async fn a_notice_to_a_return_path_fails_its_message_and_tells_its_inbox() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        toasty::create!(MailServer {
            host: "mail.example.com".to_owned(),
            created_at: now(),
        })
        .exec(&mut db.db.clone())
        .await
        .unwrap();
        let (receiver, port) = receiver(&test.store, &db.db, None).await;
        // oi@ has a catch-all, which must not take a return path.
        let domain = EmailDomain::find_of(&db.db, 1, 1).await.unwrap().unwrap();
        let oi = Mailbox::find_of(&db.db, 1, 1).await.unwrap().unwrap();
        domain.set_catch_all(&db.db, Some(&oi)).await.unwrap().unwrap();
        let sent = concat!("From: oi@example.com\r\nTo: ana@example.net\r\nSubject: Hello\r\n", "Message-ID: <hello@example.com>\r\n\r\nHi\r\n");
        let ids = test
            .store
            .queue("oi@example.com".to_owned(), vec!["ana@example.net".to_owned(), "bia@example.net".to_owned()], sent.as_bytes().to_vec(), now())
            .await
            .unwrap();
        let rows = test.store.latest_sent(10).await.unwrap();
        let row = |id: u64| rows.iter().find(|(found, _)| *found == id).unwrap().1.clone();
        let (ana, bia) = (row(ids[0]), row(ids[1]));
        let path = |row: &Outgoing| bounce::return_path(row);

        // Gmail's notice that ana@ does not exist, to her message's return path.
        let report = format!(
            "From: Mail Delivery Subsystem <mailer-daemon@googlemail.com>\r\nTo: {}\r\nSubject: Delivery Status Notification (Failure)\r\nMIME-Version: 1.0\r\nContent-Type: multipart/report; boundary=\"b1\"; report-type=delivery-status\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nAddress not found\r\n--b1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; googlemail.com\r\n\r\nFinal-Recipient: rfc822; ana@example.net\r\nAction: failed\r\nStatus: 5.1.1\r\nDiagnostic-Code: smtp; 550 5.1.1 The email account that you tried to reach does not exist.\r\n--b1--\r\n.",
            path(&ana)
        );
        let codes = talk(
            port,
            &[
                "HELO mail-sor-f41.google.com",
                "MAIL FROM:<>",
                &format!("RCPT TO:<{}>", path(&ana)),
                "RCPT TO:<bounce+ffffffffffffffffffff@example.com>",
                &format!("RCPT TO:<{}>", path(&ana).replace("@example.com", "@elsewhere.example")),
                "DATA",
                &report,
            ],
        )
        .await;
        assert_eq!(codes, ["220", "250", "250", "250", "550", "550", "354", "250"], "an unknown code, or the wrong domain, is refused");

        // An automatic reply to bia@'s return path is no notice: it goes to oi@'s inbox.
        let vacation = "From: bia@example.net\r\nSubject: Out of office\r\nAuto-Submitted: auto-replied\r\n\r\nBack Monday.\r\n.";
        let codes = talk(port, &["HELO mx.example.net", "MAIL FROM:<>", &format!("RCPT TO:<{}>", path(&bia)), "DATA", vacation]).await;
        assert_eq!(codes.last().map(String::as_str), Some("250"));
        receiver.stop().await;

        let (_, failed) = test.store.by_token(ana.token.clone()).await.unwrap().unwrap();
        assert_eq!(failed.state, OutgoingState::Failed);
        assert_eq!(failed.reply, "550 5.1.1 The email account that you tried to reach does not exist.");
        let listed: Vec<String> = Suppression::all_in(&db.db).await.unwrap().into_iter().map(|entry| entry.address).collect();
        assert_eq!(listed, ["ana@example.net"], "the address a notice says is gone goes on the suppression list");
        let (_, still) = test.store.by_token(bia.token.clone()).await.unwrap().unwrap();
        assert_eq!(still.state, OutgoingState::Queued, "an automatic reply fails nothing");
        // oi@ reads the notice of the failure in plain words, and the automatic reply, but
        // not the raw report.
        let inbox = receiver.received_at("oi@example.com", Folder::Inbox).await.unwrap();
        let subjects: Vec<&str> = inbox.iter().filter_map(|message| message.subject.as_deref()).collect();
        assert_eq!(subjects, ["Out of office", "Undelivered: Hello"]);
    }

    #[tokio::test]
    async fn a_listed_senders_message_is_kept_as_spam() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        let domain = EmailDomain::add(&db.db, 1, "example.com").await.unwrap().unwrap();
        Mailbox::add(&db.db, 1, domain.id, "oi").await.unwrap().unwrap();
        let receiver = Receiver::new(0, test.store.clone(), db.db.clone(), None, None, Sender::nowhere(test.store.clone(), db.db.clone()));
        let session = Session {
            host: Arc::from("mail.example.com"),
            shared: receiver.shared.clone(),
        };
        let envelope = Envelope {
            to: vec!["oi@example.com".to_owned()],
            data: b"Subject: Win\r\n\r\nWin\r\n".to_vec(),
            listed: Some("Listed in Spamhaus ZEN as an infected machine (XBL)".to_owned()),
            ..gmail()
        };
        assert_eq!(smtp::Server::keep(&session, envelope).await, Kept::Yes);

        assert!(receiver.received_at("oi@example.com", Folder::Inbox).await.unwrap().is_empty());
        let spam = receiver.received_at("oi@example.com", Folder::Spam).await.unwrap();
        assert_eq!(spam[0].spam.as_deref(), Some("Listed in Spamhaus ZEN as an infected machine (XBL)"));
    }

    /// Every message queued, the oldest first.
    async fn queued(store: &MailStore) -> Vec<Outgoing> {
        let mut rows: Vec<Outgoing> = store.latest_sent(100).await.unwrap().into_iter().map(|(_, row)| row).collect();
        rows.reverse();
        rows
    }

    #[tokio::test]
    async fn the_members_get_a_copy_and_their_replies_go_out_as_the_mailbox() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        toasty::create!(MailServer {
            host: "mail.example.com".to_owned(),
            created_at: now(),
        })
        .exec(&mut db.db.clone())
        .await
        .unwrap();
        let domain = EmailDomain::add(&db.db, 1, "example.com").await.unwrap().unwrap();
        let mut contato = Mailbox::add(&db.db, 1, domain.id, "contato").await.unwrap().unwrap();
        contato.set_display_name(&db.db, "Porta Global").await.unwrap().unwrap();
        let vitor = MailboxMember::add(&db.db, &contato, "Vitor@Gmail.com").await.unwrap().unwrap();
        MailboxMember::add(&db.db, &contato, "bia@outlook.com").await.unwrap().unwrap();
        MailboxMember::add(&db.db, &contato, "gone@outlook.com").await.unwrap().unwrap();
        Suppression::add(&db.db, "contato@example.com", "gone@outlook.com", "550 5.1.1 Gone").await.unwrap();
        let sender = Sender::nowhere(test.store.clone(), db.db.clone());
        let receiver = Receiver::new(0, test.store.clone(), db.db.clone(), None, None, sender.clone());
        let session = Session {
            host: Arc::from("mail.example.com"),
            shared: receiver.shared.clone(),
        };

        // Ana writes to contato@: each member gets a copy, but not the one whose address is
        // on the suppression list.
        let asked = concat!(
            "From: Ana Souza <ana@cliente.example>\r\n",
            "To: contato@example.com\r\n",
            "Subject: Hello\r\n",
            "Message-ID: <first@cliente.example>\r\n",
            "\r\n",
            "How much?\r\n",
        );
        let from_ana = |data: &str| Envelope {
            from: "ana@cliente.example".to_owned(),
            to: vec!["contato@example.com".to_owned()],
            data: data.as_bytes().to_vec(),
            ..gmail()
        };
        assert_eq!(session.keep_checked(from_ana(asked), None).await, Kept::Yes);
        let rows = queued(&test.store).await;
        let members: Vec<&str> = rows.iter().map(|row| row.rcpt_to.as_str()).collect();
        assert_eq!(members, ["bia@outlook.com", "vitor@gmail.com"]);
        let copy = rows[1].clone();
        assert_eq!(copy.mail_from, "contato@example.com");
        assert!(copy.copy_of.is_some());
        let reply_to = forward::reply_address(&copy.token, "contato@example.com");
        let text = String::from_utf8_lossy(&copy.message).into_owned();
        assert!(text.contains("From: \"Ana Souza via Porta Global\" <contato@example.com>\r\n"), "{text}");
        assert!(text.contains(&format!("Reply-To: \"Ana Souza\" <{reply_to}>\r\n")), "{text}");
        assert!(sender.sent_by("contato@example.com").await.unwrap().is_empty(), "no copy shows under Sent");

        // Nothing kept as spam, nothing that comes back marked as a copy from contato@, and
        // nothing to whoever wrote it.
        let spam = Envelope {
            listed: Some("Listed in a blocklist".to_owned()),
            ..from_ana(asked)
        };
        assert_eq!(session.keep_checked(spam, None).await, Kept::Yes);
        let looped = format!("X-Oxploy-Forwarded: contato@example.com\r\n{asked}");
        assert_eq!(session.keep_checked(from_ana(&looped), None).await, Kept::Yes);
        let own = Envelope {
            from: "vitor@gmail.com".to_owned(),
            ..from_ana("From: vitor@gmail.com\r\nSubject: A note\r\n\r\nHi\r\n")
        };
        assert_eq!(session.keep_checked(own, None).await, Kept::Yes);
        let members: Vec<String> = queued(&test.store).await[2..].iter().map(|row| row.rcpt_to.clone()).collect();
        assert_eq!(members, ["bia@outlook.com"], "only bia gets what vitor wrote");

        // The address to reply at is taken only for that copy, at its domain.
        assert_eq!(smtp::Server::recipient(&session, &reply_to.to_uppercase()).await, Recipient::Here);
        let elsewhere = reply_to.replace("@example.com", "@elsewhere.example");
        assert_eq!(smtp::Server::recipient(&session, &elsewhere).await, Recipient::NoSuchAddress);
        let unknown = "reply+ffffffffffffffffffff@example.com";
        assert_eq!(smtp::Server::recipient(&session, unknown).await, Recipient::NoSuchAddress);

        // Vitor replies in Gmail. Someone else's reply, one Gmail did not sign, or one that
        // cannot be checked now, does not go out; nor does an out-of-office reply.
        let replied = |from: &str| {
            format!(
                "From: Vitor <{from}>\r\nTo: \"Ana Souza\" <{reply_to}>\r\nSubject: Re: Hello\r\nIn-Reply-To: <first@cliente.example>\r\nReferences: <first@cliente.example>\r\n\r\nUS$ 100.\r\n"
            )
        };
        let from_vitor = |data: String| Envelope {
            from: "vitor@gmail.com".to_owned(),
            to: vec![reply_to.clone()],
            data: data.into_bytes(),
            ..gmail()
        };
        let signed = |domain: &str| {
            Some(Authentication {
                spf: passed("gmail.com"),
                dkim: vec![authentication::Signature {
                    verdict: passed(domain),
                    selector: "20230601".to_owned(),
                }],
                dmarc: passed("gmail.com"),
                policy: "none".to_owned(),
            })
        };
        let before = queued(&test.store).await.len();
        let eve = session.keep_checked(from_vitor(replied("eve@gmail.com")), signed("gmail.com")).await;
        assert!(matches!(eve, Kept::Refused(_)), "{eve:?}");
        let unsigned = session.keep_checked(from_vitor(replied("vitor@gmail.com")), signed("evil.example")).await;
        assert!(matches!(unsigned, Kept::Refused(_)), "{unsigned:?}");
        assert_eq!(session.keep_checked(from_vitor(replied("vitor@gmail.com")), None).await, Kept::Later);
        let away = format!("Auto-Submitted: auto-replied\r\n{}", replied("vitor@gmail.com"));
        assert_eq!(session.keep_checked(from_vitor(away), signed("gmail.com")).await, Kept::Yes);
        assert_eq!(queued(&test.store).await.len(), before);

        // His own, signed by Gmail, goes to Ana from contato@, in the same conversation.
        assert_eq!(session.keep_checked(from_vitor(replied("vitor@gmail.com")), signed("gmail.com")).await, Kept::Yes);
        let rows = queued(&test.store).await;
        assert_eq!(rows.len(), before + 1);
        let answer = rows[before].clone();
        assert_eq!(
            (answer.mail_from.as_str(), answer.rcpt_to.as_str(), answer.copy_of),
            ("contato@example.com", "ana@cliente.example", None)
        );
        let text = String::from_utf8_lossy(&answer.message).into_owned();
        assert!(text.contains("From: \"Porta Global\" <contato@example.com>\r\n"), "{text}");
        assert!(text.contains("To: \"Ana Souza\" <ana@cliente.example>\r\n"), "{text}");
        assert!(text.contains("In-Reply-To: <first@cliente.example>\r\n"), "{text}");
        assert!(!text.contains("vitor@gmail.com"), "{text}");
        assert_eq!(sender.sent_by("contato@example.com").await.unwrap().len(), 1, "it shows under Sent");
        let inbox = receiver.received_at("contato@example.com", Folder::Inbox).await.unwrap();
        assert!(inbox.iter().all(|message| message.subject.as_deref() != Some("Re: Hello")), "the reply itself is in no inbox");

        // Should it not reach Ana, the members hear of it too, but nobody hears of a copy
        // that did not reach its member.
        bounce::tell(&sender, &answer, "550 5.1.1 No such user", "mx.cliente.example").await.unwrap();
        let rows = queued(&test.store).await;
        let told: Vec<&str> = rows[before + 1..].iter().map(|row| row.rcpt_to.as_str()).collect();
        assert_eq!(told, ["bia@outlook.com", "vitor@gmail.com"]);
        let notice = String::from_utf8_lossy(&rows[before + 1].message).into_owned();
        assert!(notice.contains("Subject: Undelivered: Re: Hello\r\n"), "{notice}");
        assert!(!notice.contains("\r\nReply-To:"), "a notice has nobody to answer: {notice}");
        bounce::tell(&sender, &copy, "550 5.1.1 No such user", "gmail-smtp-in.l.google.com").await.unwrap();
        assert_eq!(queued(&test.store).await.len(), rows.len());

        // Once he is no longer a member, his replies are refused.
        vitor.remove(&db.db).await.unwrap();
        let removed = session.keep_checked(from_vitor(replied("vitor@gmail.com")), signed("gmail.com")).await;
        assert!(matches!(removed, Kept::Refused(_)), "{removed:?}");
    }

    fn gmail() -> Envelope {
        Envelope {
            peer: "209.85.220.41".parse().unwrap(),
            helo: "mail-sor-f41.google.com".to_owned(),
            extended: true,
            tls: None,
            from: "ana@gmail.com".to_owned(),
            to: vec!["oi@test.example.com".to_owned()],
            data: Vec::new(),
            listed: None,
        }
    }

    fn passed(domain: &str) -> authentication::Verdict {
        authentication::Verdict {
            result: "pass".to_owned(),
            domain: domain.to_owned(),
            reason: String::new(),
        }
    }

    #[test]
    fn the_trace_fields_say_where_a_message_came_from() {
        assert_eq!(
            trace(&gmail(), "mail.example.com", 1_764_597_731, None),
            concat!(
                "Return-Path: <ana@gmail.com>\r\n",
                "Received: from mail-sor-f41.google.com ([209.85.220.41])\r\n",
                "\tby mail.example.com with ESMTP;\r\n",
                "\tMon, 1 Dec 2025 14:02:11 +0000\r\n",
            )
        );

        let checked = Authentication {
            spf: passed("gmail.com"),
            dkim: vec![authentication::Signature {
                verdict: passed("gmail.com"),
                selector: "20251104".to_owned(),
            }],
            dmarc: passed("gmail.com"),
            policy: "none".to_owned(),
        };
        let envelope = Envelope {
            tls: Some("version=TLSv1.3 cipher=TLS_AES_128_GCM_SHA256".to_owned()),
            ..gmail()
        };
        let fields = trace(&envelope, "mail.example.com", 1_764_597_731, Some(&checked));
        assert_eq!(
            fields,
            concat!(
                "Return-Path: <ana@gmail.com>\r\n",
                "Authentication-Results: mail.example.com;\r\n",
                "\tspf=pass smtp.mailfrom=gmail.com;\r\n",
                "\tdkim=pass header.d=gmail.com header.s=20251104;\r\n",
                "\tdmarc=pass header.from=gmail.com policy.dmarc=none\r\n",
                "Received: from mail-sor-f41.google.com ([209.85.220.41])\r\n",
                "\tby mail.example.com with ESMTPS (version=TLSv1.3 cipher=TLS_AES_128_GCM_SHA256);\r\n",
                "\tMon, 1 Dec 2025 14:02:11 +0000\r\n",
            )
        );
        let message = format!("{fields}Subject: Hi\r\n\r\nHello\r\n");
        assert_eq!(
            trace_of(message.as_bytes()),
            Trace {
                authentication: Some(checked),
                tls: Some("version=TLSv1.3 cipher=TLS_AES_128_GCM_SHA256".to_owned()),
            }
        );
    }

    #[test]
    fn a_sender_cannot_pass_for_checked_or_encrypted() {
        // Through the name it greets with, which goes on the line before.
        let envelope = Envelope {
            helo: "x with ESMTPS (version=TLSv1.3 cipher=FAKE)".to_owned(),
            ..gmail()
        };
        assert_eq!(
            trace_of(trace(&envelope, "mail.example.com", 0, None).as_bytes()),
            Trace::default()
        );

        // Through fields of its own, which come after this server's, in a message kept
        // before oxploy checked who sent email.
        let message = format!(
            "{}{}",
            trace(&gmail(), "mail.example.com", 0, None),
            concat!(
                "Authentication-Results: mail.example.com;\r\n",
                "\tspf=pass smtp.mailfrom=bank.example;\r\n",
                "\tdkim=none;\r\n",
                "\tdmarc=pass header.from=bank.example\r\n",
                "From: bank@bank.example\r\n\r\nPay now\r\n",
            )
        );
        assert_eq!(trace_of(message.as_bytes()), Trace::default());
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
                delivered_to: Vec::new(),
                spam: None,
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
