//! Email that an app sends. A service turned on to send gets a token and one of its
//! organization's mailboxes to send as, which its app finds in its variables:
//! `OXPLOY_EMAIL_URL`, where it posts each message, `OXPLOY_EMAIL_TOKEN`, which it sends
//! as `Authorization: Bearer <token>`, and `OXPLOY_EMAIL_FROM`, the mailbox. oxploy signs
//! each message with the DKIM key of the mailbox's domain and sends it as it sends the
//! panel's, so it shows in the mailbox's Sent folder, and answers come back to its
//! inbox. An app sends to at most so many people an hour, as set with it, so that one
//! sending in a loop does not ruin the server's name with the receiving servers. A
//! message skips the addresses on the suppression list, which did not exist when last
//! written to, and says which: see [`suppression`](super::suppression).

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use serde::Deserialize;
use toasty::Db;

use super::app_mcp::new_token;
use super::email::{self, Mailbox};
use super::inbox::MAX_RECIPIENTS;
use super::mail_server::compose::{self, Draft};
use super::mail_server::sender::{self, Sender};
use super::project::{Project, now};
use super::service::Service;
use super::suppression::Suppression;

/// How many people an app sends to in an hour unless set otherwise.
pub const DEFAULT_PER_HOUR: u64 = 200;

/// The most an app may be set to send to in an hour.
pub const MAX_PER_HOUR: u64 = 10_000;

/// The most bytes of text and HTML a message from an app holds, together.
pub const MAX_BODY: usize = 1_000_000;

/// A service that sends email: the mailbox it sends as, its token, and its limit.
#[derive(Debug, toasty::Model)]
pub struct AppEmail {
    #[key]
    #[auto]
    pub id: u64,

    #[unique]
    pub service_id: u64,

    #[index]
    pub mailbox_id: u64,

    /// What the app sends as `Authorization: Bearer <token>`, which oxploy keeps to give
    /// it in its variables.
    #[unique]
    pub token: String,

    /// How many people it sends to in an hour at most.
    pub per_hour: u64,

    /// When it was turned on, in seconds since the Unix epoch.
    pub created_at: i64,
}

impl AppEmail {
    /// The sending of the service of `service_id`, if it sends.
    pub async fn of(db: &Db, service_id: u64) -> toasty::Result<Option<AppEmail>> {
        AppEmail::filter_by_service_id(service_id)
            .first()
            .exec(&mut db.clone())
            .await
    }

    /// The sending whose token is `token`.
    pub async fn by_token(db: &Db, token: &str) -> toasty::Result<Option<AppEmail>> {
        AppEmail::filter_by_token(token).first().exec(&mut db.clone()).await
    }

    /// Lets `service` send as `mailbox`, one of its organization's, to at most
    /// `per_hour` people an hour, keeping its token if it sent already. Returns what is
    /// wrong instead, changing nothing.
    pub async fn turn_on(
        db: &Db,
        service: &Service,
        mailbox: &Mailbox,
        per_hour: u64,
    ) -> toasty::Result<Result<AppEmail, String>> {
        let project = Project::filter_by_id(service.project_id)
            .first()
            .exec(&mut db.clone())
            .await?;
        if project.is_none_or(|project| project.organization_id != mailbox.organization_id) {
            return Ok(Err("Choose one of this organization's mailboxes".to_owned()));
        }
        if !(1..=MAX_PER_HOUR).contains(&per_hour) {
            return Ok(Err(format!("The limit is from 1 to {MAX_PER_HOUR} people an hour")));
        }
        let mut conn = db.clone();
        if let Some(mut sending) = AppEmail::of(db, service.id).await? {
            sending
                .update()
                .mailbox_id(mailbox.id)
                .per_hour(per_hour)
                .exec(&mut conn)
                .await?;
            return Ok(Ok(sending));
        }
        let sending = toasty::create!(AppEmail {
            service_id: service.id,
            mailbox_id: mailbox.id,
            token: new_token(),
            per_hour,
            created_at: now(),
        })
        .exec(&mut conn)
        .await?;
        Ok(Ok(sending))
    }

    /// Gives it a new token, which the app gets once it restarts or deploys: the old
    /// one stops working at once.
    pub async fn renew_token(&mut self, db: &Db) -> toasty::Result<()> {
        self.update().token(new_token()).exec(&mut db.clone()).await
    }

    /// Stops the service of `service_id` from sending, its token with it.
    pub async fn turn_off(db: &Db, service_id: u64) -> toasty::Result<()> {
        AppEmail::filter_by_service_id(service_id)
            .delete()
            .exec(&mut db.clone())
            .await
    }

    /// Stops every service that sends as the mailbox of `mailbox_id`, as when it is
    /// removed.
    pub async fn forget_mailbox(db: &Db, mailbox_id: u64) -> toasty::Result<()> {
        AppEmail::filter_by_mailbox_id(mailbox_id)
            .delete()
            .exec(&mut db.clone())
            .await
    }

