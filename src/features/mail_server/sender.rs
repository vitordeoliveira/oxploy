//! Sending email. Each message to send waits in `mail.db`, a row for each recipient, and
//! a task of its own delivers it: it looks up where the recipient's domain receives
//! email, by its MX records, connects on port 25 to the first server they name, and holds
//! the conversation of [`client`](super::client) with it. Should that server not answer,
//! the next one is tried.
//!
//! A receiving server that says to try later (4xx), or that cannot be reached, gets the
//! message again later: 5 minutes after, then twice as long each time, up to 3 hours
//! apart, for 5 days, as RFC 5321 suggests. A refusal (5xx) is final. Either way, a
//! message that fails for good gets a notice in the inbox it came from: see
//! [`bounce`](super::bounce).
//!
//! The mail server sends from its IPv4 address, the one whose PTR record names its
//! hostname, and greets with that hostname, so the two match where receiving servers
//! check them.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::{Name, RData};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use toasty::Db;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio_rustls::TlsConnector;
use topcoat::context::{Cx, app_context};

use super::client::{self, Attempt};
use super::dkim::DkimKey;
use super::store::{Attempted, MailStore, Outgoing};
pub use super::store::{Answered, Author};
use super::{MailServer, bounce, compose, records};
use crate::features::suppression::Suppression;
use crate::features::project::now;

pub use super::store::OutgoingState;

/// The port receiving servers take email on.
const SMTP_PORT: u16 = 25;

/// How long connecting to a receiving server may take.
const CONNECT: Duration = Duration::from_secs(30);

/// How long a DNS lookup may take.
const LOOKUP: Duration = Duration::from_secs(20);

/// How many messages go out at once.
const MAX_DELIVERIES: usize = 8;

/// How long a message being sent is kept from being taken again, in seconds: longer than
/// a conversation takes, whose replies may each take minutes. After a crash, it is how
/// long until the message is tried again.
const LEASE: i64 = 60 * 60;

/// The first wait before trying again, in seconds. Each next one is twice as long.
const FIRST_RETRY: i64 = 5 * 60;

/// The longest wait between two attempts, in seconds.
const MAX_RETRY: i64 = 3 * 60 * 60;

/// How long oxploy tries before giving up, in seconds.
const GIVE_UP: i64 = 5 * 24 * 60 * 60;

/// How many of the latest messages sent are listed.
pub const LISTED: usize = 20;

/// A message sent, or being sent, as the page shows it.
#[derive(Debug)]
pub struct Sent {
    pub id: u64,
    /// When it was queued, in seconds since the Unix epoch.
    pub queued_at: i64,
    /// The sender of `MAIL FROM`.
    pub from: String,
    /// The recipient of `RCPT TO`.
    pub to: String,
    pub state: OutgoingState,
    /// How many times oxploy tried to deliver it.
    pub attempts: u32,
    /// When oxploy tries next, while it is queued.
    pub next_attempt_at: i64,
    /// When it was sent or failed.
    pub finished_at: Option<i64>,
    /// What the receiving server said last, or why it could not be reached.
    pub reply: String,
    /// The receiving server it went to, or the last one tried.
    pub mx: String,
    /// The TLS it went over, as in `version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`.
    pub tls: Option<String>,
    /// The message as it went out, which only an inbox shows.
    pub message: Vec<u8>,
    /// Whether it is a copy of a message received, for a member of the inbox it went
    /// to: see [`forward`](super::forward).
    pub copy: bool,
    /// Who wrote it: see [`Author::by`].
    pub sent_by: String,
}

/// The part of the mail server that sends email, shared by every request.
#[derive(Clone)]
pub struct Sender {
    shared: Arc<Shared>,
}

