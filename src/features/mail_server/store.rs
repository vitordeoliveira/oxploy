//! The messages the mail server received and sends, in `mail.db` in oxploy's data
//! folder. It is a SQLite database apart from oxploy's own: messages grow by megabytes
//! while the panel's database stays small, and writing one does not wait on the other.
//!
//! It holds two tables: each message received as it arrived, with what the sending
//! server said of it, and each message to send, with how its delivery goes. The format
//! of a message has not changed in decades, so neither should they. Beside them are who
//! read each message, and what the DMARC reports that came in say.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, params};

use super::dmarc::{Check, Feedback, Record, Report};
use crate::features::app_files::data_dir;

/// How long a write waits for another to finish.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS emails (
    -- Never given again once deleted, so that it can name a message for good.
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- When it arrived, in seconds since the Unix epoch.
    received_at INTEGER NOT NULL,
    -- The sending server's address, and the name it greeted with.
    peer TEXT NOT NULL,
    helo TEXT NOT NULL,
    -- The envelope: the sender of MAIL FROM, empty for a bounce, and the recipients of
    -- RCPT TO, one per line.
    mail_from TEXT NOT NULL,
    rcpt_to TEXT NOT NULL,
    -- The message as it arrived, under the Return-Path and Received fields this server
    -- adds: what an .eml file holds.
    message BLOB NOT NULL,
    -- The inboxes it went to, one per line: the address of a mailbox, or of one of the
    -- mail server's own. Empty for a message kept before oxploy said.
    delivered_to TEXT NOT NULL DEFAULT '',
    -- Why it is spam, such as who marked it so, or NULL while it is not. It holds for
    -- every inbox the message went to.
    spam TEXT
);

CREATE TABLE IF NOT EXISTS outgoing (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- When it was queued, in seconds since the Unix epoch.
    queued_at INTEGER NOT NULL,
    -- The envelope: the sender of MAIL FROM, and a single recipient of RCPT TO. A message
    -- to several is a row for each, since each may be at another server.
    mail_from TEXT NOT NULL,
    rcpt_to TEXT NOT NULL,
    -- The message as it goes out, signed.
    message BLOB NOT NULL,
    -- 'queued' until the receiving server takes it, 'sent' once it did, or 'failed' once
    -- it refused it for good or oxploy gave up.
    state TEXT NOT NULL,
    -- How many times oxploy tried to deliver it, and when it tries next while queued.
    attempts INTEGER NOT NULL,
    next_attempt_at INTEGER NOT NULL,
    -- When it was sent or failed.
    finished_at INTEGER,
    -- What the receiving server said last, or why it could not be reached.
    reply TEXT NOT NULL,
    -- The server that took it, and the TLS of the conversation, once sent.
    mx TEXT NOT NULL,
    tls TEXT,
    -- The code of its return path, bounce+<token>@<domain of mail_from>, which a notice
    -- that it was not delivered comes back to. Empty for a message queued before.
    token TEXT NOT NULL DEFAULT '',
    -- For a copy of a message received, sent to a member of the inbox it went to, the ID
    -- of that message in emails. A reply to it comes back to reply+<token>.
    copy_of INTEGER,
    -- For an answer, the ID in emails of the message it answers.
    answers INTEGER,
    -- Who wrote it: the email whoever sent it from the panel signs in with, or the
    -- address of the member who answered a copy from their own. Empty for an app's.
    sent_by TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS outgoing_due ON outgoing (state, next_attempt_at);

-- Who read each message in the panel: a row for each person, by their user ID in the
-- panel's database. Marking it unread takes the row away.
CREATE TABLE IF NOT EXISTS reads (
    email_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    read_at INTEGER NOT NULL,
    PRIMARY KEY (email_id, user_id)
);

-- The DMARC aggregate reports that came in: how a provider saw the email sent as a domain
-- here over a day or so. See dmarc.rs.
CREATE TABLE IF NOT EXISTS dmarc_reports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The message it came in, in emails.
    email_id INTEGER NOT NULL,
    -- The domain of that message's From field, which passed DMARC, such as google.com.
    reporter TEXT NOT NULL,
    -- Who the report says made it, and its ID there.
    org_name TEXT NOT NULL,
    report_id TEXT NOT NULL,
    -- The domain it is about, in lowercase, and what its DMARC record asked then.
    domain TEXT NOT NULL,
    policy TEXT NOT NULL,
    -- The time it covers, in seconds since the Unix epoch.
    begin_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    UNIQUE (reporter, report_id)
);

CREATE INDEX IF NOT EXISTS dmarc_reports_domain ON dmarc_reports (domain, end_at);

-- A report's rows: the messages one server sent as the domain with the same results.
CREATE TABLE IF NOT EXISTS dmarc_rows (
    -- The report, in dmarc_reports.
    report INTEGER NOT NULL,
    source_ip TEXT NOT NULL,
    count INTEGER NOT NULL,
    -- What the provider did with them, and whether DKIM and SPF passed as DMARC counts.
    disposition TEXT NOT NULL,
    dkim TEXT NOT NULL,
    spf TEXT NOT NULL,
    header_from TEXT NOT NULL,
    -- Each DKIM signature and SPF check, a line each: method, result, domain and
    -- selector, apart by tabs.
    checks TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS dmarc_rows_report ON dmarc_rows (report);

-- The ID of the last message looked at for reports: a single row.
CREATE TABLE IF NOT EXISTS dmarc_read (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    up_to INTEGER NOT NULL
);
";

/// A message received, with what the sending server said of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Email {
    /// When it arrived, in seconds since the Unix epoch.
    pub received_at: i64,
    /// The sending server's address.
    pub peer: String,
    /// The name the sending server greeted with.
    pub helo: String,
    /// The sender of `MAIL FROM`, empty for a bounce.
    pub mail_from: String,
    /// The recipients of `RCPT TO`.
    pub rcpt_to: Vec<String>,
    /// The message: its header fields, a blank line, and its body.
    pub message: Vec<u8>,
    /// The inboxes it went to: the address of a mailbox, which the catch-all of a domain
    /// may be for an address without one, or of one of the mail server's own. Empty for
    /// a message kept before oxploy said, whose recipients name them.
    pub delivered_to: Vec<String>,
    /// Why it is spam, such as who marked it so, or `None` while it is not. It holds for
    /// every inbox it went to.
    pub spam: Option<String>,
}

