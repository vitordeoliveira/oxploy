//! An organization's email: the domains it receives email for, on this server's mail
//! server, and the mailboxes at each. Any of its projects may use them. The mail server
//! itself, the hostname other mail servers know it by and its DNS records, is the
//! server's: see [`mail_server`](super::mail_server).
//!
//! A mailbox is an address that receives email, such as `sales@example.com`. Its
//! members are people's addresses elsewhere, such as their Gmail, which get a copy of
//! what it receives and may reply from there as it: see
//! [`forward`](super::mail_server::forward).
//!
//! Email comes in only for these mailboxes, and for `postmaster` at each domain, which
//! RFC 5321 asks every mail server to take. A domain may also have a catch-all: one of
//! the organization's mailboxes, which receives the email to the domain's addresses that no
//! mailbox has. It is off at first, since it takes in the spam sent to made-up
//! addresses too. The mail server itself has two mailboxes
//! too, at its hostname, with members of their own: [`SERVER_MAILBOXES`]. Any other
//! address is refused while the sending server is still talking, so nothing is kept for
//! it.
//!
//! A mailbox can send a test email once its domain publishes the DKIM key oxploy made for
//! it, and so can the mail server's postmaster: see [`send_test`].

use toasty::Db;

use super::app_email::AppEmail;
use super::domain::normalize_host;
use super::inbox;
use super::mail_server::MailServer;
use super::mail_server::bounce;
use super::mail_server::dkim::DkimKey;
use super::mail_server::sender::{self, Sender};
use super::project::now;

/// The most characters the part of an address before the `@` may have, as RFC 5321
/// allows.
pub const MAX_LOCAL_PART: usize = 64;

/// The most characters an address may have.
pub const MAX_ADDRESS: usize = 254;

/// The most characters a mailbox's display name may have.
pub const MAX_DISPLAY_NAME: usize = 64;

/// The mailbox every domain has without being made, as RFC 5321 asks.
const POSTMASTER: &str = "postmaster";

/// The mailboxes of the mail server itself, at its hostname, which nobody makes:
/// `postmaster`, where other mail servers write about a problem with this one, and
/// `abuse`, where people report spam sent from it, as RFC 2142 names them. They also
/// try the mail server before any domain points to it, since a hostname without an MX
/// record receives at its A record.
pub const SERVER_MAILBOXES: [&str; 2] = [POSTMASTER, "abuse"];

/// A domain whose email an organization receives. Its MX record points to the mail
/// server's hostname.
#[derive(Debug, toasty::Model)]
pub struct EmailDomain {
    #[key]
    #[auto]
    pub id: u64,

    #[index]
    pub organization_id: u64,

    /// In lowercase, such as `example.com`. A domain belongs to one organization at most.
    #[unique]
    pub name: String,

    /// The organization's mailbox that receives email to the domain's addresses that no
    /// mailbox has, or `None` while they are refused.
    pub catch_all_mailbox_id: Option<u64>,

    /// When it was added, in seconds since the Unix epoch.
    pub created_at: i64,
}

/// An address that receives email, at one of an organization's domains.
#[derive(Debug, toasty::Model)]
pub struct Mailbox {
    #[key]
    #[auto]
    pub id: u64,

    #[index]
    pub organization_id: u64,

    #[index]
    pub domain_id: u64,

    /// The whole address, in lowercase, such as `sales@example.com`.
    #[unique]
    pub address: String,

    /// The name shown beside the address in what it sends, such as `Porta Global`, if
    /// any.
    pub display_name: Option<String>,

    /// When it was made, in seconds since the Unix epoch.
    pub created_at: i64,
}

/// Someone who will get a copy of what a mailbox receives, at their own address
/// elsewhere, and may reply as the mailbox.
#[derive(Debug, toasty::Model)]
pub struct MailboxMember {
    #[key]
    #[auto]
    pub id: u64,

    #[index]
    pub mailbox_id: u64,

    /// In lowercase, such as `ana@gmail.com`.
    pub address: String,

    /// When they were added, in seconds since the Unix epoch.
    pub created_at: i64,
}

/// Someone who will get a copy of what one of the mail server's own mailboxes receives,
/// such as its postmaster's, at their own address elsewhere.
#[derive(Debug, toasty::Model)]
pub struct ServerMailboxMember {
    #[key]
    #[auto]
    pub id: u64,

    /// The mailbox's part before the `@`, one of [`SERVER_MAILBOXES`]. The members stay
    /// when the hostname changes.
    #[index]
    pub mailbox: String,

    /// In lowercase, such as `ana@gmail.com`.
    pub address: String,

    /// When they were added, in seconds since the Unix epoch.
    pub created_at: i64,
}

/// What becomes of email to an address. When it comes in, it names the inbox it goes
/// to: a mailbox's address, or one of the mail server's own at its hostname.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// It comes in: a mailbox has the address, or it is the postmaster of a domain here,
    /// which goes to the mail server's postmaster unless a mailbox has it.
    Mailbox(String),
    /// It comes in for one of the mail server's own mailboxes, at its hostname.
    Server(String),
    /// It comes in for the catch-all of its domain, since no mailbox has the address.
    CatchAll(String),
    /// The domain is received here, but no mailbox has the address.
    NoSuchMailbox,
    /// No organization receives the domain.
    OtherDomain,
}