struct Shared {
    store: MailStore,
    /// Where the mail server's hostname is.
    db: Db,
    /// The address email leaves from, whose PTR record names the hostname. `None` on a
    /// machine without a public IPv4 address.
    address: Option<Ipv4Addr>,
    route: Route,
    tls: TlsConnector,
    /// Looks up MX records. `None` when this server's DNS resolver cannot be set up.
    resolver: Option<TokioResolver>,
    /// Woken when a message is queued, or a delivery ends.
    wake: Notify,
}

/// Where messages are delivered.
enum Route {
    /// To the servers the MX records of each recipient's domain name.
    Mx,
    /// To one address, whatever the recipient: a receiver of a test's own.
    #[cfg(test)]
    To(SocketAddr),
}

/// How delivering a message went, over every server tried.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Sent {
        mx: String,
        reply: String,
        tls: Option<String>,
    },
    /// Refused for good, or no server can ever take it.
    Failed { mx: String, reply: String },
    /// To try again later.
    Deferred { mx: String, reply: String },
}

impl Sender {
    /// Starts sending the messages queued in `mail.db`, from the first public IPv4
    /// address in `public_ips`.
    pub fn start(db: &Db, public_ips: &[IpAddr]) -> Sender {
        let resolver = match super::resolver() {
            Ok(resolver) => Some(resolver),
            Err(error) => {
                eprintln!("oxploy: cannot look up where to send email: {error}");
                None
            }
        };
        Sender::new(
            MailStore::in_data_dir(),
            db.clone(),
            super::address(public_ips),
            Route::Mx,
            resolver,
        )
    }

    fn new(
        store: MailStore,
        db: Db,
        address: Option<Ipv4Addr>,
        route: Route,
        resolver: Option<TokioResolver>,
    ) -> Sender {
        let shared = Arc::new(Shared {
            store,
            db,
            address,
            route,
            tls: client::connector(),
            resolver,
            wake: Notify::new(),
        });
        tokio::spawn(work(shared.clone()));
        Sender { shared }
    }

    /// A sender that queues in `store` and delivers nowhere, for the tests of other
    /// modules: what it queues waits, since port 9 of this machine takes nothing.
    #[cfg(test)]
    pub fn for_tests(store: &super::store::TestStore, db: Db) -> Sender {
        Sender::nowhere(store.store.clone(), db)
    }

    /// A sender that queues in `store` and delivers nowhere, for tests.
    #[cfg(test)]
    pub(super) fn nowhere(store: MailStore, db: Db) -> Sender {
        Sender::new(store, db, None, Route::To(SocketAddr::from(([127, 0, 0, 1], 9))), None)
    }

    /// Where the messages to send wait.
    pub(super) fn store(&self) -> &MailStore {
        &self.shared.store
    }

    /// Where the mailboxes are.
    pub(super) fn db(&self) -> &Db {
        &self.shared.db
    }

    /// Has what was queued straight in the store sent at once.
    pub(super) fn wake(&self) {
        self.shared.wake.notify_one();
    }

    /// The DKIM key `domain` signs with, once its DKIM record holds it, as
    /// [`may_send`] checks. A sender of a test, which delivers to a receiver of its own,
    /// takes the key as published.
    pub(super) async fn signing_key(&self, domain: &str) -> toasty::Result<Result<DkimKey, String>> {
        match &self.shared.route {
            Route::Mx => may_send(&self.shared.db, domain).await,
            #[cfg(test)]
            Route::To(_) => DkimKey::of(&self.shared.db, domain).await.map(Ok),
        }
    }

    /// Returns the sender as registered on the router.
    pub fn get(cx: &Cx) -> &Sender {
        app_context::<Sender>(cx)
    }