/// Where a message shows in the inboxes it went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folder {
    /// With what they received.
    Inbox,
    /// Apart, as spam.
    Spam,
}

/// A message to send, to one recipient, with how its delivery goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    /// When it was queued, in seconds since the Unix epoch.
    pub queued_at: i64,
    /// The sender of `MAIL FROM`.
    pub mail_from: String,
    /// The recipient of `RCPT TO`.
    pub rcpt_to: String,
    /// The message as it goes out, signed.
    pub message: Vec<u8>,
    pub state: OutgoingState,
    /// How many times oxploy tried to deliver it.
    pub attempts: u32,
    /// When oxploy tries next, while it is queued.
    pub next_attempt_at: i64,
    /// When it was sent or failed.
    pub finished_at: Option<i64>,
    /// What the receiving server said last, or why it could not be reached.
    pub reply: String,
    /// The server that took it, once sent, or the last one tried.
    pub mx: String,
    /// The TLS of the conversation it was sent over, as in
    /// `version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`.
    pub tls: Option<String>,
    /// The code of its return path, `bounce+<token>@<domain>`: see
    /// [`bounce`](super::bounce). Empty for a message queued before there were any.
    pub token: String,
    /// For a copy of a message received, sent to a member of the inbox it went to, the
    /// ID of that message: see [`forward`](super::forward).
    pub copy_of: Option<u64>,
    /// For an answer, the ID of the message it answers.
    pub answers: Option<u64>,
    /// Who wrote it: the email whoever sent it from the panel signs in with, or the
    /// address of the member who answered a copy from their own. Empty for an app's.
    pub sent_by: String,
}

/// Who wrote a message to send, and what it answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Author {
    /// The message it answers, by its ID in `emails`.
    pub answers: Option<u64>,
    /// The email whoever sent it from the panel signs in with, or the address of the
    /// member who answered a copy from their own. Empty for an app's.
    pub by: String,
}

/// An answer to a message received, as the Inbox tells it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    /// The message it answers, by its ID in `emails`.
    pub email_id: u64,
    /// Who wrote it: see [`Author::by`].
    pub by: String,
    /// When it was queued, in seconds since the Unix epoch.
    pub at: i64,
}

/// Where a message to send is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutgoingState {
    /// It waits for its next attempt.
    Queued,
    /// The receiving server took it.
    Sent,
    /// The receiving server refused it for good, or oxploy gave up.
    Failed,
}

impl OutgoingState {
    fn as_str(self) -> &'static str {
        match self {
            OutgoingState::Queued => "queued",
            OutgoingState::Sent => "sent",
            OutgoingState::Failed => "failed",
        }
    }

    fn parse(text: &str) -> OutgoingState {
        match text {
            "sent" => OutgoingState::Sent,
            "failed" => OutgoingState::Failed,
            _ => OutgoingState::Queued,
        }
    }
}

/// How an attempt to deliver a message went, as [`MailStore::record`] keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempted {
    /// Where the message is now.
    pub state: OutgoingState,
    /// When to try next, while it stays queued.
    pub next_attempt_at: i64,
    /// What the receiving server said, or why it could not be reached.
    pub reply: String,
    /// The server that took it, or the last one tried.
    pub mx: String,
    pub tls: Option<String>,
}

/// Where the messages are kept.
#[derive(Clone, Debug)]
pub struct MailStore {
    path: PathBuf,
}

impl MailStore {
    /// `mail.db` in oxploy's data folder.
    pub fn in_data_dir() -> MailStore {
        MailStore::at(data_dir().join("mail.db"))
    }

    /// The database at `path`, created when first written.
    pub fn at(path: PathBuf) -> MailStore {
        MailStore { path }
    }

