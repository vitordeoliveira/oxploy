//! The messages the mail server received, in `mail.db` in oxploy's data folder. It is a
//! SQLite database apart from oxploy's own: messages grow by megabytes while the panel's
//! database stays small, and writing one does not wait on the other.
//!
//! It holds a single table, of each message as it arrived with what the sending server
//! said of it. The format of a message has not changed in decades, so neither should it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, params};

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
    message BLOB NOT NULL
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
                "INSERT INTO emails (received_at, peer, helo, mail_from, rcpt_to, message)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    email.received_at,
                    email.peer,
                    email.helo,
                    email.mail_from,
                    email.rcpt_to.join("\n"),
                    email.message,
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
const COLUMNS: &str = "id, received_at, peer, helo, mail_from, rcpt_to, message";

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
        }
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
    }
}