/// What becomes of email to `address`, as the sending server named it, at the mail
/// server of hostname `host`.
pub async fn delivery(db: &Db, host: &str, address: &str) -> toasty::Result<Delivery> {
    let Some((local, domain)) = split(address) else {
        return Ok(Delivery::OtherDomain);
    };
    let at_host = domain == host;
    if at_host && SERVER_MAILBOXES.contains(&local.as_str()) {
        return Ok(Delivery::Server(format!("{local}@{host}")));
    }
    let mut db = db.clone();
    let Some(found) = EmailDomain::filter_by_name(&domain)
        .first()
        .exec(&mut db)
        .await?
    else {
        return Ok(if at_host {
            Delivery::NoSuchMailbox
        } else {
            Delivery::OtherDomain
        });
    };
    let address = format!("{local}@{domain}");
    let mailbox = Mailbox::filter_by_address(&address)
        .first()
        .exec(&mut db)
        .await?;
    if mailbox.is_some() {
        return Ok(Delivery::Mailbox(address));
    }
    if local == POSTMASTER {
        return Ok(Delivery::Mailbox(format!("{POSTMASTER}@{host}")));
    }
    let catch_all = match found.catch_all_mailbox_id {
        Some(id) => Mailbox::filter_by_id(id).first().exec(&mut db).await?,
        None => None,
    };
    Ok(match catch_all {
        Some(catch_all) => Delivery::CatchAll(catch_all.address),
        None => Delivery::NoSuchMailbox,
    })
}

/// An address's part before the `@` in lowercase, and its domain as a hostname, or
/// `None` when it is no address at a domain, such as one at `[192.0.2.1]`.
fn split(address: &str) -> Option<(String, String)> {
    let (local, domain) = address.trim().rsplit_once('@')?;
    let domain = normalize_host(domain.trim_end_matches('.'))?;
    let local = local.to_ascii_lowercase();
    (!local.is_empty() && address.len() <= MAX_ADDRESS).then_some((local, domain))
}

/// The part before the `@` of a new mailbox's address, in lowercase, or `None` when it
/// is not one: letters, digits, and `.`, `_`, `-` or `+`, without a dot at either end
/// or two in a row. A whole address pasted in is cut at its `@`.
fn local_part(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_lowercase();
    let local = text.split('@').next().unwrap_or_default();
    let valid = !local.is_empty()
        && local.len() <= MAX_LOCAL_PART
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'));
    valid.then(|| local.to_owned())
}

/// `local_part` at `domain`, as the address of a new mailbox, or `None` when it cannot
/// start one: see [`local_part`].
pub fn address_at(local_part: &str, domain: &str) -> Option<String> {
    self::local_part(local_part).map(|local| format!("{local}@{domain}"))
}

/// `typed` as a member's address, in lowercase, or what is wrong with it: it is no
/// address, or it is at a domain this server receives, the mail server's hostname among
/// them, where a copy sent to it would come back.
async fn member_address(db: &Db, typed: &str) -> toasty::Result<Result<String, String>> {
    let typed = typed.trim();
    let Some((local, domain)) =
        split(typed).filter(|(local, _)| !local.contains(char::is_whitespace))
    else {
        return Ok(Err(format!(
            "{typed} is not an address, such as ana@gmail.com"
        )));
    };
    let at_host = MailServer::get_in(db)
        .await?
        .is_some_and(|server| server.host == domain);
    let received = at_host
        || EmailDomain::filter_by_name(&domain)
            .first()
            .exec(&mut db.clone())
            .await?
            .is_some();
    if received {
        return Ok(Err(format!(
            "{domain} receives email here. Members are addresses elsewhere, such as a Gmail one"
        )));
    }
    Ok(Ok(format!("{local}@{domain}")))
}

/// Sends a test email from `from`, the address of a mailbox or of the mail server's
/// postmaster, with `name` beside it if any, to `to`. Returns what is wrong instead,
/// sending nothing: the mail server is off, `to` is no address, or the domain of `from`
/// does not publish its DKIM key.
pub async fn send_test(
    db: &Db,
    sender: &Sender,
    from: &str,
    name: Option<&str>,
    to: &str,
) -> toasty::Result<Result<(), String>> {
    let Some(server) = MailServer::get_in(db).await? else {
        return Ok(Err("The mail server is off. Turn it on in Settings".to_owned()));
    };
    let Some((_, domain)) = split(from) else {
        return Ok(Err(format!("{from} is not an address")));
    };
    let to = match recipient(to) {
        Ok(to) => to,
        Err(problem) => return Ok(Err(problem)),
    };
    let key = match sender::may_send(db, &domain).await? {
        Ok(key) => key,
        Err(problem) => return Ok(Err(problem)),
    };
    let message = match sender::test_email(from, name, &to, &server.host, &key, now()) {
        Ok(message) => message,
        Err(problem) => return Ok(Err(format!("The message could not be signed: {problem}"))),
    };
    Ok(sender
        .send(from, vec![to], message)
        .await
        .map_err(|problem| format!("The message could not be queued: {problem}")))
}