    /// Keeps a message, and returns its ID once it is on disk.
    pub async fn keep(&self, email: Email) -> Result<u64, String> {
        self.run(move |connection| {
            connection.execute(
                "INSERT INTO emails (received_at, peer, helo, mail_from, rcpt_to, message, delivered_to, spam)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    email.received_at,
                    email.peer,
                    email.helo,
                    email.mail_from,
                    email.rcpt_to.join("\n"),
                    email.message,
                    email.delivered_to.join("\n"),
                    email.spam,
                ],
            )?;
            Ok(connection.last_insert_rowid() as u64)
        })
        .await
    }

    /// The latest `count` messages, the newest first, each with its ID.
    pub async fn latest(&self, count: usize) -> Result<Vec<(u64, Email)>, String> {
        self.run(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {COLUMNS} FROM emails ORDER BY id DESC LIMIT ?1"
            ))?;
            let rows = statement.query_map([count as i64], email)?;
            rows.collect()
        })
        .await
    }

    /// The latest `count` messages to an address at one of `domains`, the newest first,
    /// each with its ID.
    pub async fn latest_to(
        &self,
        domains: Vec<String>,
        count: usize,
    ) -> Result<Vec<(u64, Email)>, String> {
        self.run(move |connection| {
            // The recipients are a few addresses a message, so they are read first, and
            // only the messages to the domains after.
            let mut ids = Vec::new();
            let mut recipients =
                connection.prepare("SELECT id, rcpt_to FROM emails ORDER BY id DESC")?;
            let mut rows = recipients.query([])?;
            while ids.len() < count
                && let Some(row) = rows.next()?
            {
                let to: String = row.get(1)?;
                if to.lines().any(|address| at_one_of(address, &domains)) {
                    ids.push(row.get::<_, i64>(0)?);
                }
            }
            let mut message =
                connection.prepare(&format!("SELECT {COLUMNS} FROM emails WHERE id = ?1"))?;
            ids.into_iter()
                .map(|id| message.query_row([id], email))
                .collect()
        })
        .await
    }

    /// The latest `count` messages in `folder` of the inbox at `address`, the newest
    /// first, each with its ID, as [`inbox_ids`](Self::inbox_ids) counts them.
    #[cfg(test)]
    pub async fn latest_for(&self, address: String, folder: Folder, count: usize) -> Result<Vec<(u64, Email)>, String> {
        let ids = self.inbox_ids(vec![address], folder).await?.remove(0);
        self.emails(ids.into_iter().take(count).collect()).await
    }

    /// Queues `message` from `mail_from` to each of `rcpt_to`, to be sent at once, and
    /// returns the ID of each row once they are on disk.
    pub async fn queue(
        &self,
        mail_from: String,
        rcpt_to: Vec<String>,
        message: Vec<u8>,
        queued_at: i64,
    ) -> Result<Vec<u64>, String> {
        self.queue_by(mail_from, rcpt_to, message, queued_at, Author::default()).await
    }

    /// Queues `message` as [`queue`](Self::queue) does, written by `author`.
    pub async fn queue_by(
        &self,
        mail_from: String,
        rcpt_to: Vec<String>,
        message: Vec<u8>,
        queued_at: i64,
        author: Author,
    ) -> Result<Vec<u64>, String> {
        self.run(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let mut ids = Vec::new();
            let answers = author.answers.map(|id| id as i64);
            for recipient in rcpt_to {
                transaction.execute(
                    "INSERT INTO outgoing (queued_at, mail_from, rcpt_to, message, state, attempts,
                         next_attempt_at, reply, mx, token, answers, sent_by)
                     VALUES (?1, ?2, ?3, ?4, 'queued', 0, ?1, '', '', ?5, ?6, ?7)",
                    params![queued_at, mail_from, recipient, message, super::bounce::new_token(), answers, author.by],
                )?;
                ids.push(transaction.last_insert_rowid() as u64);
            }
            transaction.commit()?;
            Ok(ids)
        })
        .await
    }

    /// Queues `message`, a copy of the message of `copy_of` in `emails`, from the inbox at
    /// `mail_from` to `rcpt_to`, one of its members, with `token` for its return path and
    /// the address replies come back to. Returns its ID once it is on disk.
    pub async fn queue_copy(
        &self,
        mail_from: String,
        rcpt_to: String,
        message: Vec<u8>,
        token: String,
        copy_of: u64,
        queued_at: i64,
    ) -> Result<u64, String> {
        self.run(move |connection| {
            connection.execute(
                "INSERT INTO outgoing (queued_at, mail_from, rcpt_to, message, state, attempts,
                     next_attempt_at, reply, mx, token, copy_of)
                 VALUES (?1, ?2, ?3, ?4, 'queued', 0, ?1, '', '', ?5, ?6)",
                params![queued_at, mail_from, rcpt_to, message, token, copy_of as i64],
            )?;
            Ok(connection.last_insert_rowid() as u64)
        })
        .await
    }

    /// Takes up to `count` queued messages whose time came at `now`, the longest waiting
    /// first, and puts their next attempt `lease` seconds away meanwhile. Should oxploy
    /// stop while sending one, it is sent again then.
    pub async fn take_due(
        &self,
        now: i64,
        lease: i64,
        count: usize,
    ) -> Result<Vec<(u64, Outgoing)>, String> {
        self.run(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let due: Vec<(u64, Outgoing)> = {
                let mut statement = transaction.prepare(&format!(
                    "SELECT {OUTGOING} FROM outgoing
                     WHERE state = 'queued' AND next_attempt_at <= ?1
                     ORDER BY next_attempt_at, id LIMIT ?2"
                ))?;
                let rows = statement.query_map(params![now, count as i64], outgoing)?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (id, _) in &due {
                transaction.execute(
                    "UPDATE outgoing SET next_attempt_at = ?1 WHERE id = ?2",
                    params![now + lease, *id as i64],
                )?;
            }
            transaction.commit()?;
            Ok(due)
        })
        .await
    }

    /// When the next queued message is due, if any is queued.
    pub async fn next_due(&self) -> Result<Option<i64>, String> {
        self.run(|connection| {
            connection.query_row(
                "SELECT MIN(next_attempt_at) FROM outgoing WHERE state = 'queued'",
                [],
                |row| row.get(0),
            )
        })
        .await
    }

    /// Keeps how an attempt to deliver the message of `id` went, at `now`.
    pub async fn record(&self, id: u64, attempted: Attempted, now: i64) -> Result<(), String> {
        self.run(move |connection| {
            let finished_at = (attempted.state != OutgoingState::Queued).then_some(now);
            connection.execute(
                "UPDATE outgoing SET state = ?1, attempts = attempts + 1, next_attempt_at = ?2,
                     finished_at = ?3, reply = ?4, mx = ?5, tls = ?6
                 WHERE id = ?7",
                params![
                    attempted.state.as_str(),
                    attempted.next_attempt_at,
                    finished_at,
                    attempted.reply,
                    attempted.mx,
                    attempted.tls,
                    id as i64,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// The latest `count` messages queued, the newest first, each with its ID.
    pub async fn latest_sent(&self, count: usize) -> Result<Vec<(u64, Outgoing)>, String> {
        self.run(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {OUTGOING} FROM outgoing ORDER BY id DESC LIMIT ?1"
            ))?;
            let rows = statement.query_map([count as i64], outgoing)?;
            rows.collect()
        })
        .await
    }

    /// The latest `count` messages queued from an address at one of `domains`, the
    /// newest first, each with its ID.
    pub async fn latest_sent_from(
        &self,
        domains: Vec<String>,
        count: usize,
    ) -> Result<Vec<(u64, Outgoing)>, String> {
        self.run(move |connection| {
            let mut ids = Vec::new();
            let mut senders =
                connection.prepare("SELECT id, mail_from FROM outgoing ORDER BY id DESC")?;
            let mut rows = senders.query([])?;
            while ids.len() < count
                && let Some(row) = rows.next()?
            {
                let from: String = row.get(1)?;
                if at_one_of(&from, &domains) {
                    ids.push(row.get::<_, i64>(0)?);
                }
            }
            let mut message =
                connection.prepare(&format!("SELECT {OUTGOING} FROM outgoing WHERE id = ?1"))?;
            ids.into_iter()
                .map(|id| message.query_row([id], outgoing))
                .collect()
        })
        .await
    }

    /// The message of `id`, if it went to the inbox at `address`, as
    /// [`latest_for`](Self::latest_for) counts it.
    pub async fn one_for(&self, address: String, id: u64) -> Result<Option<Email>, String> {
        self.run(move |connection| {
            let mut statement =
                connection.prepare(&format!("SELECT {COLUMNS} FROM emails WHERE id = ?1"))?;
            let found = statement
                .query_map([id as i64], email)?
                .next()
                .transpose()?
                .map(|(_, email)| email);
            Ok(found.filter(|email| {
                let inboxes = if email.delivered_to.is_empty() { &email.rcpt_to } else { &email.delivered_to };
                inboxes.iter().any(|inbox| same_address(inbox, &address))
            }))
        })
        .await
    }

    /// Marks the message of `id` as spam, saying why, or as not spam with `None`, if it
    /// went to the inbox at `address`, as [`latest_for`](Self::latest_for) counts it.
    /// Returns whether it did.
    pub async fn set_spam(&self, address: String, id: u64, spam: Option<String>) -> Result<bool, String> {
        self.run(move |connection| {
            let inboxes = connection
                .query_row(
                    "SELECT rcpt_to, delivered_to FROM emails WHERE id = ?1",
                    [id as i64],
                    |row| {
                        let (to, delivered): (String, String) = (row.get(0)?, row.get(1)?);
                        Ok(if delivered.is_empty() { to } else { delivered })
                    },
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })?;
            if !inboxes.is_some_and(|inboxes| inboxes.lines().any(|inbox| same_address(inbox, &address))) {
                return Ok(false);
            }
            connection.execute("UPDATE emails SET spam = ?2 WHERE id = ?1", params![id as i64, spam])?;
            Ok(true)
        })
        .await
    }

    /// The IDs of the messages in `folder` of each inbox of `addresses`, in their order,
    /// the newest first. A message kept before oxploy said which inboxes it went to counts
    /// when one of its recipients is the inbox's address.
    pub async fn inbox_ids(&self, addresses: Vec<String>, folder: Folder) -> Result<Vec<Vec<u64>>, String> {
        self.run(move |connection| {
            let spam = match folder {
                Folder::Inbox => "spam IS NULL",
                Folder::Spam => "spam IS NOT NULL",
            };
            let mut found = vec![Vec::new(); addresses.len()];
            let mut recipients = connection.prepare(&format!(
                "SELECT id, rcpt_to, delivered_to FROM emails WHERE {spam} ORDER BY id DESC"
            ))?;
            let mut rows = recipients.query([])?;
            while let Some(row) = rows.next()? {
                let to: String = row.get(1)?;
                let delivered: String = row.get(2)?;
                let inboxes = if delivered.is_empty() { to } else { delivered };
                for (index, address) in addresses.iter().enumerate() {
                    if inboxes.lines().any(|inbox| same_address(inbox, address)) {
                        found[index].push(row.get::<_, i64>(0)? as u64);
                    }
                }
            }
            Ok(found)
        })
        .await
    }

    /// The messages of `ids`, in their order, each with its ID. One gone is left out.
    pub async fn emails(&self, ids: Vec<u64>) -> Result<Vec<(u64, Email)>, String> {
        self.run(move |connection| {
            let mut statement = connection.prepare(&format!("SELECT {COLUMNS} FROM emails WHERE id = ?1"))?;
            let mut found = Vec::new();
            for id in ids {
                if let Some(email) = statement.query_map([id as i64], email)?.next().transpose()? {
                    found.push(email);
                }
            }
            Ok(found)
        })
        .await
    }

    /// The IDs of the messages the person of `user_id` read.
    pub async fn read_by(&self, user_id: u64) -> Result<std::collections::HashSet<u64>, String> {
        self.run(move |connection| {
            let mut statement = connection.prepare("SELECT email_id FROM reads WHERE user_id = ?1")?;
            let ids = statement.query_map([user_id as i64], |row| Ok(row.get::<_, i64>(0)? as u64))?;
            ids.collect()
        })
        .await
    }

    /// Notes that the person of `user_id` read the message of `email_id` at `at`, unless
    /// they had already.
    pub async fn mark_read(&self, email_id: u64, user_id: u64, at: i64) -> Result<(), String> {
        self.run(move |connection| {
            connection.execute(
                "INSERT OR IGNORE INTO reads (email_id, user_id, read_at) VALUES (?1, ?2, ?3)",
                params![email_id as i64, user_id as i64, at],
            )?;
            Ok(())
        })
        .await
    }

    /// Marks the message of `email_id` unread for the person of `user_id`.
    pub async fn mark_unread(&self, email_id: u64, user_id: u64) -> Result<(), String> {
        self.run(move |connection| {
            connection.execute(
                "DELETE FROM reads WHERE email_id = ?1 AND user_id = ?2",
                params![email_id as i64, user_id as i64],
            )?;
            Ok(())
        })
        .await
    }

    /// Who read the message of `email_id`, by user ID, with when, the first first.
    pub async fn readers(&self, email_id: u64) -> Result<Vec<(u64, i64)>, String> {
        self.run(move |connection| {
            let mut statement =
                connection.prepare("SELECT user_id, read_at FROM reads WHERE email_id = ?1 ORDER BY read_at")?;
            let readers = statement.query_map([email_id as i64], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)))?;
            readers.collect()
        })
        .await
    }

    /// The answers to the messages of `ids`, each once for all its recipients, the
    /// oldest first.
    pub async fn answers_to(&self, ids: Vec<u64>) -> Result<Vec<Answered>, String> {
        self.run(move |connection| {
            let mut statement = connection.prepare(
                "SELECT DISTINCT answers, sent_by, queued_at FROM outgoing WHERE answers = ?1 ORDER BY queued_at",
            )?;
            let mut found = Vec::new();
            for id in ids {
                let rows = statement.query_map([id as i64], |row| {
                    Ok(Answered {
                        email_id: row.get::<_, i64>(0)? as u64,
                        by: row.get(1)?,
                        at: row.get(2)?,
                    })
                })?;
                for row in rows {
                    found.push(row?);
                }
            }
            Ok(found)
        })
        .await
    }

    /// The `count` messages queued from `address` after the first `skip`, a row for each
    /// recipient, the newest first, each with its ID, without the copies of what it
    /// received for its members, and how many rows there are in all.
    pub async fn sent_page_by(
        &self,
        address: String,
        skip: usize,
        count: usize,
    ) -> Result<(Vec<(u64, Outgoing)>, usize), String> {
        self.run(move |connection| {
            let total: i64 = connection.query_row(
                "SELECT COUNT(*) FROM outgoing WHERE mail_from = ?1 COLLATE NOCASE AND copy_of IS NULL",
                [&address],
                |row| row.get(0),
            )?;
            let mut statement = connection.prepare(&format!(
                "SELECT {OUTGOING} FROM outgoing WHERE mail_from = ?1 COLLATE NOCASE AND copy_of IS NULL
                 ORDER BY id DESC LIMIT ?2 OFFSET ?3"
            ))?;
            let rows = statement.query_map(params![address, count as i64, skip as i64], outgoing)?;
            Ok((rows.collect::<rusqlite::Result<_>>()?, total as usize))
        })
        .await
    }

    /// The rows queued from `address` with the one of `id`: the same message, a row for
    /// each recipient, the first first. Empty when `address` did not send it, or it is a
    /// copy for a member.
    pub async fn sent_group(&self, address: String, id: u64) -> Result<Vec<(u64, Outgoing)>, String> {
        self.run(move |connection| {
            let mut one = connection.prepare(&format!(
                "SELECT {OUTGOING} FROM outgoing WHERE id = ?1 AND mail_from = ?2 COLLATE NOCASE AND copy_of IS NULL"
            ))?;
            let Some((_, first)) = one.query_map(params![id as i64, address], outgoing)?.next().transpose()? else {
                return Ok(Vec::new());
            };
            let mut together = connection.prepare(&format!(
                "SELECT {OUTGOING} FROM outgoing
                 WHERE mail_from = ?1 COLLATE NOCASE AND queued_at = ?2 AND message = ?3 AND copy_of IS NULL ORDER BY id"
            ))?;
            let rows = together.query_map(params![address, first.queued_at, first.message], outgoing)?;
            rows.collect()
        })
        .await
    }

    /// The message to send whose return path holds `token`, with its ID, if any.
    pub async fn by_token(&self, token: String) -> Result<Option<(u64, Outgoing)>, String> {
        self.run(move |connection| {
            let mut statement =
                connection.prepare(&format!("SELECT {OUTGOING} FROM outgoing WHERE token = ?1 AND token != ''"))?;
            statement.query_map([token], outgoing)?.next().transpose()
        })
        .await
    }

    /// Marks the message to send of `id` as failed for good at `now`, as `mx` answered
    /// `reply`, after a notice came back that it was not delivered. Returns whether it
    /// was not failed already.
    pub async fn fail(&self, id: u64, reply: String, mx: String, now: i64) -> Result<bool, String> {
        self.run(move |connection| {
            let changed = connection.execute(
                "UPDATE outgoing SET state = 'failed', finished_at = ?2, next_attempt_at = ?2, reply = ?3, mx = ?4
                 WHERE id = ?1 AND state != 'failed'",
                params![id as i64, now, reply, mx],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// The ID of the last message looked at for DMARC reports, 0 before the first look.
    pub async fn dmarc_read_up_to(&self) -> Result<u64, String> {
        self.run(|connection| {
            let up_to: Option<i64> = connection
                .query_row("SELECT up_to FROM dmarc_read WHERE id = 1", [], |row| row.get(0))
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })?;
            Ok(up_to.unwrap_or_default() as u64)
        })
        .await
    }

    /// Notes that the messages up to the one of `id` were looked at for DMARC reports.
    pub async fn set_dmarc_read_up_to(&self, id: u64) -> Result<(), String> {
        self.run(move |connection| {
            connection.execute(
                "INSERT INTO dmarc_read (id, up_to) VALUES (1, ?1) ON CONFLICT (id) DO UPDATE SET up_to = excluded.up_to",
                [id as i64],
            )?;
            Ok(())
        })
        .await
    }

    /// Up to `count` messages kept after the one of `after`, the first first, each with
    /// its ID.
    pub async fn emails_after(&self, after: u64, count: usize) -> Result<Vec<(u64, Email)>, String> {
        self.run(move |connection| {
            let mut statement =
                connection.prepare(&format!("SELECT {COLUMNS} FROM emails WHERE id > ?1 ORDER BY id LIMIT ?2"))?;
            let rows = statement.query_map(params![after as i64, count as i64], email)?;
            rows.collect()
        })
        .await
    }

    /// Keeps the DMARC report `feedback`, which came in the message of `email_id` from
    /// `reporter`, unless `reporter` sent it already. Returns whether it was new.
    pub async fn keep_report(&self, email_id: u64, reporter: String, feedback: Feedback) -> Result<bool, String> {
        self.run(move |connection| {
            let transaction = connection.unchecked_transaction()?;
            let added = transaction.execute(
                "INSERT OR IGNORE INTO dmarc_reports
                     (email_id, reporter, org_name, report_id, domain, policy, begin_at, end_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    email_id as i64,
                    reporter,
                    feedback.org_name,
                    feedback.report_id,
                    feedback.domain,
                    feedback.policy,
                    feedback.begin,
                    feedback.end,
                ],
            )?;
            if added == 0 {
                return Ok(false);
            }
            let report = transaction.last_insert_rowid();
            {
                let mut row = transaction.prepare(
                    "INSERT INTO dmarc_rows (report, source_ip, count, disposition, dkim, spf, header_from, checks)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                for record in &feedback.records {
                    let checks: Vec<String> = record
                        .checks
                        .iter()
                        .map(|check| [&check.method, &check.result, &check.domain, &check.selector].map(|value| value.replace('\t', " ")).join("\t"))
                        .collect();
                    row.execute(params![
                        report,
                        record.source_ip,
                        record.count.min(i64::MAX as u64) as i64,
                        record.disposition,
                        record.dkim,
                        record.spf,
                        record.header_from,
                        checks.join("\n"),
                    ])?;
                }
            }
            transaction.commit()?;
            Ok(true)
        })
        .await
    }

    /// The DMARC reports about `domain` whose time ends at `since` or after, the newest
    /// first.
    pub async fn reports_about(&self, domain: String, since: i64) -> Result<Vec<Report>, String> {
        self.run(move |connection| {
            let mut reports = connection.prepare(
                "SELECT id, email_id, reporter, org_name, report_id, domain, policy, begin_at, end_at
                 FROM dmarc_reports WHERE domain = ?1 AND end_at >= ?2 ORDER BY begin_at DESC, id DESC",
            )?;
            let mut rows = connection.prepare(
                "SELECT source_ip, count, disposition, dkim, spf, header_from, checks
                 FROM dmarc_rows WHERE report = ?1 ORDER BY rowid",
            )?;
            let found = reports.query_map(params![domain, since], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    Report {
                        email_id: row.get::<_, i64>(1)? as u64,
                        reporter: row.get(2)?,
                        feedback: Feedback {
                            org_name: row.get(3)?,
                            report_id: row.get(4)?,
                            domain: row.get(5)?,
                            policy: row.get(6)?,
                            begin: row.get(7)?,
                            end: row.get(8)?,
                            records: Vec::new(),
                        },
                    },
                ))
            })?;
            let mut kept = Vec::new();
            for found in found {
                let (id, mut report) = found?;
                let records = rows.query_map([id], |row| {
                    let checks: String = row.get(6)?;
                    Ok(Record {
                        source_ip: row.get(0)?,
                        count: row.get::<_, i64>(1)?.max(0) as u64,
                        disposition: row.get(2)?,
                        dkim: row.get(3)?,
                        spf: row.get(4)?,
                        header_from: row.get(5)?,
                        checks: checks
                            .lines()
                            .map(|line| {
                                let mut values = line.split('\t').map(str::to_owned);
                                let mut next = || values.next().unwrap_or_default();
                                Check { method: next(), result: next(), domain: next(), selector: next() }
                            })
                            .collect(),
                    })
                })?;
                report.feedback.records = records.collect::<rusqlite::Result<_>>()?;
                kept.push(report);
            }
            Ok(kept)
        })
        .await
    }

    /// Runs `work` on a connection, off the async threads, since SQLite blocks.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || work(&connect(&path)?))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