    /// The mailbox it sends as, if it is still there.
    pub async fn mailbox(&self, db: &Db) -> toasty::Result<Option<Mailbox>> {
        Mailbox::filter_by_id(self.mailbox_id)
            .first()
            .exec(&mut db.clone())
            .await
    }
}

/// A message an app posts, as JSON. `to` and `cc` take an address or a list of them.
#[derive(Debug, Deserialize)]
pub struct Message {
    pub to: Addresses,
    #[serde(default)]
    pub cc: Option<Addresses>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    /// Where answers go, when not to the mailbox.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// The name shown beside the mailbox, such as `Porta Global`, when not the
    /// mailbox's display name.
    #[serde(default)]
    pub from_name: Option<String>,
}

/// One address, or a list of them.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Addresses {
    One(String),
    Many(Vec<String>),
}

impl Addresses {
    fn list(&self) -> Vec<&str> {
        match self {
            Addresses::One(one) => vec![one.as_str()],
            Addresses::Many(many) => many.iter().map(String::as_str).collect(),
        }
    }
}

/// A message from an app on its way: how many people it went to, and those it skipped.
#[derive(Debug, PartialEq, Eq)]
pub struct Queued {
    pub people: usize,
    pub skipped: Vec<Skipped>,
}

/// An address a message skipped, as it is on the suppression list, with what its server
/// answered when it was last written to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub address: String,
    pub reason: String,
}

/// Why a message from an app was not sent.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// What it posted is wrong, as the text says.
    Invalid(String),
    /// It sent to as many people as it may this hour; it may send again in so many
    /// seconds.
    TooMany { retry_after: u64 },
    /// The mail server cannot send it now, as the text says: it is off, or the domain
    /// does not publish its DKIM key.
    Unavailable(String),
    /// Every address it names is on the suppression list.
    Suppressed(Vec<Skipped>),
}

/// Sends `message` from the app of `sending`, as its mailbox, to the people it names but
/// those on the suppression list. Returns how many it went to and whom it skipped, or why
/// it was not sent.
pub async fn send(
    db: &Db,
    sender: &Sender,
    sending: &AppEmail,
    message: &Message,
) -> toasty::Result<Result<Queued, Refusal>> {
    let Some(mailbox) = sending.mailbox(db).await? else {
        return Ok(Err(Refusal::Unavailable("The mailbox the app sends as is gone".to_owned())));
    };
    let to = match addresses(&message.to.list()) {
        Ok(to) => to,
        Err(problem) => return Ok(Err(Refusal::Invalid(problem))),
    };
    let cc = match message.cc.as_ref().map(|cc| addresses(&cc.list())).transpose() {
        Ok(cc) => cc.unwrap_or_default(),
        Err(problem) => return Ok(Err(Refusal::Invalid(problem))),
    };
    if to.is_empty() {
        return Ok(Err(Refusal::Invalid("`to` names nobody".to_owned())));
    }
    if to.len() + cc.len() > MAX_RECIPIENTS {
        return Ok(Err(Refusal::Invalid(format!("A message goes to {MAX_RECIPIENTS} people at most, to and cc together"))));
    }
    let text = message.text.as_deref().unwrap_or_default();
    let html = message.html.as_deref().filter(|html| !html.trim().is_empty());
    if text.trim().is_empty() && html.is_none() {
        return Ok(Err(Refusal::Invalid("Send `text`, `html` or both".to_owned())));
    }
    if text.len() + html.map_or(0, str::len) > MAX_BODY {
        return Ok(Err(Refusal::Invalid("The message is too long".to_owned())));
    }
    let reply_to = match message.reply_to.as_deref().filter(|address| !address.trim().is_empty()) {
        Some(address) => match email::recipient(address) {
            Ok(address) => Some(address),
            Err(problem) => return Ok(Err(Refusal::Invalid(format!("`reply_to`: {problem}")))),
        },
        None => None,
    };
    // The header fields keep everyone named; only the envelope leaves the skipped out.
    let named: Vec<String> = to.iter().chain(&cc).cloned().collect();
    let skipped: Vec<Skipped> = Suppression::among(db, &mailbox.address, &named)
        .await?
        .into_iter()
        .map(|entry| Skipped { address: entry.address, reason: entry.reason })
        .collect();
    let everyone: Vec<String> = named
        .into_iter()
        .filter(|address| !skipped.iter().any(|skipped| skipped.address == *address))
        .collect();
    if everyone.is_empty() {
        return Ok(Err(Refusal::Suppressed(skipped)));
    }
    let domain = mailbox.address.rsplit_once('@').map_or("", |(_, domain)| domain);
    let key = match sender::may_send(db, domain).await? {
        Ok(key) => key,
        Err(problem) => return Ok(Err(Refusal::Unavailable(problem))),
    };
    let count = everyone.len();
    if let Err(retry_after) = take(sending.service_id, count as u64, sending.per_hour, now()) {
        return Ok(Err(Refusal::TooMany { retry_after }));
    }
    let draft = Draft {
        from: &mailbox.address,
        name: message
            .from_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(mailbox.display_name.as_deref()),
        to: &to,
        cc: &cc,
        subject: &message.subject,
        text,
        html,
        reply_to: reply_to.as_deref(),
        in_reply_to: None,
        references: &[],
    };
    let signed = match compose::message(&draft, &key, now()) {
        Ok(signed) => signed,
        Err(problem) => return Ok(Err(Refusal::Unavailable(format!("The message could not be signed: {problem}")))),
    };
    Ok(match sender.send(&mailbox.address, everyone, signed).await {
        Ok(()) => Ok(Queued { people: count, skipped }),
        Err(problem) => Err(Refusal::Unavailable(format!("The message could not be queued: {problem}"))),
    })
}