/// `typed` as the address of a recipient, or what is wrong with it.
pub(crate) fn recipient(typed: &str) -> Result<String, String> {
    let typed = typed.trim();
    split(typed)
        .filter(|(local, _)| !local.contains(|c: char| c.is_whitespace() || matches!(c, '<' | '>')))
        .map(|(local, domain)| format!("{local}@{domain}"))
        .ok_or_else(|| format!("{typed} is not an address, such as ana@gmail.com"))
}

/// The mail server's own mailboxes, each with its part before the `@` and its members,
/// in alphabetical order.
pub async fn server_mailboxes(
    db: &Db,
) -> toasty::Result<Vec<(&'static str, Vec<ServerMailboxMember>)>> {
    let mut mailboxes = Vec::new();
    for mailbox in SERVER_MAILBOXES {
        let mut members = ServerMailboxMember::filter_by_mailbox(mailbox)
            .exec(&mut db.clone())
            .await?;
        members.sort_by(|a, b| a.address.cmp(&b.address));
        mailboxes.push((mailbox, members));
    }
    Ok(mailboxes)
}

/// An organization's email: its domains, and its mailboxes with their members, each in
/// alphabetical order.
pub struct Mail {
    pub domains: Vec<EmailDomain>,
    pub mailboxes: Vec<(Mailbox, Vec<MailboxMember>)>,
}

impl Mail {
    /// The email of the organization of `organization_id`.
    pub async fn of(db: &Db, organization_id: u64) -> toasty::Result<Mail> {
        let mut db = db.clone();
        let mut domains = EmailDomain::filter_by_organization_id(organization_id)
            .exec(&mut db)
            .await?;
        domains.sort_by(|a, b| a.name.cmp(&b.name));
        let mut mailboxes = Vec::new();
        let mut found = Mailbox::filter_by_organization_id(organization_id)
            .exec(&mut db)
            .await?;
        found.sort_by(|a, b| a.address.cmp(&b.address));
        for mailbox in found {
            let mut members = MailboxMember::filter_by_mailbox_id(mailbox.id)
                .exec(&mut db)
                .await?;
            members.sort_by(|a, b| a.address.cmp(&b.address));
            mailboxes.push((mailbox, members));
        }
        Ok(Mail { domains, mailboxes })
    }
}

impl EmailDomain {
    /// Adds `name` to the organization of `organization_id`. Returns what is wrong
    /// instead, adding nothing, when it is no domain, another organization has it, or it
    /// is the mail server's hostname, whose mailboxes are the server's.
    pub async fn add(
        db: &Db,
        organization_id: u64,
        name: &str,
    ) -> toasty::Result<Result<EmailDomain, String>> {
        let Some(name) = normalize_host(name.trim().trim_end_matches('.')) else {
            return Ok(Err(format!(
                "{} is not a domain, such as example.com",
                name.trim()
            )));
        };
        if MailServer::get_in(db)
            .await?
            .is_some_and(|server| server.host == name)
        {
            return Ok(Err(format!(
                "{name} is the mail server's own hostname. Its postmaster and abuse mailboxes are on the Mail server page"
            )));
        }
        let mut db = db.clone();
        if let Some(taken) = EmailDomain::filter_by_name(&name)
            .first()
            .exec(&mut db)
            .await?
        {
            return Ok(Err(if taken.organization_id == organization_id {
                format!("{name} is here already")
            } else {
                format!("{name} receives email in another organization")
            }));
        }
        // A domain added again gets a new key, whoever had it before.
        DkimKey::forget(&db, &name).await?;
        let domain = toasty::create!(EmailDomain {
            organization_id,
            name,
            catch_all_mailbox_id: None,
            created_at: now(),
        })
        .exec(&mut db)
        .await?;
        Ok(Ok(domain))
    }

    /// Every domain this server receives email for, of every organization, in
    /// alphabetical order.
    pub async fn all_in(db: &Db) -> toasty::Result<Vec<EmailDomain>> {
        let mut domains = EmailDomain::all().exec(&mut db.clone()).await?;
        domains.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(domains)
    }

    /// The domain of `id`, whichever organization has it.
    pub async fn find(db: &Db, id: u64) -> toasty::Result<Option<EmailDomain>> {
        EmailDomain::filter_by_id(id)
            .first()
            .exec(&mut db.clone())
            .await
    }

    /// The domain of `id`, if the organization of `organization_id` has it.
    pub async fn find_of(db: &Db, organization_id: u64, id: u64) -> toasty::Result<Option<EmailDomain>> {
        let domain = EmailDomain::filter_by_id(id)
            .first()
            .exec(&mut db.clone())
            .await?;
        Ok(domain.filter(|domain| domain.organization_id == organization_id))
    }