    /// Queues `message`, signed already, from `from` to each of `to`, and has it sent at
    /// once. Returns why it could not be queued, if so.
    pub async fn send(&self, from: &str, to: Vec<String>, message: Vec<u8>) -> Result<(), String> {
        self.shared
            .store
            .queue(from.to_owned(), to, message, now())
            .await?;
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Queues `message`, signed already, from `from` to each of `to`, written by
    /// `author`, and has it sent at once. Returns why it could not be queued, if so.
    pub async fn send_by(&self, from: &str, to: Vec<String>, message: Vec<u8>, author: Author) -> Result<(), String> {
        self.shared
            .store
            .queue_by(from.to_owned(), to, message, now(), author)
            .await?;
        self.shared.wake.notify_one();
        Ok(())
    }

    /// The answers to the messages of `ids`, each once for all its recipients, the
    /// oldest first, or why they cannot be read.
    pub async fn answers_to(&self, ids: Vec<u64>) -> Result<Vec<Answered>, String> {
        self.shared.store.answers_to(ids).await
    }

    /// The messages of page `page` of what `address` sent, `per_page` rows a page, a row
    /// for each recipient, the newest first, without the copies of what it received for
    /// its members, and how many rows there are in all. Or why they cannot be read.
    pub async fn sent_page(&self, address: &str, page: usize, per_page: usize) -> Result<(Vec<Sent>, usize), String> {
        let (rows, total) = self.shared.store.sent_page_by(address.to_owned(), page * per_page, per_page).await?;
        Ok((rows.into_iter().map(|(id, row)| read(id, row)).collect(), total))
    }

    /// The message `address` sent with the row of `id`, a row for each recipient, the
    /// first first. Empty when `address` did not send it. Or why it cannot be read.
    pub async fn sent_group(&self, address: &str, id: u64) -> Result<Vec<Sent>, String> {
        let rows = self.shared.store.sent_group(address.to_owned(), id).await?;
        Ok(rows.into_iter().map(|(id, row)| read(id, row)).collect())
    }

    /// The latest messages queued, the newest first, or why they cannot be read.
    pub async fn sent(&self) -> Result<Vec<Sent>, String> {
        let rows = self.shared.store.latest_sent(LISTED).await?;
        Ok(rows.into_iter().map(|(id, row)| read(id, row)).collect())
    }

    /// The latest messages queued from `address`, a row for each recipient, the newest
    /// first, without the copies of what it received for its members, for tests.
    #[cfg(test)]
    pub async fn sent_by(&self, address: &str) -> Result<Vec<Sent>, String> {
        Ok(self.sent_page(address, 0, 50).await?.0)
    }

    /// The latest messages queued from an address at one of `domains`, the newest first,
    /// or why they cannot be read.
    pub async fn sent_from(&self, domains: Vec<String>) -> Result<Vec<Sent>, String> {
        let rows = self.shared.store.latest_sent_from(domains, LISTED).await?;
        Ok(rows.into_iter().map(|(id, row)| read(id, row)).collect())
    }
}

/// Reads what the page shows of a message to send.
fn read(id: u64, row: Outgoing) -> Sent {
    Sent {
        id,
        queued_at: row.queued_at,
        from: row.mail_from,
        to: row.rcpt_to,
        state: row.state,
        attempts: row.attempts,
        next_attempt_at: row.next_attempt_at,
        finished_at: row.finished_at,
        reply: row.reply,
        mx: row.mx,
        tls: row.tls,
        message: row.message,
        copy: row.copy_of.is_some(),
        sent_by: row.sent_by,
    }
}

/// Delivers each queued message when its time comes, a few at once, for as long as
/// oxploy runs.
async fn work(shared: Arc<Shared>) {
    let deliveries = Arc::new(Semaphore::new(MAX_DELIVERIES));
    // The messages being sent, which a lease that ran out would otherwise hand out again.
    let sending: Arc<Mutex<HashSet<u64>>> = Arc::default();
    loop {
        let free = deliveries.available_permits();
        if free > 0 {
            match shared.store.take_due(now(), LEASE, free).await {
                Ok(due) => {
                    for (id, outgoing) in due {
                        if !lock(&sending).insert(id) {
                            continue;
                        }
                        let Ok(permit) = deliveries.clone().try_acquire_owned() else {
                            lock(&sending).remove(&id);
                            break;
                        };
                        let (shared, sending) = (shared.clone(), sending.clone());
                        tokio::spawn(async move {
                            let outcome = deliver(&shared, &outgoing).await;
                            let attempted = next_step(&outgoing, outcome, now());
                            let failed = (attempted.state == OutgoingState::Failed)
                                .then(|| (attempted.reply.clone(), attempted.mx.clone()));
                            let sent = attempted.state == OutgoingState::Sent;
                            if let Err(error) = shared.store.record(id, attempted, now()).await {
                                eprintln!(
                                    "oxploy: could not keep how sending an email went: {error}"
                                );
                            }
                            if let Some((reply, mx)) = failed
                                && let Err(error) = tell_sender(&shared, &outgoing, &reply, &mx).await
                            {
                                eprintln!("oxploy: could not tell the sender an email failed: {error}");
                            }
                            // Taken, so the address exists, whatever the suppression list said.
                            if sent && let Err(error) = Suppression::forget(&shared.db, &outgoing.rcpt_to).await {
                                eprintln!("oxploy: could not take an address off the suppression list: {error}");
                            }
                            lock(&sending).remove(&id);
                            drop(permit);
                            shared.wake.notify_one();
                        });
                    }
                }
                Err(error) => eprintln!("oxploy: could not read the email to send: {error}"),
            }
        }
        let wait = match shared.store.next_due().await {
            Ok(Some(at)) => (at - now()).clamp(1, 60),
            _ => 60,
        };
        tokio::select! {
            () = shared.wake.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(wait as u64)) => {}
        }
    }
}