/// The columns [`email`] reads, in its order.
const COLUMNS: &str = "id, received_at, peer, helo, mail_from, rcpt_to, message, delivered_to, spam";

/// A message with its ID, from a row of [`COLUMNS`].
fn email(row: &rusqlite::Row) -> rusqlite::Result<(u64, Email)> {
    Ok((
        row.get::<_, i64>(0)? as u64,
        Email {
            received_at: row.get(1)?,
            peer: row.get(2)?,
            helo: row.get(3)?,
            mail_from: row.get(4)?,
            rcpt_to: row
                .get::<_, String>(5)?
                .lines()
                .map(str::to_owned)
                .collect(),
            message: row.get(6)?,
            delivered_to: row
                .get::<_, String>(7)?
                .lines()
                .map(str::to_owned)
                .collect(),
            spam: row.get(8)?,
        },
    ))
}

/// The columns [`outgoing`] reads, in its order.
const OUTGOING: &str = "id, queued_at, mail_from, rcpt_to, message, state, attempts,
    next_attempt_at, finished_at, reply, mx, tls, token, copy_of, answers, sent_by";

/// A message to send with its ID, from a row of [`OUTGOING`].
fn outgoing(row: &rusqlite::Row) -> rusqlite::Result<(u64, Outgoing)> {
    Ok((
        row.get::<_, i64>(0)? as u64,
        Outgoing {
            queued_at: row.get(1)?,
            mail_from: row.get(2)?,
            rcpt_to: row.get(3)?,
            message: row.get(4)?,
            state: OutgoingState::parse(&row.get::<_, String>(5)?),
            attempts: row.get(6)?,
            next_attempt_at: row.get(7)?,
            finished_at: row.get(8)?,
            reply: row.get(9)?,
            mx: row.get(10)?,
            tls: row.get(11)?,
            token: row.get(12)?,
            copy_of: row.get::<_, Option<i64>>(13)?.map(|id| id as u64),
            answers: row.get::<_, Option<i64>>(14)?.map(|id| id as u64),
            sent_by: row.get(15)?,
        },
    ))
}