    /// Sends the email to the domain's addresses that no mailbox has to `mailbox`, which
    /// must be the organization's, or refuses it again with `None`. Returns what is wrong
    /// instead, changing nothing.
    pub async fn set_catch_all(
        mut self,
        db: &Db,
        mailbox: Option<&Mailbox>,
    ) -> toasty::Result<Result<(), String>> {
        if mailbox.is_some_and(|mailbox| mailbox.organization_id != self.organization_id) {
            return Ok(Err("Choose one of this organization's mailboxes".to_owned()));
        }
        self.update()
            .catch_all_mailbox_id(mailbox.map(|mailbox| mailbox.id))
            .exec(&mut db.clone())
            .await?;
        Ok(Ok(()))
    }

    /// Deletes the domain with its mailboxes and its DKIM key. Email to it is refused from
    /// then on; what it received and sent stays in `mail.db`.
    pub async fn remove(self, db: &Db) -> toasty::Result<()> {
        DkimKey::forget(db, &self.name).await?;
        inbox::forget_domain(db, self.id).await?;
        let mut conn = db.clone();
        for mailbox in Mailbox::filter_by_domain_id(self.id)
            .exec(&mut conn)
            .await?
        {
            mailbox.remove(db).await?;
        }
        EmailDomain::filter_by_id(self.id)
            .delete()
            .exec(&mut conn)
            .await?;
        Ok(())
    }

    /// Deletes every domain of the organization of `organization_id`, with their
    /// mailboxes.
    pub async fn remove_all(db: &Db, organization_id: u64) -> toasty::Result<()> {
        for domain in EmailDomain::filter_by_organization_id(organization_id)
            .exec(&mut db.clone())
            .await?
        {
            domain.remove(db).await?;
        }
        Ok(())
    }
}

impl Mailbox {
    /// Makes the mailbox `local_part@<domain>` at the domain of `domain_id`, which must be
    /// the organization's. Returns what is wrong instead, making nothing.
    pub async fn add(
        db: &Db,
        organization_id: u64,
        domain_id: u64,
        local_part: &str,
    ) -> toasty::Result<Result<Mailbox, String>> {
        let Some(domain) = EmailDomain::find_of(db, organization_id, domain_id).await? else {
            return Ok(Err("Choose one of this organization's domains".to_owned()));
        };
        let Some(local) = self::local_part(local_part) else {
            return Ok(Err(format!(
                "{} cannot start an address: use letters, digits, and . _ - or +, such as sales",
                local_part.trim()
            )));
        };
        if bounce::is_reserved(&local) {
            return Ok(Err(format!(
                "{local} is kept for the return and reply addresses of what oxploy sends: pick another"
            )));
        }
        let address = format!("{local}@{}", domain.name);
        let mut db = db.clone();
        if Mailbox::filter_by_address(&address)
            .first()
            .exec(&mut db)
            .await?
            .is_some()
        {
            return Ok(Err(format!("{address} exists already")));
        }
        let mailbox = toasty::create!(Mailbox {
            organization_id,
            domain_id,
            address,
            created_at: now(),
        })
        .exec(&mut db)
        .await?;
        Ok(Ok(mailbox))
    }

    /// The mailbox `local_part@<domain>`, made at `domain`, for the organization that has
    /// it, unless it exists already, sending under `name`, such as that of the person
    /// whose own it is. A display name it has already stays, and a name too long for one
    /// is left out. Returns what is wrong instead, making nothing.
    pub async fn ensure(
        db: &Db,
        domain: &EmailDomain,
        local_part: &str,
        name: &str,
    ) -> toasty::Result<Result<Mailbox, String>> {
        let found = match address_at(local_part, &domain.name) {
            Some(address) => Mailbox::filter_by_address(&address).first().exec(&mut db.clone()).await?,
            None => None,
        };
        let mut mailbox = match found {
            Some(found) => found,
            None => match Mailbox::add(db, domain.organization_id, domain.id, local_part).await? {
                Ok(made) => made,
                Err(problem) => return Ok(Err(problem)),
            },
        };
        if mailbox.display_name.is_none() {
            // A name it cannot take leaves it without one, as an address alone sends.
            let _ = mailbox.set_display_name(db, name).await?;
        }
        Ok(Ok(mailbox))
    }

    /// The mailbox of `id`, if the organization of `organization_id` has it.
    pub async fn find_of(db: &Db, organization_id: u64, id: u64) -> toasty::Result<Option<Mailbox>> {
        let mailbox = Mailbox::filter_by_id(id)
            .first()
            .exec(&mut db.clone())
            .await?;
        Ok(mailbox.filter(|mailbox| mailbox.organization_id == organization_id))
    }

