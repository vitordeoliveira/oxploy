//! The addresses that do not exist, which oxploy sends nothing more to: a suppression list.
//!
//! Once a receiving server says an address does not exist, or its domain receives no
//! email (`5.1.x`, see [`bounce`](super::mail_server::bounce)), the address goes on the
//! list. Big providers watch how much of what a server sends bounces, since a sender who
//! bought a list of addresses hits many that are gone, and an address long gone may come
//! back as a spam trap, which only a sender who never cleans its list writes to. A full
//! mailbox, or a refusal by policy, which is about the sending server, goes on no list.
//!
//! An app's message skips the addresses on the list, and the panel asks before a person
//! writes to one. An address leaves it when someone takes it off, or once a message to it
//! is taken, which shows it exists again.
//!
//! Each entry keeps the organization whose message bounced. Whoever runs the server picks
//! whether an entry holds for the whole server, the default, since its address is the one
//! every organization's email goes out from, or for that organization alone.

use toasty::Db;

use super::email::Mailbox;
use super::mail_server::MailServer;
use super::project::now;

/// An address that did not exist when an organization last wrote to it.
#[derive(Clone, Debug, toasty::Model)]
pub struct Suppression {
    #[key]
    #[auto]
    pub id: u64,

    /// In lowercase, such as `bob@example.com`.
    #[index]
    pub address: String,

    /// The organization whose message bounced, or `None` for the mail server's own
    /// mailboxes.
    pub organization_id: Option<u64>,

    /// What the receiving server answered.
    pub reason: String,

    /// When it went on the list, in seconds since the Unix epoch.
    pub created_at: i64,
}

impl Suppression {
    /// Puts `address` on the list, as `reason` says it does not exist, for the
    /// organization of the mailbox `from` that wrote to it, unless it is on it for that
    /// organization already.
    pub async fn add(db: &Db, from: &str, address: &str, reason: &str) -> toasty::Result<()> {
        let organization_id = organization_of(db, from).await?;
        let address = address.trim().to_ascii_lowercase();
        let known = Suppression::filter_by_address(&address)
            .exec(&mut db.clone())
            .await?
            .into_iter()
            .any(|entry| entry.organization_id == organization_id);
        if !known {
            toasty::create!(Suppression {
                address,
                organization_id,
                reason: reason.to_owned(),
                created_at: now(),
            })
            .exec(&mut db.clone())
            .await?;
        }
        Ok(())
    }

    /// Takes `address` off the list everywhere: a message to it was taken, so it exists.
    pub async fn forget(db: &Db, address: &str) -> toasty::Result<()> {
        Suppression::filter_by_address(address.trim().to_ascii_lowercase())
            .delete()
            .exec(&mut db.clone())
            .await
    }

    /// Those of `addresses` on the list for what the mailbox `from` sends, as the mail
    /// server counts the list: for the whole server, or for its organization alone. Each
    /// address once, the oldest entry for it.
    pub async fn among(db: &Db, from: &str, addresses: &[String]) -> toasty::Result<Vec<Suppression>> {
        let per_organization = MailServer::get_in(db)
            .await?
            .is_some_and(|server| server.suppresses_per_organization());
        let organization_id = if per_organization { organization_of(db, from).await? } else { None };
        let mut found = Vec::new();
        for address in addresses {
            let address = address.trim().to_ascii_lowercase();
            let mut entries: Vec<Suppression> = Suppression::filter_by_address(&address)
                .exec(&mut db.clone())
                .await?
                .into_iter()
                .filter(|entry| !per_organization || entry.organization_id == organization_id)
                .collect();
            entries.sort_by_key(|entry| entry.created_at);
            if let Some(first) = entries.into_iter().next() {
                found.push(first);
            }
        }
        Ok(found)
    }

    /// Every entry, the newest first.
    pub async fn all_in(db: &Db) -> toasty::Result<Vec<Suppression>> {
        let mut entries = Suppression::all().exec(&mut db.clone()).await?;
        entries.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        Ok(entries)
    }

    /// The entries of the organization of `organization_id`, the newest first.
    pub async fn of_organization(db: &Db, organization_id: u64) -> toasty::Result<Vec<Suppression>> {
        Ok(Self::all_in(db)
            .await?
            .into_iter()
            .filter(|entry| entry.organization_id == Some(organization_id))
            .collect())
    }

    /// The entry of `id`, if any.
    pub async fn find(db: &Db, id: u64) -> toasty::Result<Option<Suppression>> {
        Suppression::filter_by_id(id).first().exec(&mut db.clone()).await
    }

    /// Takes the entry off the list.
    pub async fn remove(self, db: &Db) -> toasty::Result<()> {
        Suppression::filter_by_id(self.id).delete().exec(&mut db.clone()).await
    }
}

/// The organization of the mailbox at `address`, or `None` for one of the mail server's
/// own, or one gone since.
async fn organization_of(db: &Db, address: &str) -> toasty::Result<Option<u64>> {
    Ok(Mailbox::filter_by_address(address.trim().to_ascii_lowercase())
        .first()
        .exec(&mut db.clone())
        .await?
        .map(|mailbox| mailbox.organization_id))
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;
    use crate::features::email::EmailDomain;

    #[tokio::test]
    async fn a_gone_address_holds_for_the_server_or_its_organization_as_set() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let mut server = MailServer::turn_on(&cx, "mail.example.com").await.unwrap().unwrap();
        let ours = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        Mailbox::add(db, 1, ours.id, "sales").await.unwrap().unwrap();
        let theirs = EmailDomain::add(db, 2, "example.org").await.unwrap().unwrap();
        Mailbox::add(db, 2, theirs.id, "info").await.unwrap().unwrap();
        let gone = vec!["Bob@Example.net".to_owned(), "ana@example.net".to_owned()];
        let found = async |from: &str| {
            Suppression::among(db, from, &gone)
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.address)
                .collect::<Vec<_>>()
        };

        Suppression::add(db, "sales@example.com", "BOB@example.net", "550 5.1.1 Gone").await.unwrap();
        Suppression::add(db, "sales@example.com", "bob@example.net", "550 5.1.1 Again").await.unwrap();
        assert_eq!(Suppression::all_in(db).await.unwrap().len(), 1, "once per organization");

        // For the whole server at first, then for its organization alone.
        assert_eq!(found("info@example.org").await, ["bob@example.net"]);
        server.set_suppression_scope(db, true).await.unwrap();
        assert!(found("info@example.org").await.is_empty());
        assert_eq!(found("sales@example.com").await, ["bob@example.net"]);
        assert_eq!(Suppression::of_organization(db, 1).await.unwrap().len(), 1);
        assert!(Suppression::of_organization(db, 2).await.unwrap().is_empty());

        // A message to it taken takes it off.
        Suppression::forget(db, "bob@EXAMPLE.net").await.unwrap();
        assert!(found("sales@example.com").await.is_empty());
    }
}