/// Whether `address` is at one of `domains`, whatever their case.
fn at_one_of(address: &str, domains: &[String]) -> bool {
    address.rsplit_once('@').is_some_and(|(_, domain)| {
        let domain = domain.trim_end_matches('.');
        domains
            .iter()
            .any(|wanted| wanted.eq_ignore_ascii_case(domain))
    })
}

/// Whether `to`, as a sending server named it, is `address`, however its letters or a
/// dot ending its domain are written.
fn same_address(to: &str, address: &str) -> bool {
    to.trim().trim_end_matches('.').eq_ignore_ascii_case(address)
}

/// Opens the database, creating it and its table the first time.
fn connect(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(folder) = path.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    // Set before the table is first made, it lets deleting messages give the space back.
    connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    // Reading does not wait on writing.
    connection.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
    // A write is on the disk before it returns, since the 250 that follows is a promise.
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.execute_batch(SCHEMA)?;
    // A database made before oxploy kept the inboxes a message went to, whether it is
    // spam, the code of a return path, what a copy is of, or what an answer answers and
    // who wrote it, gets the column.
    for (table, column, kind) in [
        ("emails", "delivered_to", "TEXT NOT NULL DEFAULT ''"),
        ("emails", "spam", "TEXT"),
        ("outgoing", "token", "TEXT NOT NULL DEFAULT ''"),
        ("outgoing", "copy_of", "INTEGER"),
        ("outgoing", "answers", "INTEGER"),
        ("outgoing", "sent_by", "TEXT NOT NULL DEFAULT ''"),
    ] {
        let has = connection
            .prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"))?
            .exists([column])?;
        if !has {
            connection.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS outgoing_token ON outgoing (token);
         CREATE INDEX IF NOT EXISTS outgoing_answers ON outgoing (answers);",
    )?;
    Ok(connection)
}

/// A database of a test's own, deleted when it is dropped.
#[cfg(test)]
pub struct TestStore {
    pub store: MailStore,
    path: PathBuf,
}

#[cfg(test)]
impl TestStore {
    pub fn new() -> TestStore {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "oxploy-test-mail-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        TestStore {
            store: MailStore::at(path.clone()),
            path,
        }
    }
}