/// `typed` as addresses, each once, or what is wrong with one.
fn addresses(typed: &[&str]) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = Vec::new();
    for one in typed {
        let address = email::recipient(one)?;
        if !found.contains(&address) {
            found.push(address);
        }
    }
    Ok(found)
}

/// When each app sent to how many people, over the last hour, the oldest first. Kept in
/// memory: a restart forgets it, which at worst lets an app send one more hour's worth.
static SENT: LazyLock<Mutex<HashMap<u64, Recent>>> = LazyLock::new(Mutex::default);

/// When an app sent to how many people, the oldest first.
type Recent = VecDeque<(i64, u64)>;

/// Counts `count` more people for the service of `service_id` at `at`, unless that
/// would take it over `per_hour` in the last hour: then returns in how many seconds it
/// may send again, counting nothing.
fn take(service_id: u64, count: u64, per_hour: u64, at: i64) -> Result<(), u64> {
    let mut sent = SENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let recent = sent.entry(service_id).or_default();
    while recent.front().is_some_and(|(when, _)| at - when >= 3600) {
        recent.pop_front();
    }
    let total: u64 = recent.iter().map(|(_, people)| people).sum();
    if total + count > per_hour {
        let oldest = recent.front().map_or(at, |(when, _)| *when);
        return Err((oldest + 3600 - at).max(1) as u64);
    }
    recent.push_back((at, count));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestDb;
    use crate::features::email::EmailDomain;
    use crate::features::mail_server::receiver::TestStore;

    #[tokio::test]
    async fn a_message_to_none_but_gone_addresses_goes_nowhere() {
        let (test, store) = (TestDb::new().await, TestStore::new());
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let mailbox = Mailbox::add(db, 1, domain.id, "noreply").await.unwrap().unwrap();
        let sending = toasty::create!(AppEmail {
            service_id: 1,
            mailbox_id: mailbox.id,
            token: "token".to_owned(),
            per_hour: DEFAULT_PER_HOUR,
            created_at: 0,
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
        Suppression::add(db, "noreply@example.com", "bob@example.net", "550 5.1.1 Gone").await.unwrap();
        let message: Message = serde_json::from_value(serde_json::json!({
            "to": "Bob@example.net",
            "subject": "Your booking",
            "text": "Confirmed.",
        }))
        .unwrap();

        let sender = Sender::for_tests(&store, db.clone());
        let refused = send(db, &sender, &sending, &message).await.unwrap();
        assert_eq!(
            refused,
            Err(Refusal::Suppressed(vec![Skipped { address: "bob@example.net".to_owned(), reason: "550 5.1.1 Gone".to_owned() }]))
        );
        assert!(sender.sent().await.unwrap().is_empty(), "nothing queued");
    }

    #[test]
    fn an_app_sends_to_so_many_people_an_hour() {
        let app = 9_001;
        assert_eq!(take(app, 3, 5, 1_000), Ok(()));
        assert_eq!(take(app, 2, 5, 1_100), Ok(()));
        assert_eq!(take(app, 1, 5, 1_200), Err(3_400), "free again when the first is an hour old");
        assert_eq!(take(app, 3, 5, 4_600), Ok(()), "the first three are an hour old");
        assert_eq!(take(9_002, 5, 5, 1_200), Ok(()), "each app counts on its own");
    }

    #[test]
    fn a_message_names_one_address_or_several() {
        let one: Message = serde_json::from_str(r#"{"to": "ana@gmail.com", "subject": "Oi", "text": "Oi"}"#).unwrap();
        assert_eq!(one.to.list(), ["ana@gmail.com"]);
        let many: Message =
            serde_json::from_str(r#"{"to": ["ana@gmail.com", "Bia@Gmail.com"], "cc": "caio@gmail.com", "html": "<p>Oi</p>"}"#)
                .unwrap();
        assert_eq!(addresses(&many.to.list()).unwrap(), ["ana@gmail.com", "bia@gmail.com"]);
        assert!(addresses(&["not an address"]).is_err());
    }
}