    /// Shows `name` beside the address in what the mailbox sends, or the address alone
    /// when it is empty. Returns what is wrong instead, changing nothing.
    pub async fn set_display_name(&mut self, db: &Db, name: &str) -> toasty::Result<Result<(), String>> {
        let name = name.trim();
        if name.chars().count() > MAX_DISPLAY_NAME {
            return Ok(Err(format!("A display name has {MAX_DISPLAY_NAME} characters at most")));
        }
        if name.chars().any(char::is_control) {
            return Ok(Err("A display name is one line of text".to_owned()));
        }
        let name = (!name.is_empty()).then(|| name.to_owned());
        self.update().display_name(name).exec(&mut db.clone()).await?;
        Ok(Ok(()))
    }

    /// Deletes the mailbox with its members, and turns off the catch-all of each domain
    /// it was the catch-all of. What it received stays in `mail.db`.
    pub async fn remove(self, db: &Db) -> toasty::Result<()> {
        for domain in EmailDomain::filter_by_organization_id(self.organization_id)
            .exec(&mut db.clone())
            .await?
        {
            if domain.catch_all_mailbox_id == Some(self.id) {
                domain.set_catch_all(db, None).await?.ok();
            }
        }
        inbox::forget_mailbox(db, &self).await?;
        AppEmail::forget_mailbox(db, self.id).await?;
        let mut db = db.clone();
        MailboxMember::filter_by_mailbox_id(self.id)
            .delete()
            .exec(&mut db)
            .await?;
        Mailbox::filter_by_id(self.id)
            .delete()
            .exec(&mut db)
            .await?;
        Ok(())
    }
}

impl MailboxMember {
    /// Adds `address` to the members of `mailbox`. Returns what is wrong instead, adding
    /// nothing, when it is no address, is a member already, or is at a domain this server
    /// receives: a copy sent there would come back.
    pub async fn add(
        db: &Db,
        mailbox: &Mailbox,
        address: &str,
    ) -> toasty::Result<Result<MailboxMember, String>> {
        let address = match member_address(db, address).await? {
            Ok(address) => address,
            Err(problem) => return Ok(Err(problem)),
        };
        let mut db = db.clone();
        let members = MailboxMember::filter_by_mailbox_id(mailbox.id)
            .exec(&mut db)
            .await?;
        if members.iter().any(|member| member.address == address) {
            return Ok(Err(format!("{address} is a member already")));
        }
        let member = toasty::create!(MailboxMember {
            mailbox_id: mailbox.id,
            address,
            created_at: now(),
        })
        .exec(&mut db)
        .await?;
        Ok(Ok(member))
    }

    /// The member of `id`, if it is one of `mailbox`'s.
    pub async fn find_of(
        db: &Db,
        mailbox: &Mailbox,
        id: u64,
    ) -> toasty::Result<Option<MailboxMember>> {
        let member = MailboxMember::filter_by_id(id)
            .first()
            .exec(&mut db.clone())
            .await?;
        Ok(member.filter(|member| member.mailbox_id == mailbox.id))
    }

    pub async fn remove(self, db: &Db) -> toasty::Result<()> {
        MailboxMember::filter_by_id(self.id)
            .delete()
            .exec(&mut db.clone())
            .await?;
        Ok(())
    }
}

impl ServerMailboxMember {
    /// Adds `address` to the members of the mail server's mailbox `mailbox`, such as
    /// `postmaster`. Returns what is wrong instead, adding nothing, as
    /// [`MailboxMember::add`] does.
    pub async fn add(
        db: &Db,
        mailbox: &str,
        address: &str,
    ) -> toasty::Result<Result<ServerMailboxMember, String>> {
        let Some(mailbox) = SERVER_MAILBOXES.into_iter().find(|known| *known == mailbox) else {
            return Ok(Err(format!(
                "The mail server's mailboxes are {}",
                SERVER_MAILBOXES.join(" and ")
            )));
        };
        let address = match member_address(db, address).await? {
            Ok(address) => address,
            Err(problem) => return Ok(Err(problem)),
        };
        let mut db = db.clone();
        let members = ServerMailboxMember::filter_by_mailbox(mailbox)
            .exec(&mut db)
            .await?;
        if members.iter().any(|member| member.address == address) {
            return Ok(Err(format!("{address} is a member already")));
        }
        let member = toasty::create!(ServerMailboxMember {
            mailbox: mailbox.to_owned(),
            address,
            created_at: now(),
        })
        .exec(&mut db)
        .await?;
        Ok(Ok(member))
    }

    /// The member of `id` of the mail server's mailbox `mailbox`.
    pub async fn find_of(
        db: &Db,
        mailbox: &str,
        id: u64,
    ) -> toasty::Result<Option<ServerMailboxMember>> {
        let member = ServerMailboxMember::filter_by_id(id)
            .first()
            .exec(&mut db.clone())
            .await?;
        Ok(member.filter(|member| member.mailbox == mailbox))
    }