#[cfg(test)]
impl Drop for TestStore {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email(subject: &str) -> Email {
        Email {
            received_at: 1_764_590_400,
            peer: "192.0.2.1".to_owned(),
            helo: "sender.example".to_owned(),
            mail_from: "ana@sender.example".to_owned(),
            rcpt_to: vec!["oi@example.com".to_owned(), "vendas@example.com".to_owned()],
            message: format!("Subject: {subject}\r\n\r\nHi\r\n").into_bytes(),
            delivered_to: Vec::new(),
            spam: None,
        }
    }

    #[tokio::test]
    async fn each_person_reads_on_their_own_and_sees_who_answered() {
        let test = TestStore::new();
        let to_oi = |subject: &str| Email {
            delivered_to: vec!["oi@example.com".to_owned()],
            ..email(subject)
        };
        let first = test.store.keep(to_oi("One")).await.unwrap();
        let second = test.store.keep(to_oi("Two")).await.unwrap();
        let ids = test
            .store
            .inbox_ids(vec!["oi@example.com".to_owned(), "vendas@example.com".to_owned()], Folder::Inbox)
            .await
            .unwrap();
        assert_eq!(ids, [vec![second, first], vec![]]);

        test.store.mark_read(first, 7, 100).await.unwrap();
        test.store.mark_read(first, 7, 200).await.unwrap();
        test.store.mark_read(first, 8, 150).await.unwrap();
        assert_eq!(test.store.read_by(7).await.unwrap(), std::collections::HashSet::from([first]));
        assert_eq!(test.store.readers(first).await.unwrap(), [(7, 100), (8, 150)], "once each, when first read");
        test.store.mark_unread(first, 7).await.unwrap();
        assert!(test.store.read_by(7).await.unwrap().is_empty());
        assert_eq!(test.store.readers(first).await.unwrap(), [(8, 150)], "unread for 7 alone");

        let author = Author {
            answers: Some(first),
            by: "vitor@example.com".to_owned(),
        };
        let everyone = vec!["ana@example.net".to_owned(), "bia@example.net".to_owned()];
        test.store.queue_by("oi@example.com".to_owned(), everyone, b"Re: One".to_vec(), 300, author).await.unwrap();
        let answered = test.store.answers_to(vec![first, second]).await.unwrap();
        let once = Answered {
            email_id: first,
            by: "vitor@example.com".to_owned(),
            at: 300,
        };
        assert_eq!(answered, [once], "once for all its recipients");

        let (rows, total) = test.store.sent_page_by("OI@example.com".to_owned(), 0, 1).await.unwrap();
        assert_eq!((rows.len(), total), (1, 2));
        assert_eq!(test.store.sent_group("oi@example.com".to_owned(), rows[0].0).await.unwrap().len(), 2);
        assert!(test.store.sent_group("vendas@example.com".to_owned(), rows[0].0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_message_is_listed_in_the_inboxes_it_went_to() {
        let test = TestStore::new();
        // Caught by oi@'s catch-all, and one kept before oxploy said where it went.
        let caught = test
            .store
            .keep(Email {
                rcpt_to: vec!["nobody@example.com".to_owned()],
                delivered_to: vec!["oi@example.com".to_owned()],
                ..email("Caught")
            })
            .await
            .unwrap();
        let older = test.store.keep(email("Older")).await.unwrap();
        let ids = async |address: &str| {
            test.store
                .latest_for(address.to_owned(), Folder::Inbox, 10)
                .await
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("oi@example.com").await, [older, caught]);
        assert_eq!(ids("nobody@example.com").await, Vec::<u64>::new());
        assert_eq!(ids("vendas@example.com").await, [older]);
    }

    #[tokio::test]
    async fn spam_shows_apart_in_the_inboxes_it_went_to() {
        let test = TestStore::new();
        let first = test.store.keep(email("First")).await.unwrap();
        let second = test.store.keep(email("Second")).await.unwrap();
        let ids = async |address: &str, folder: Folder| {
            test.store
                .latest_for(address.to_owned(), folder, 10)
                .await
                .unwrap()
                .into_iter()
                .map(|(id, email)| (id, email.spam))
                .collect::<Vec<_>>()
        };

        let why = Some("Marked as spam by Ana".to_owned());
        assert!(test.store.set_spam("oi@example.com".to_owned(), first, why.clone()).await.unwrap());
        assert_eq!(ids("oi@example.com", Folder::Inbox).await, [(second, None)]);
        assert_eq!(ids("oi@example.com", Folder::Spam).await, [(first, why.clone())]);
        // The message is spam in every inbox it went to.
        assert_eq!(ids("vendas@example.com", Folder::Spam).await, [(first, why)]);

        // Only for an inbox it went to, and only a message that exists.
        assert!(!test.store.set_spam("other@example.com".to_owned(), second, Some("No".to_owned())).await.unwrap());
        assert!(!test.store.set_spam("oi@example.com".to_owned(), 999, Some("No".to_owned())).await.unwrap());
        assert_eq!(ids("oi@example.com", Folder::Spam).await.len(), 1);

        assert!(test.store.set_spam("vendas@example.com".to_owned(), first, None).await.unwrap());
        assert_eq!(ids("oi@example.com", Folder::Inbox).await, [(second, None), (first, None)]);
        assert!(ids("oi@example.com", Folder::Spam).await.is_empty());
    }

    #[test]
    fn a_database_made_before_inboxes_were_kept_gets_their_column() {
        let path = std::env::temp_dir().join(format!("oxploy-test-mail-old-{}.db", std::process::id()));
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE emails (id INTEGER PRIMARY KEY AUTOINCREMENT, received_at INTEGER NOT NULL, peer TEXT NOT NULL, helo TEXT NOT NULL, mail_from TEXT NOT NULL, rcpt_to TEXT NOT NULL, message BLOB NOT NULL);
             INSERT INTO emails (received_at, peer, helo, mail_from, rcpt_to, message) VALUES (1, 'p', 'h', 'f', 'oi@example.com', x'00');",
        )
        .unwrap();
        drop(old);
        let connection = connect(&path).unwrap();
        let (delivered, spam): (String, Option<String>) = connection
            .query_row("SELECT delivered_to, spam FROM emails", [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!((delivered.as_str(), spam), ("", None));
        drop(connection);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn a_database_made_before_return_paths_gets_their_column() {
        let path = std::env::temp_dir().join(format!("oxploy-test-mail-old-outgoing-{}.db", std::process::id()));
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE outgoing (id INTEGER PRIMARY KEY AUTOINCREMENT, queued_at INTEGER NOT NULL, mail_from TEXT NOT NULL, rcpt_to TEXT NOT NULL, message BLOB NOT NULL, state TEXT NOT NULL, attempts INTEGER NOT NULL, next_attempt_at INTEGER NOT NULL, finished_at INTEGER, reply TEXT NOT NULL, mx TEXT NOT NULL, tls TEXT);
             INSERT INTO outgoing (queued_at, mail_from, rcpt_to, message, state, attempts, next_attempt_at, reply, mx) VALUES (1, 'oi@example.com', 'ana@example.net', x'00', 'sent', 1, 1, '250 OK', 'mx');",
        )
        .unwrap();
        drop(old);
        let connection = connect(&path).unwrap();
        let token: String = connection.query_row("SELECT token FROM outgoing", [], |row| row.get(0)).unwrap();
        assert_eq!(token, "");
        drop(connection);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn a_message_sent_is_found_by_its_return_path_and_failed_once() {
        let test = TestStore::new();
        let ids = test
            .store
            .queue("oi@example.com".to_owned(), vec!["ana@example.net".to_owned(), "bia@example.net".to_owned()], b"Hi".to_vec(), 10)
            .await
            .unwrap();
        let sent = test.store.latest_sent(10).await.unwrap();
        let (tokens, ids_found): (Vec<String>, Vec<u64>) = sent.iter().map(|(id, row)| (row.token.clone(), *id)).unzip();
        assert_ne!(tokens[0], tokens[1], "a code for each recipient");
        let (id, found) = test.store.by_token(tokens[1].clone()).await.unwrap().unwrap();
        assert_eq!((id, found.rcpt_to.as_str()), (ids_found[1], "ana@example.net"));
        assert!(ids.contains(&id));
        assert_eq!(test.store.by_token(String::new()).await.unwrap(), None, "no code finds nothing");

        assert!(test.store.fail(id, "550 5.1.1 Gone".to_owned(), "mx.example.net".to_owned(), 20).await.unwrap());
        assert!(!test.store.fail(id, "550 again".to_owned(), String::new(), 30).await.unwrap(), "once");
        let (_, failed) = test.store.by_token(tokens[1].clone()).await.unwrap().unwrap();
        assert_eq!((failed.state, failed.reply.as_str(), failed.finished_at), (OutgoingState::Failed, "550 5.1.1 Gone", Some(20)));
    }

    #[tokio::test]
    async fn messages_are_kept_and_listed_the_newest_first() {
        let test = TestStore::new();
        assert_eq!(test.store.latest(10).await.unwrap(), []);

        let first = test.store.keep(email("First")).await.unwrap();
        let second = test.store.keep(email("Second")).await.unwrap();
        assert!(second > first);

        assert_eq!(
            test.store.latest(10).await.unwrap(),
            [(second, email("Second")), (first, email("First"))]
        );
        assert_eq!(
            test.store.latest(1).await.unwrap(),
            [(second, email("Second"))]
        );
    }

    #[tokio::test]
    async fn the_messages_to_some_domains_are_listed_the_newest_first() {
        let test = TestStore::new();
        let to = |address: &str, subject: &str| Email {
            rcpt_to: vec![address.to_owned()],
            ..email(subject)
        };
        let first = test
            .store
            .keep(to("oi@Example.com", "First"))
            .await
            .unwrap();
        test.store
            .keep(to("oi@other.example", "Other"))
            .await
            .unwrap();
        let third = test
            .store
            .keep(to("sales@example.com", "Third"))
            .await
            .unwrap();

        let domains = vec!["example.com".to_owned()];
        let listed = test.store.latest_to(domains.clone(), 10).await.unwrap();
        assert_eq!(
            listed.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [third, first]
        );
        assert_eq!(test.store.latest_to(domains, 1).await.unwrap()[0].0, third);
        assert!(
            test.store
                .latest_to(Vec::new(), 10)
                .await
                .unwrap()
                .is_empty()
        );

        let for_oi = test.store.latest_for("oi@example.com".to_owned(), Folder::Inbox, 10).await.unwrap();
        assert_eq!(for_oi.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [first]);
    }

    #[tokio::test]
    async fn a_message_to_send_waits_its_turn() {
        let test = TestStore::new();
        let ids = test
            .store
            .queue(
                "oi@example.com".to_owned(),
                vec!["ana@example.net".to_owned(), "bob@example.org".to_owned()],
                b"Hi\r\n".to_vec(),
                100,
            )
            .await
            .unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(test.store.next_due().await.unwrap(), Some(100));

        // Taken once, a message is not taken again while it is being sent.
        let due = test.store.take_due(100, 3600, 1).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, ids[0]);
        assert_eq!(due[0].1.rcpt_to, "ana@example.net");
        let due = test.store.take_due(100, 3600, 10).await.unwrap();
        assert_eq!(due.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [ids[1]]);
        assert!(test.store.take_due(200, 3600, 10).await.unwrap().is_empty());

        let attempted = |state, next_attempt_at, reply: &str| Attempted {
            state,
            next_attempt_at,
            reply: reply.to_owned(),
            mx: "mx.example.net".to_owned(),
            tls: None,
        };
        test.store
            .record(ids[0], attempted(OutgoingState::Sent, 150, "250 OK"), 150)
            .await
            .unwrap();
        test.store
            .record(ids[1], attempted(OutgoingState::Queued, 450, "451 Later"), 150)
            .await
            .unwrap();
        assert_eq!(test.store.next_due().await.unwrap(), Some(450));

        let listed = test.store.latest_sent(10).await.unwrap();
        assert_eq!(listed[0].1.state, OutgoingState::Queued);
        assert_eq!(listed[0].1.attempts, 1);
        assert_eq!(listed[0].1.reply, "451 Later");
        assert_eq!(listed[0].1.finished_at, None);
        assert_eq!(listed[1].1.state, OutgoingState::Sent);
        assert_eq!(listed[1].1.finished_at, Some(150));
        assert_eq!(test.store.take_due(450, 3600, 10).await.unwrap().len(), 1);
    }
}