/// Writes into the inbox `outgoing` came from that it did not reach its recipient, as the
/// receiving server at `mx` answered `reply`. An inbox gone since, or a mail server
/// turned off, gets nothing.
async fn tell_sender(shared: &Arc<Shared>, outgoing: &Outgoing, reply: &str, mx: &str) -> Result<(), String> {
    let sender = Sender { shared: shared.clone() };
    bounce::tell(&sender, outgoing, reply, mx).await
}

/// Where a message goes after an attempt that ended in `outcome`, at `now`.
fn next_step(outgoing: &Outgoing, outcome: Outcome, now: i64) -> Attempted {
    match outcome {
        Outcome::Sent { mx, reply, tls } => Attempted {
            state: OutgoingState::Sent,
            next_attempt_at: now,
            reply,
            mx,
            tls,
        },
        Outcome::Failed { mx, reply } => Attempted {
            state: OutgoingState::Failed,
            next_attempt_at: now,
            reply,
            mx,
            tls: None,
        },
        Outcome::Deferred { mx, reply } if now - outgoing.queued_at >= GIVE_UP => Attempted {
            state: OutgoingState::Failed,
            next_attempt_at: now,
            reply: format!("{}. The last attempt: {reply}", bounce::GAVE_UP),
            mx,
            tls: None,
        },
        Outcome::Deferred { mx, reply } => Attempted {
            state: OutgoingState::Queued,
            next_attempt_at: now + retry_after(outgoing.attempts + 1),
            reply,
            mx,
            tls: None,
        },
    }
}

/// How long to wait after `attempts` failed attempts, in seconds.
fn retry_after(attempts: u32) -> i64 {
    let doublings = attempts.saturating_sub(1).min(16);
    (FIRST_RETRY << doublings).min(MAX_RETRY)
}