    pub async fn remove(self, db: &Db) -> toasty::Result<()> {
        ServerMailboxMember::filter_by_id(self.id)
            .delete()
            .exec(&mut db.clone())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestDb;

    /// The mail server's hostname in these tests.
    const HOST: &str = "mail.example.org";

    /// The kind of a delivery, without the inbox it names.
    fn kind(delivery: Delivery) -> &'static str {
        match delivery {
            Delivery::Mailbox(_) => "mailbox",
            Delivery::Server(_) => "server",
            Delivery::CatchAll(_) => "catch-all",
            Delivery::NoSuchMailbox => "no such mailbox",
            Delivery::OtherDomain => "other domain",
        }
    }

    #[tokio::test]
    async fn no_mailbox_takes_a_return_path() {
        let test = TestDb::new().await;
        let domain = EmailDomain::add(&test.db, 1, "example.com").await.unwrap().unwrap();
        assert!(Mailbox::add(&test.db, 1, domain.id, "bounce+0123456789abcdef0123").await.unwrap().is_err());
        assert!(Mailbox::add(&test.db, 1, domain.id, "bounces").await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn email_comes_in_only_for_mailboxes_and_postmaster() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "Example.com.")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(domain.name, "example.com");
        Mailbox::add(db, 1, domain.id, "Sales")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            kind(delivery(db, HOST, "sales@example.com").await.unwrap()),
            "mailbox"
        );
        assert_eq!(
            kind(delivery(db, HOST, "SALES@Example.COM.").await.unwrap()),
            "mailbox"
        );
        assert_eq!(
            kind(delivery(db, HOST, "postmaster@example.com").await.unwrap()),
            "mailbox"
        );
        assert_eq!(
            kind(delivery(db, HOST, "nobody@example.com").await.unwrap()),
            "no such mailbox"
        );
        assert_eq!(
            kind(delivery(db, HOST, "sales@other.example").await.unwrap()),
            "other domain"
        );
        assert_eq!(
            kind(delivery(db, HOST, "sales@[192.0.2.1]").await.unwrap()),
            "other domain"
        );
        assert_eq!(
            kind(delivery(db, HOST, "no-at-sign").await.unwrap()),
            "other domain"
        );
    }

    #[tokio::test]
    async fn the_mail_server_takes_postmaster_and_abuse_at_its_hostname() {
        let test = TestDb::new().await;
        let db = &test.db;
        for address in ["postmaster@mail.example.org", "Abuse@MAIL.example.org."] {
            assert_eq!(
                kind(delivery(db, HOST, address).await.unwrap()),
                "server",
                "{address}"
            );
        }
        assert_eq!(
            kind(delivery(db, HOST, "sales@mail.example.org").await.unwrap()),
            "no such mailbox"
        );
        assert_eq!(
            kind(delivery(db, HOST, "abuse@example.org").await.unwrap()),
            "other domain",
            "only at the hostname itself"
        );

        // No organization may take the hostname.
        toasty::create!(MailServer {
            host: HOST.to_owned(),
            created_at: now(),
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
        assert!(
            EmailDomain::add(db, 1, "Mail.Example.org")
                .await
                .unwrap()
                .unwrap_err()
                .contains("own hostname")
        );
    }

    #[tokio::test]
    async fn the_mail_servers_mailboxes_have_members_elsewhere() {
        let test = TestDb::new().await;
        let db = &test.db;
        toasty::create!(MailServer {
            host: HOST.to_owned(),
            created_at: now(),
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
        let domain = EmailDomain::add(db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();

        let ana = ServerMailboxMember::add(db, "postmaster", " Ana@Gmail.com ")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ana.address, "ana@gmail.com");
        ServerMailboxMember::add(db, "abuse", "ana@gmail.com")
            .await
            .unwrap()
            .unwrap();
        for (mailbox, address, why) in [
            ("postmaster", "ana@gmail.com", "a member already"),
            ("postmaster", "vitor@example.com", "received here"),
            (
                "postmaster",
                "vitor@mail.example.org",
                "the mail server's hostname",
            ),
            ("postmaster", "not an address", "no address"),
            ("sales", "vitor@gmail.com", "no mailbox of the server"),
        ] {
            assert!(
                ServerMailboxMember::add(db, mailbox, address)
                    .await
                    .unwrap()
                    .is_err(),
                "{why}"
            );
        }
        let sales = Mailbox::add(db, 1, domain.id, "sales")
            .await
            .unwrap()
            .unwrap();
        assert!(
            MailboxMember::add(db, &sales, "postmaster@mail.example.org")
                .await
                .unwrap()
                .is_err(),
            "an organization's mailbox refuses the hostname too"
        );

        let mailboxes = server_mailboxes(db).await.unwrap();
        assert_eq!(
            mailboxes
                .iter()
                .map(|(mailbox, members)| (*mailbox, members.len()))
                .collect::<Vec<_>>(),
            [("postmaster", 1), ("abuse", 1)]
        );
        assert!(
            ServerMailboxMember::find_of(db, "abuse", ana.id)
                .await
                .unwrap()
                .is_none(),
            "ana's postmaster membership is not abuse's"
        );
        ServerMailboxMember::find_of(db, "postmaster", ana.id)
            .await
            .unwrap()
            .unwrap()
            .remove(db)
            .await
            .unwrap();
        assert!(server_mailboxes(db).await.unwrap()[0].1.is_empty());
    }

    #[tokio::test]
    async fn a_catch_all_takes_the_addresses_no_mailbox_has() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();
        let sales = Mailbox::add(db, 1, domain.id, "sales")
            .await
            .unwrap()
            .unwrap();
        let contact = Mailbox::add(db, 1, domain.id, "contact")
            .await
            .unwrap()
            .unwrap();
        let other = EmailDomain::add(db, 2, "other.example")
            .await
            .unwrap()
            .unwrap();
        let elsewhere = Mailbox::add(db, 2, other.id, "hi").await.unwrap().unwrap();
        let find = async || {
            EmailDomain::find_of(db, 1, domain.id)
                .await
                .unwrap()
                .unwrap()
        };

        assert!(
            find()
                .await
                .set_catch_all(db, Some(&elsewhere))
                .await
                .unwrap()
                .is_err(),
            "another organization's mailbox"
        );
        find()
            .await
            .set_catch_all(db, Some(&contact))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(find().await.catch_all_mailbox_id, Some(contact.id));
        for (address, expected) in [
            ("nobody@example.com", "catch-all"),
            ("sales@example.com", "mailbox"),
            ("postmaster@example.com", "mailbox"),
            ("nobody@other.example", "no such mailbox"),
        ] {
            assert_eq!(
                kind(delivery(db, HOST, address).await.unwrap()),
                expected,
                "{address}"
            );
        }

        // Removing the mailbox turns the catch-all off.
        contact.remove(db).await.unwrap();
        assert_eq!(find().await.catch_all_mailbox_id, None);
        assert_eq!(
            kind(delivery(db, HOST, "nobody@example.com").await.unwrap()),
            "no such mailbox"
        );

        find()
            .await
            .set_catch_all(db, Some(&sales))
            .await
            .unwrap()
            .unwrap();
        find().await.set_catch_all(db, None).await.unwrap().unwrap();
        assert_eq!(
            kind(delivery(db, HOST, "nobody@example.com").await.unwrap()),
            "no such mailbox",
            "turned off"
        );
    }

    #[tokio::test]
    async fn a_domain_and_an_address_belong_to_one_organization() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();
        assert!(
            EmailDomain::add(db, 1, "example.com")
                .await
                .unwrap()
                .unwrap_err()
                .contains("here already")
        );
        assert!(
            EmailDomain::add(db, 2, "EXAMPLE.com")
                .await
                .unwrap()
                .unwrap_err()
                .contains("another")
        );
        assert!(
            EmailDomain::add(db, 2, "not a domain")
                .await
                .unwrap()
                .is_err()
        );

        let sales = Mailbox::add(db, 1, domain.id, "sales@whatever.example")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sales.address, "sales@example.com");
        assert!(
            Mailbox::add(db, 1, domain.id, "sales")
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            Mailbox::add(db, 2, domain.id, "support")
                .await
                .unwrap()
                .is_err(),
            "not organization 2's domain"
        );
        for bad in ["", ".sales", "sales.", "sa..les", "sa les", "ação"] {
            assert!(
                Mailbox::add(db, 1, domain.id, bad).await.unwrap().is_err(),
                "{bad:?}"
            );
        }

        let ana = MailboxMember::add(db, &sales, " Ana@Gmail.com ")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ana.address, "ana@gmail.com");
        assert!(
            MailboxMember::add(db, &sales, "ana@gmail.com")
                .await
                .unwrap()
                .is_err(),
            "a member already"
        );
        assert!(
            MailboxMember::add(db, &sales, "vitor@example.com")
                .await
                .unwrap()
                .is_err(),
            "received here"
        );
        assert!(
            MailboxMember::add(db, &sales, "not an address")
                .await
                .unwrap()
                .is_err()
        );

        let mail = Mail::of(db, 1).await.unwrap();
        assert_eq!(mail.domains.len(), 1);
        assert_eq!(mail.domains[0].name, "example.com");
        assert_eq!(mail.mailboxes.len(), 1);
        assert_eq!(mail.mailboxes[0].1.len(), 1);

        // Deleting the domain takes its mailboxes and their members with it.
        EmailDomain::remove_all(db, 1).await.unwrap();
        assert!(Mail::of(db, 1).await.unwrap().mailboxes.is_empty());
        assert_eq!(
            kind(delivery(db, HOST, "sales@example.com").await.unwrap()),
            "other domain"
        );
        assert!(
            MailboxMember::filter_by_id(ana.id)
                .first()
                .exec(&mut db.clone())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_domain_signs_with_a_key_of_its_own_until_it_leaves() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let key = DkimKey::of(db, "example.com").await.unwrap();
        domain.remove(db).await.unwrap();
        assert!(
            DkimKey::filter_by_domain("example.com")
                .first()
                .exec(&mut db.clone())
                .await
                .unwrap()
                .is_none()
        );

        // Added again, by whichever organization, it gets a new key.
        EmailDomain::add(db, 2, "example.com").await.unwrap().unwrap();
        assert_ne!(
            DkimKey::of(db, "example.com").await.unwrap().public_key,
            key.public_key
        );
    }

    #[tokio::test]
    async fn a_user_at_a_domain_gets_its_mailbox_once() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 3, "example.com").await.unwrap().unwrap();
        EmailDomain::add(db, 1, "other.example").await.unwrap().unwrap();
        assert_eq!(
            EmailDomain::all_in(db)
                .await
                .unwrap()
                .iter()
                .map(|domain| domain.name.as_str())
                .collect::<Vec<_>>(),
            ["example.com", "other.example"]
        );
        assert_eq!(address_at("Ana.Silva", "example.com").as_deref(), Some("ana.silva@example.com"));
        assert_eq!(address_at("ana silva", "example.com"), None);

        let made = Mailbox::ensure(db, &domain, "Ana.Silva", "Ana Silva").await.unwrap().unwrap();
        assert_eq!((made.address.as_str(), made.organization_id), ("ana.silva@example.com", 3));
        assert_eq!(made.display_name.as_deref(), Some("Ana Silva"), "it sends under her name");
        let again = Mailbox::ensure(db, &domain, "ana.silva", "Someone Else").await.unwrap().unwrap();
        assert_eq!(again.id, made.id, "the mailbox there already");
        assert_eq!(again.display_name.as_deref(), Some("Ana Silva"), "its name stays");
        assert!(Mailbox::ensure(db, &domain, "ana silva", "Ana Silva").await.unwrap().is_err());

        // A mailbox there without a name gets hers; a name too long for one is left out.
        Mailbox::add(db, 3, domain.id, "bia").await.unwrap().unwrap();
        let bia = Mailbox::ensure(db, &domain, "bia", "Bia Souza").await.unwrap().unwrap();
        assert_eq!(bia.display_name.as_deref(), Some("Bia Souza"));
        let long = "x".repeat(MAX_DISPLAY_NAME + 1);
        let carla = Mailbox::ensure(db, &domain, "carla", &long).await.unwrap().unwrap();
        assert_eq!(carla.display_name, None);
    }

    #[tokio::test]
    async fn a_delivery_names_the_inbox_it_goes_to() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let contact = Mailbox::add(db, 1, domain.id, "contact").await.unwrap().unwrap();
        let catch_all = EmailDomain::find_of(db, 1, domain.id).await.unwrap().unwrap();
        catch_all.set_catch_all(db, Some(&contact)).await.unwrap().unwrap();
        for (address, expected) in [
            ("Contact@example.com", Delivery::Mailbox("contact@example.com".to_owned())),
            ("nobody@example.com", Delivery::CatchAll("contact@example.com".to_owned())),
            // A domain's postmaster is the mail server's, unless a mailbox has it.
            ("postmaster@example.com", Delivery::Mailbox(format!("postmaster@{HOST}"))),
            ("abuse@mail.example.org", Delivery::Server(format!("abuse@{HOST}"))),
        ] {
            assert_eq!(delivery(db, HOST, address).await.unwrap(), expected, "{address}");
        }
        Mailbox::add(db, 1, domain.id, "postmaster").await.unwrap().unwrap();
        assert_eq!(
            delivery(db, HOST, "postmaster@example.com").await.unwrap(),
            Delivery::Mailbox("postmaster@example.com".to_owned())
        );
    }

    #[tokio::test]
    async fn a_mailbox_sends_by_the_display_name_it_is_given() {
        let test = TestDb::new().await;
        let db = &test.db;
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let mut contact = Mailbox::add(db, 1, domain.id, "contact").await.unwrap().unwrap();
        assert_eq!(contact.display_name, None);
        let stored = async |id: u64| Mailbox::find_of(db, 1, id).await.unwrap().unwrap().display_name;

        contact.set_display_name(db, "  Porta Global  ").await.unwrap().unwrap();
        assert_eq!(stored(contact.id).await.as_deref(), Some("Porta Global"));

        // Too long, or a line break that would start a header field of its own.
        assert!(contact.set_display_name(db, &"a".repeat(MAX_DISPLAY_NAME + 1)).await.unwrap().is_err());
        assert!(contact.set_display_name(db, "Porta\r\nBcc: x@example.net").await.unwrap().is_err());
        assert_eq!(stored(contact.id).await.as_deref(), Some("Porta Global"), "unchanged");
        contact.set_display_name(db, &"ç".repeat(MAX_DISPLAY_NAME)).await.unwrap().unwrap();

        contact.set_display_name(db, " ").await.unwrap().unwrap();
        assert_eq!(stored(contact.id).await, None, "empty takes it away");
    }

    #[test]
    fn a_test_email_goes_to_an_address() {
        assert_eq!(recipient(" Ana@Gmail.com ").unwrap(), "ana@gmail.com");
        for typed in ["ana", "ana@", "a b@gmail.com", "<ana>@gmail.com", "ana@[192.0.2.1]"] {
            assert!(recipient(typed).is_err(), "{typed}");
        }
    }
}