/// Tries to deliver `outgoing` to each server of its recipient's domain in turn, until
/// one takes it or refuses it.
async fn deliver(shared: &Shared, outgoing: &Outgoing) -> Outcome {
    let host = match MailServer::get_in(&shared.db).await {
        Ok(Some(server)) => server.host,
        Ok(None) => {
            return Outcome::Deferred {
                mx: String::new(),
                reply: "The mail server is off".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Deferred {
                mx: String::new(),
                reply: error.to_string(),
            };
        }
    };
    let servers = match &shared.route {
        Route::Mx => {
            let domain = outgoing
                .rcpt_to
                .rsplit_once('@')
                .map_or("", |(_, domain)| domain);
            match exchanges(shared.resolver.as_ref(), domain).await {
                Ok(servers) => servers,
                Err(outcome) => return outcome,
            }
        }
        #[cfg(test)]
        Route::To(address) => vec![(address.ip().to_string(), vec![*address])],
    };
    let mut last = Outcome::Deferred {
        mx: String::new(),
        reply: "No mail server of the domain has an IPv4 address".to_owned(),
    };
    for (name, addresses) in servers {
        for address in addresses {
            let mx = name.clone();
            match attempt(shared, &host, &name, address, outgoing).await {
                Attempt::Delivered { reply, tls } => return Outcome::Sent { mx, reply, tls },
                Attempt::Refused(reply) => return Outcome::Failed { mx, reply },
                Attempt::Deferred(reply)
                | Attempt::Unreachable(reply)
                | Attempt::TlsFailed(reply) => {
                    last = Outcome::Deferred { mx, reply };
                }
            }
        }
    }
    last
}

/// Holds the conversation with the server `name` at `address`, encrypted when it offers
/// TLS, and again unencrypted should the handshake fail.
async fn attempt(
    shared: &Shared,
    helo: &str,
    name: &str,
    address: SocketAddr,
    outgoing: &Outgoing,
) -> Attempt {
    let first = converse(shared, helo, name, address, outgoing, true).await;
    match first {
        Attempt::TlsFailed(_) => converse(shared, helo, name, address, outgoing, false).await,
        other => other,
    }
}

async fn converse(
    shared: &Shared,
    helo: &str,
    name: &str,
    address: SocketAddr,
    outgoing: &Outgoing,
    tls: bool,
) -> Attempt {
    let stream = match connect(address, shared.address).await {
        Ok(stream) => stream,
        Err(error) => return Attempt::Unreachable(error),
    };
    client::send(
        stream,
        helo,
        name,
        tls.then_some(&shared.tls),
        &bounce::return_path(outgoing),
        &outgoing.rcpt_to,
        &outgoing.message,
    )
    .await
}

/// Connects to `to`, from the address `from` when it is one of this machine's. Behind
/// NAT it is not, and the system picks.
async fn connect(to: SocketAddr, from: Option<Ipv4Addr>) -> Result<TcpStream, String> {
    let socket = TcpSocket::new_v4().map_err(|error| error.to_string())?;
    if let Some(from) = from.filter(|_| !to.ip().is_loopback()) {
        let _ = socket.bind(SocketAddr::new(IpAddr::V4(from), 0));
    }
    match tokio::time::timeout(CONNECT, socket.connect(to)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(format!("Could not connect to {to}: {error}")),
        Err(_) => Err(format!("Could not connect to {to}: it did not answer")),
    }
}

/// The servers that receive the email of `domain`, the one to try first first, each with
/// its IPv4 addresses on port 25. A domain without MX records receives at its own
/// address, as RFC 5321 says. Returns the outcome instead when there is none to try.
async fn exchanges(
    resolver: Option<&TokioResolver>,
    domain: &str,
) -> Result<Vec<(String, Vec<SocketAddr>)>, Outcome> {
    let deferred = |reply: String| Outcome::Deferred {
        mx: String::new(),
        reply,
    };
    let failed = |reply: String| Outcome::Failed {
        mx: String::new(),
        reply,
    };
    let Some(resolver) = resolver else {
        return Err(deferred(
            "This server's DNS resolver could not be set up".to_owned(),
        ));
    };
    let Ok(name) = Name::from_ascii(format!("{domain}.")) else {
        return Err(failed(format!("{domain} is not a domain")));
    };
    let names = match tokio::time::timeout(LOOKUP, resolver.mx_lookup(name.clone())).await {
        Ok(Ok(found)) => {
            let mut found: Vec<(u16, Name)> = found
                .answers()
                .iter()
                .filter_map(|record| match &record.data {
                    RData::MX(mx) => Some((mx.preference, mx.exchange.clone())),
                    _ => None,
                })
                .collect();
            // A single MX record to "." says the domain takes no email: RFC 7505.
            if let [(_, exchange)] = found.as_slice()
                && exchange.is_root()
            {
                return Err(failed(format!(
                    "{domain} takes no email: its MX record says so"
                )));
            }
            found.sort_by_key(|(preference, _)| *preference);
            found.into_iter().map(|(_, exchange)| exchange).collect()
        }
        Ok(Err(error)) if error.is_nx_domain() => {
            return Err(failed(format!("{domain} does not exist")));
        }
        Ok(Err(error)) if error.is_no_records_found() => vec![name],
        Ok(Err(error)) => {
            return Err(deferred(format!(
                "Could not look up where {domain} receives email: {error}"
            )));
        }
        Err(_) => {
            return Err(deferred(format!(
                "The DNS took too long to say where {domain} receives email"
            )));
        }
    };
    let mut servers = Vec::new();
    for name in names {
        let addresses: Vec<SocketAddr> =
            match tokio::time::timeout(LOOKUP, resolver.ipv4_lookup(name.clone())).await {
                Ok(Ok(found)) => found
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::A(a) => Some(SocketAddr::new(IpAddr::V4(a.0), SMTP_PORT)),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
        if !addresses.is_empty() {
            servers.push((
                name.to_ascii().trim_end_matches('.').to_ascii_lowercase(),
                addresses,
            ));
        }
    }
    Ok(servers)
}

/// A test email from `from`, with `name` beside it if any, to `to`, sent by the mail
/// server at `host` at `at` seconds since the Unix epoch, signed with `key`.
pub fn test_email(
    from: &str,
    name: Option<&str>,
    to: &str,
    host: &str,
    key: &DkimKey,
    at: i64,
) -> Result<Vec<u8>, String> {
    let date = Timestamp::from_second(at)
        .map(|moment| moment.to_zoned(TimeZone::UTC))
        .ok()
        .and_then(|moment| jiff::fmt::rfc2822::to_string(&moment).ok())
        .unwrap_or_default();
    let mut id = [0u8; 12];
    getrandom::fill(&mut id).expect("the system provides random bytes");
    let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    let from = match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{} <{from}>", compose::phrase(name)),
        None => from.to_owned(),
    };
    let message = format!(
        concat!(
            "From: {from}\r\n",
            "To: {to}\r\n",
            "Subject: Test email from oxploy\r\n",
            "Date: {date}\r\n",
            "Message-ID: <{id}@{domain}>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/plain; charset=us-ascii\r\n",
            "\r\n",
            "This is a test email from oxploy.\r\n",
            "\r\n",
            "It left the mail server {host}, signed with the DKIM key of {domain}.\r\n",
            "To see whether SPF, DKIM and DMARC passed, open the message's original,\r\n",
            "as Gmail's \"Show original\" does, and read its Authentication-Results field.\r\n",
        ),
        from = from,
        to = to,
        date = date,
        id = id,
        domain = key.domain,
        host = host,
    );
    let signature = key.sign(message.as_bytes())?;
    Ok(format!("{signature}{message}").into_bytes())
}

/// Checks that `domain` may send: its DKIM record holds its key. Returns why not.
pub async fn may_send(db: &Db, domain: &str) -> toasty::Result<Result<DkimKey, String>> {
    let key = DkimKey::of(db, domain).await?;
    Ok(match records::dkim(&key).await {
        records::Dkim::Matches => Ok(key),
        records::Dkim::Unknown => Err(format!(
            "The DNS did not say what {} holds. Try again in a moment",
            key.name()
        )),
        records::Dkim::Missing | records::Dkim::Other => Err(format!(
            "{domain} sends no email until its DKIM record holds its key: publish the TXT record {} that the page shows",
            key.name()
        )),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestDb;
    use crate::features::email::{EmailDomain, Mailbox};
    use crate::features::mail_server::receiver::Receiver;
    use crate::features::mail_server::store::{Folder, TestStore};

    fn queued(attempts: u32, queued_at: i64) -> Outgoing {
        Outgoing {
            queued_at,
            mail_from: "oi@example.com".to_owned(),
            rcpt_to: "ana@example.net".to_owned(),
            message: Vec::new(),
            state: OutgoingState::Queued,
            attempts,
            next_attempt_at: queued_at,
            finished_at: None,
            reply: String::new(),
            mx: String::new(),
            tls: None,
            token: String::new(),
            copy_of: None,
            answers: None,
            sent_by: String::new(),
        }
    }

    #[test]
    fn a_message_is_tried_again_ever_further_apart_for_5_days() {
        let waits: Vec<i64> = (1..=8).map(retry_after).collect();
        assert_eq!(waits, [300, 600, 1200, 2400, 4800, 9600, 10_800, 10_800]);

        let later = Outcome::Deferred {
            mx: "mx.example.net".to_owned(),
            reply: "451 Greylisted".to_owned(),
        };
        let step = next_step(&queued(0, 1_000), later.clone(), 1_010);
        assert_eq!(step.state, OutgoingState::Queued);
        assert_eq!(step.next_attempt_at, 1_310);
        assert_eq!(step.reply, "451 Greylisted");

        let step = next_step(&queued(40, 0), later, GIVE_UP);
        assert_eq!(step.state, OutgoingState::Failed);
        assert_eq!(
            step.reply,
            "Gave up after 5 days. The last attempt: 451 Greylisted"
        );

        let refused = Outcome::Failed {
            mx: "mx.example.net".to_owned(),
            reply: "550 No such user".to_owned(),
        };
        assert_eq!(
            next_step(&queued(0, 0), refused, 10).state,
            OutgoingState::Failed
        );
    }

    #[tokio::test]
    async fn a_test_email_comes_from_the_name_given() {
        let db = TestDb::new().await;
        let key = DkimKey::of(&db.db, "example.com").await.unwrap();
        let from = |name| {
            let message = test_email("contato@example.com", name, "ana@gmail.com", "mail.example.com", &key, now()).unwrap();
            let parsed = mail_parser::MessageParser::default().parse(&message).unwrap();
            let from = parsed.from().unwrap().first().unwrap();
            (from.name().map(str::to_owned), from.address().map(str::to_owned))
        };
        assert_eq!(from(Some("Porta Global")), (Some("Porta Global".to_owned()), Some("contato@example.com".to_owned())));
        assert_eq!(from(Some("Conceição Viagens")).0.as_deref(), Some("Conceição Viagens"));
        assert_eq!(from(None), (None, Some("contato@example.com".to_owned())));
    }

    #[tokio::test]
    async fn a_queued_message_reaches_the_receiving_server() {
        let (test, db) = (TestStore::new(), TestDb::new().await);
        toasty::create!(MailServer {
            host: "mail.sender.example".to_owned(),
            created_at: now(),
        })
        .exec(&mut db.db.clone())
        .await
        .unwrap();
        // The receiving side: a receiver of this test's own, for oi@example.com.
        let received = TestStore::new();
        let domain = EmailDomain::add(&db.db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();
        Mailbox::add(&db.db, 1, domain.id, "oi")
            .await
            .unwrap()
            .unwrap();
        // The sending side's mailbox, which hears of what failed.
        let sending = EmailDomain::add(&db.db, 1, "sender.example").await.unwrap().unwrap();
        Mailbox::add(&db.db, 1, sending.id, "ana").await.unwrap().unwrap();
        // oi@ bounced once, on a day its mailbox was not there.
        Suppression::add(&db.db, "ana@sender.example", "oi@example.com", "550 5.1.1 Gone").await.unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let receiver = Receiver::new(port, received.store.clone(), db.db.clone(), None, None, Sender::nowhere(received.store.clone(), db.db.clone()));
        receiver.listen("mail.example.com").await;

        let sender = Sender::new(
            test.store.clone(),
            db.db.clone(),
            None,
            Route::To(SocketAddr::from(([127, 0, 0, 1], port))),
            None,
        );
        let key = DkimKey::of(&db.db, "sender.example").await.unwrap();
        let message = test_email(
            "ana@sender.example",
            None,
            "oi@example.com",
            "mail.sender.example",
            &key,
            now(),
        )
        .unwrap();
        sender
            .send(
                "ana@sender.example",
                vec!["oi@example.com".to_owned(), "nobody@example.com".to_owned()],
                message,
            )
            .await
            .unwrap();

        // Both are tried at once: one is taken, the other refused for good.
        let mut sent = Vec::new();
        for _ in 0..100 {
            sent = sender.sent().await.unwrap();
            if sent.iter().all(|sent| sent.state != OutgoingState::Queued) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(sent.len(), 2);
        let (refused, delivered) = (&sent[0], &sent[1]);
        assert_eq!(delivered.to, "oi@example.com");
        assert_eq!(delivered.state, OutgoingState::Sent, "{delivered:?}");
        assert_eq!(delivered.reply, "250 OK, kept");
        assert_eq!(delivered.mx, "127.0.0.1");
        assert_eq!(delivered.attempts, 1);
        assert_eq!(refused.to, "nobody@example.com");
        assert_eq!(refused.state, OutgoingState::Failed);
        assert_eq!(
            refused.reply,
            "550 No such address here: nobody@example.com"
        );

        // The mailbox that sent it hears that it failed, in its inbox.
        let mut notices = Vec::new();
        for _ in 0..100 {
            notices = test.store.latest_for("ana@sender.example".to_owned(), Folder::Inbox, 10).await.unwrap();
            if !notices.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(notices.len(), 1, "one notice, for the one that failed");
        // The address that does not exist goes on the suppression list, and the one taken
        // comes off it.
        let mut listed = Vec::new();
        for _ in 0..100 {
            listed = Suppression::all_in(&db.db).await.unwrap().into_iter().map(|entry| entry.address).collect();
            if listed == ["nobody@example.com"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(listed, ["nobody@example.com"]);
        let notice = String::from_utf8_lossy(&notices[0].1.message).into_owned();
        assert!(notice.contains("Subject: Undelivered: Test email from oxploy\r\n"), "{notice}");
        assert!(notice.contains("From: Mail Delivery System <postmaster@mail.sender.example>\r\n"), "{notice}");

        let kept = receiver.received().await.unwrap();
        assert_eq!(kept.len(), 1);
        // The envelope's sender is the return path of that message, at the mailbox's domain.
        assert!(kept[0].from.starts_with("bounce+") && kept[0].from.ends_with("@sender.example"), "{}", kept[0].from);
        assert!(bounce::token_of(&kept[0].from).is_some());
        assert_eq!(kept[0].helo, "mail.sender.example");
        let message = String::from_utf8_lossy(&kept[0].message);
        assert!(
            message.contains("\r\nDKIM-Signature: v=1; a=rsa-sha256; s=oxploy; d=sender.example;"),
            "{message}"
        );
        receiver.stop().await;

        // Its organization lists only its own.
        assert_eq!(
            sender
                .sent_from(vec!["sender.example".to_owned()])
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(
            sender
                .sent_from(vec!["example.com".to_owned()])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_servers_of_a_domain_are_looked_up() {
        let resolver = TokioResolver::builder_tokio().unwrap().build().unwrap();
        let servers = exchanges(Some(&resolver), "gmail.com").await.unwrap();
        assert_eq!(servers[0].0, "gmail-smtp-in.l.google.com");
        assert!(servers[0].1.iter().all(|address| address.port() == 25));
        assert!(matches!(
            exchanges(Some(&resolver), "no-such-name.oxploy.invalid").await,
            Err(Outcome::Failed { .. })
        ));
    }
}
