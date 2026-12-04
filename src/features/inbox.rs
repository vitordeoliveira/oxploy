//! Who reads which inbox in the panel.
//!
//! A mailbox belongs to an organization, and people read it: whoever's email it is, as
//! long as they read their inbox, and whoever the super admin gives it to, on the Users
//! page. A grant gives every mailbox of a domain, or one mailbox, which then counts in
//! place of its domain's grant. The super admin also reads the mail server's own
//! mailboxes, postmaster and abuse. Nobody else reads them, and the super admin reads
//! the organizations' mailboxes only once given them, as anyone does.

use toasty::Db;

use mail_parser::MessageParser;

use super::email::{self, EmailDomain, Mailbox, SERVER_MAILBOXES};
use super::mail_server::MailServer;
use super::mail_server::compose::{self, Draft};
use super::mail_server::receiver::Receiver;
use super::mail_server::sender::{self, Author, Sender};
use super::project::now;
use super::suppression::Suppression;
use super::user::User;

/// What someone may do with a mailbox, each level allowing what the one before does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, toasty::Embed)]
pub enum MailboxAccess {
    /// It does not show.
    Nothing,
    /// What it receives shows in their inbox.
    Read,
    /// They may also send as it.
    Send,
}

impl MailboxAccess {
    pub const ALL: [MailboxAccess; 3] = [MailboxAccess::Nothing, MailboxAccess::Read, MailboxAccess::Send];

    /// The name the Users page's form sends it by.
    pub fn key(self) -> &'static str {
        match self {
            Self::Nothing => "nothing",
            Self::Read => "read",
            Self::Send => "send",
        }
    }

    /// The level named `key`, as [`key`](Self::key) gives it.
    pub fn from_key(key: &str) -> Option<MailboxAccess> {
        Self::ALL.into_iter().find(|access| access.key() == key)
    }

    /// What the pages call it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Nothing => "None",
            Self::Read => "Read",
            Self::Send => "Read and send",
        }
    }
}

/// Someone's access to every mailbox of a domain, or to one of them.
#[derive(Debug, toasty::Model)]
pub struct MailboxGrant {
    #[key]
    #[auto]
    pub id: u64,

    #[index]
    pub user_id: u64,

    #[index]
    pub domain_id: u64,

    /// The mailbox it is about, which it counts for in place of the domain's grant, or
    /// `None` for every mailbox of the domain.
    pub mailbox_id: Option<u64>,

    pub access: MailboxAccess,

    /// When it was given, in seconds since the Unix epoch.
    pub created_at: i64,
}

/// An inbox someone reads: a mailbox of an organization, or one of the mail server's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inbox {
    /// The mailbox's address, such as `sales@example.com`.
    pub address: String,
    pub access: MailboxAccess,
    /// The organization's mailbox, or `None` for one of the mail server's own.
    pub mailbox_id: Option<u64>,
    /// The name the mailbox sends by, as the domain's page sets it, if any.
    pub display_name: Option<String>,
}

impl Inbox {
    /// What names it in the Inbox page's address: `m` and the mailbox's ID, or the part
    /// before the `@` of one of the mail server's own, such as `postmaster`.
    pub fn key(&self) -> String {
        match self.mailbox_id {
            Some(id) => format!("m{id}"),
            None => self.address.split('@').next().unwrap_or_default().to_owned(),
        }
    }

    /// The name shown beside the address in what `user` sends from it: its display name,
    /// or, on their own mailbox without one, their name.
    pub fn sender_name(&self, user: &User) -> Option<String> {
        self.display_name.clone().or_else(|| {
            (self.address == user.email).then(|| format!("{} {}", user.first_name, user.last_name))
        })
    }
}

/// What `user` may do with `mailbox`, from the `grants` among which are theirs: their
/// own mailbox, while they read their inbox, lets them read and send; otherwise a grant
/// for the mailbox counts, and then one for its domain.
pub fn access_to(user: &User, mailbox: &Mailbox, grants: &[MailboxGrant]) -> MailboxAccess {
    if mailbox.address == user.email && user.reads_inbox() {
        return MailboxAccess::Send;
    }
    let theirs = || grants.iter().filter(|grant| grant.user_id == user.id);
    let own = theirs().find(|grant| grant.mailbox_id == Some(mailbox.id));
    let domain = theirs().find(|grant| grant.mailbox_id.is_none() && grant.domain_id == mailbox.domain_id);
    own.or(domain)
        .map_or(MailboxAccess::Nothing, |grant| grant.access)
}

/// The inboxes `user` reads: the mail server's own for the super admin, then their own
/// mailbox, then the others they were given, in alphabetical order.
pub async fn inboxes_of(db: &Db, user: &User) -> toasty::Result<Vec<Inbox>> {
    let mut inboxes = Vec::new();
    if user.is_super_admin()
        && let Some(server) = MailServer::get_in(db).await?
    {
        for mailbox in SERVER_MAILBOXES {
            inboxes.push(Inbox {
                address: format!("{mailbox}@{}", server.host),
                access: MailboxAccess::Send,
                mailbox_id: None,
                display_name: None,
            });
        }
    }

    let mut conn = db.clone();
    let grants = MailboxGrant::filter_by_user_id(user.id)
        .exec(&mut conn)
        .await?;
    let mut mailboxes = Vec::new();
    if let Some(own) = Mailbox::filter_by_address(&user.email)
        .first()
        .exec(&mut conn)
        .await?
    {
        mailboxes.push(own);
    }
    let mut domains: Vec<u64> = grants.iter().map(|grant| grant.domain_id).collect();
    domains.sort_unstable();
    domains.dedup();
    for domain_id in domains {
        for mailbox in Mailbox::filter_by_domain_id(domain_id)
            .exec(&mut conn)
            .await?
        {
            if !mailboxes.iter().any(|known: &Mailbox| known.id == mailbox.id) {
                mailboxes.push(mailbox);
            }
        }
    }
    let mut readable: Vec<Inbox> = mailboxes
        .iter()
        .map(|mailbox| Inbox {
            address: mailbox.address.clone(),
            access: access_to(user, mailbox, &grants),
            mailbox_id: Some(mailbox.id),
            display_name: mailbox.display_name.clone(),
        })
        .filter(|inbox| inbox.access >= MailboxAccess::Read)
        .collect();
    // Their own first, then the others in alphabetical order.
    readable.sort_by(|a, b| (a.address != user.email, &a.address).cmp(&(b.address != user.email, &b.address)));
    inboxes.extend(readable);
    Ok(inboxes)
}

/// Moves the message of `id` in the inbox of `key`, which `user` reads, to its spam, or
/// back with `spam` false. Spam holds for every inbox the message went to. Returns what is
/// wrong instead: they do not read that inbox, or the message is not in it.
pub async fn mark_spam(
    db: &Db,
    receiver: &Receiver,
    user: &User,
    key: &str,
    id: u64,
    spam: bool,
) -> toasty::Result<Result<(), String>> {
    let Some(inbox) = inboxes_of(db, user).await?.into_iter().find(|inbox| inbox.key() == key) else {
        return Ok(Err("You do not read this mailbox".to_owned()));
    };
    let why = spam.then(|| format!("Marked as spam by {} {}", user.first_name, user.last_name));
    Ok(match receiver.set_spam(&inbox.address, id, why).await {
        Ok(true) => Ok(()),
        Ok(false) => Err("The message is not in this mailbox".to_owned()),
        Err(problem) => Err(format!("The message could not be moved: {problem}")),
    })
}

/// The most people a message from the panel goes to, To and Cc together.
pub const MAX_RECIPIENTS: usize = 20;

/// The most bytes a message written in the panel holds.
pub const MAX_TEXT: usize = 200_000;

/// A message as its writer filled it in, in an inbox.
pub struct Written<'a> {
    /// The addresses it goes to, and the ones that get a copy, as typed: separated by
    /// commas, semicolons or spaces.
    pub to: &'a str,
    pub cc: &'a str,
    pub subject: &'a str,
    pub text: &'a str,
    /// The message of the inbox it answers, by its ID in `mail.db`.
    pub answering: Option<u64>,
}

/// What the suppression list says of the people `written` goes to from the inbox of
/// `key`, which `user` may send from: a line naming those on it, each with what its
/// server answered when last written to, or `None` when none is, or the message cannot
/// go anyway, which [`send`] says. The panel asks before sending to them.
pub async fn suppressed(db: &Db, user: &User, key: &str, written: &Written<'_>) -> toasty::Result<Option<String>> {
    let inbox = inboxes_of(db, user)
        .await?
        .into_iter()
        .find(|inbox| inbox.key() == key && inbox.access >= MailboxAccess::Send);
    let (Some(inbox), Ok(to), Ok(cc)) = (inbox, recipients(written.to), recipients(written.cc)) else {
        return Ok(None);
    };
    let named: Vec<String> = to.into_iter().chain(cc).collect();
    let found = Suppression::among(db, &inbox.address, &named).await?;
    let each: Vec<String> = found.iter().map(|entry| format!("{} ({})", entry.address, entry.reason)).collect();
    Ok(match each.as_slice() {
        [] => None,
        [one] => Some(format!("{one} did not exist when last written to. Take it out, or send anyway.")),
        many => Some(format!(
            "These did not exist when last written to: {}. Take them out, or send anyway.",
            many.join("; ")
        )),
    })
}

/// Sends `written` from the inbox of `key`, which `user` may send from, signed with the
/// DKIM key of its domain. Returns what is wrong instead, sending nothing: they may not
/// send from it, an address is not one, there are too many, or the domain does not
/// publish its key yet.
pub async fn send(
    db: &Db,
    receiver: &Receiver,
    sender: &Sender,
    user: &User,
    key: &str,
    written: &Written<'_>,
) -> toasty::Result<Result<(), String>> {
    let inbox = inboxes_of(db, user)
        .await?
        .into_iter()
        .find(|inbox| inbox.key() == key && inbox.access >= MailboxAccess::Send);
    let Some(inbox) = inbox else {
        return Ok(Err("You may not send from this mailbox".to_owned()));
    };
    let (to, cc) = match (recipients(written.to), recipients(written.cc)) {
        (Ok(to), Ok(cc)) => (to, cc),
        (Err(problem), _) | (_, Err(problem)) => return Ok(Err(problem)),
    };
    if to.is_empty() {
        return Ok(Err("Write who it goes to, such as ana@gmail.com".to_owned()));
    }
    if to.len() + cc.len() > MAX_RECIPIENTS {
        return Ok(Err(format!("A message goes to {MAX_RECIPIENTS} people at most, To and Cc together")));
    }
    if written.text.len() > MAX_TEXT {
        return Ok(Err("The message is too long to send from here".to_owned()));
    }
    let domain = inbox.address.rsplit_once('@').map_or("", |(_, domain)| domain);
    let key = match sender::may_send(db, domain).await? {
        Ok(key) => key,
        Err(problem) => return Ok(Err(problem)),
    };
    // The message it answers, when it is one of this inbox's, for the conversation.
    let answered = match written.answering {
        Some(id) => receiver.received_in(&inbox.address, id).await.ok().flatten(),
        None => None,
    };
    let (in_reply_to, references) = match &answered {
        Some(answered) => conversation(&answered.message),
        None => (None, Vec::new()),
    };
    let name = inbox.sender_name(user);
    let draft = Draft {
        from: &inbox.address,
        name: name.as_deref(),
        to: &to,
        cc: &cc,
        subject: written.subject,
        text: written.text,
        html: None,
        reply_to: None,
        in_reply_to: in_reply_to.as_deref(),
        references: &references,
    };
    let message = match compose::message(&draft, &key, now()) {
        Ok(message) => message,
        Err(problem) => return Ok(Err(format!("The message could not be signed: {problem}"))),
    };
    let everyone: Vec<String> = to.into_iter().chain(cc).collect();
    let author = Author {
        answers: answered.as_ref().map(|answered| answered.id),
        by: user.email.clone(),
    };
    Ok(sender
        .send_by(&inbox.address, everyone, message, author)
        .await
        .map_err(|problem| format!("The message could not be queued: {problem}")))
}

/// The addresses in `typed`, each once, or what is wrong with one of them.
fn recipients(typed: &str) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = Vec::new();
    for part in typed.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        if part.is_empty() {
            continue;
        }
        let address = email::recipient(part)?;
        if !found.contains(&address) {
            found.push(address);
        }
    }
    Ok(found)
}

/// The Message-ID of `message` and the conversation before it, from its References, as
/// a reply to it names them, each in angle brackets.
pub fn conversation(message: &[u8]) -> (Option<String>, Vec<String>) {
    let Some(parsed) = MessageParser::default().parse_headers(message) else {
        return (None, Vec::new());
    };
    let id = parsed.message_id().map(|id| format!("<{id}>"));
    let references = parsed
        .references()
        .map(|ids| ids.iter().map(|id| format!("<{id}>")).collect())
        .unwrap_or_default();
    (id, references)
}

/// Who reads `mailbox`, with what they may do, in the order they were added.
pub async fn readers_of(db: &Db, mailbox: &Mailbox) -> toasty::Result<Vec<(User, MailboxAccess)>> {
    let mut conn = db.clone();
    let grants = MailboxGrant::filter_by_domain_id(mailbox.domain_id)
        .exec(&mut conn)
        .await?;
    let mut readers = Vec::new();
    for user in User::all().exec(&mut conn).await? {
        let access = access_to(&user, mailbox, &grants);
        if access >= MailboxAccess::Read {
            readers.push((user, access));
        }
    }
    readers.sort_by_key(|(user, _)| user.id);
    Ok(readers)
}

/// The grants of the user of `user_id`.
pub async fn grants_of(db: &Db, user_id: u64) -> toasty::Result<Vec<MailboxGrant>> {
    MailboxGrant::filter_by_user_id(user_id)
        .exec(&mut db.clone())
        .await
}

/// Gives the user of `user_id` `access` to every mailbox of `domain`, in place of what
/// they had. Nothing takes the grant away.
pub async fn give_domain(db: &Db, user_id: u64, domain: &EmailDomain, access: MailboxAccess) -> toasty::Result<()> {
    give(db, user_id, domain.id, None, Some(access).filter(|access| *access != MailboxAccess::Nothing)).await
}

/// Gives the user of `user_id` `access` to `mailbox`, which counts in place of what its
/// domain gives them, or takes such a grant away with `None`, for the domain's to count.
pub async fn give_mailbox(db: &Db, user_id: u64, mailbox: &Mailbox, access: Option<MailboxAccess>) -> toasty::Result<()> {
    give(db, user_id, mailbox.domain_id, Some(mailbox.id), access).await
}

async fn give(
    db: &Db,
    user_id: u64,
    domain_id: u64,
    mailbox_id: Option<u64>,
    access: Option<MailboxAccess>,
) -> toasty::Result<()> {
    let mut conn = db.clone();
    let existing = MailboxGrant::filter_by_user_id(user_id)
        .exec(&mut conn)
        .await?
        .into_iter()
        .find(|grant| grant.domain_id == domain_id && grant.mailbox_id == mailbox_id);
    match (existing, access) {
        (Some(grant), None) => {
            MailboxGrant::filter_by_id(grant.id)
                .delete()
                .exec(&mut conn)
                .await?;
        }
        (Some(mut grant), Some(access)) => {
            grant.update().access(access).exec(&mut conn).await?;
        }
        (None, Some(access)) => {
            toasty::create!(MailboxGrant {
                user_id,
                domain_id,
                mailbox_id,
                access,
                created_at: now(),
            })
            .exec(&mut conn)
            .await?;
        }
        (None, None) => {}
    }
    Ok(())
}

/// Deletes every grant of the user of `user_id`, as when they are deleted.
pub async fn forget_user(db: &Db, user_id: u64) -> toasty::Result<()> {
    MailboxGrant::filter_by_user_id(user_id)
        .delete()
        .exec(&mut db.clone())
        .await
}

/// Deletes every grant to the domain of `domain_id` and its mailboxes, as when it is
/// removed.
pub async fn forget_domain(db: &Db, domain_id: u64) -> toasty::Result<()> {
    MailboxGrant::filter_by_domain_id(domain_id)
        .delete()
        .exec(&mut db.clone())
        .await
}

/// Deletes every grant to `mailbox`, as when it is removed.
pub async fn forget_mailbox(db: &Db, mailbox: &Mailbox) -> toasty::Result<()> {
    let mut conn = db.clone();
    for grant in MailboxGrant::filter_by_domain_id(mailbox.domain_id)
        .exec(&mut conn)
        .await?
    {
        if grant.mailbox_id == Some(mailbox.id) {
            MailboxGrant::filter_by_id(grant.id)
                .delete()
                .exec(&mut conn)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;
    use crate::features::mail_server::receiver::{Folder, TestStore};
    use crate::features::suppression::Suppression;
    use crate::features::user::{NewMember, NewUser};

    #[test]
    fn a_message_goes_to_each_address_typed_once() {
        assert_eq!(
            recipients(" Ana@Gmail.com, bia@gmail.com;ana@gmail.com\ncaio@example.org ").unwrap(),
            ["ana@gmail.com", "bia@gmail.com", "caio@example.org"]
        );
        assert!(recipients("").unwrap().is_empty());
        assert!(recipients("ana@gmail.com, not-an-address").is_err());
    }

    #[test]
    fn a_reply_names_the_conversation_it_belongs_to() {
        let message = b"Message-ID: <two@gmail.com>\r\nReferences: <one@gmail.com>\r\nSubject: Hi\r\n\r\nHi\r\n";
        assert_eq!(
            conversation(message),
            (Some("<two@gmail.com>".to_owned()), vec!["<one@gmail.com>".to_owned()])
        );
        assert_eq!(conversation(b"Subject: none\r\n\r\n"), (None, Vec::new()));
    }

    #[tokio::test]
    async fn people_read_their_own_mailbox_and_the_ones_given_to_them() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let admin = NewUser {
            first_name: "Vitor",
            last_name: "Oliveira",
            email: "admin@example.org",
            password: "a long password",
        };
        assert!(User::create_super_admin(&cx, admin).await.unwrap());
        let admin = User::filter_by_email("admin@example.org").first().exec(&mut db.clone()).await.unwrap().unwrap();
        let member = NewMember {
            first_name: "Aline",
            last_name: "Oliveira",
            email: "aline@example.com",
            inbox: true,
        };
        let (aline, _) = User::add(&cx, &member).await.unwrap().unwrap();
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let mut made = Vec::new();
        for local in ["aline", "sales", "support", "billing"] {
            made.push(Mailbox::add(db, 1, domain.id, local).await.unwrap().unwrap());
        }
        let (own, sales, support, billing) = (&made[0], &made[1], &made[2], &made[3]);
        let read = async |user: &User| {
            inboxes_of(db, user)
                .await
                .unwrap()
                .into_iter()
                .map(|inbox| (inbox.address, inbox.access))
                .collect::<Vec<_>>()
        };

        // Her own mailbox, to read and send; the super admin reads nothing of it.
        assert_eq!(read(&aline).await, [("aline@example.com".to_owned(), MailboxAccess::Send)]);
        assert!(read(&admin).await.is_empty(), "no mail server yet, and nothing given");

        // Every mailbox of the domain to read, but sending as support and not billing.
        give_domain(db, aline.id, &domain, MailboxAccess::Read).await.unwrap();
        give_mailbox(db, aline.id, support, Some(MailboxAccess::Send)).await.unwrap();
        give_mailbox(db, aline.id, billing, Some(MailboxAccess::Nothing)).await.unwrap();
        assert_eq!(
            read(&aline).await,
            [
                ("aline@example.com".to_owned(), MailboxAccess::Send),
                ("sales@example.com".to_owned(), MailboxAccess::Read),
                ("support@example.com".to_owned(), MailboxAccess::Send),
            ]
        );
        // She sends from a shared mailbox by its display name, and from her own by her
        // name until it has one.
        let names = async |user: &User| {
            inboxes_of(db, user)
                .await
                .unwrap()
                .iter()
                .map(|inbox| inbox.sender_name(user))
                .collect::<Vec<_>>()
        };
        let mut named = Mailbox::find_of(db, 1, support.id).await.unwrap().unwrap();
        named.set_display_name(db, "Acme Support").await.unwrap().unwrap();
        assert_eq!(
            names(&aline).await,
            [Some("Aline Oliveira".to_owned()), None, Some("Acme Support".to_owned())]
        );
        let mut named = Mailbox::find_of(db, 1, own.id).await.unwrap().unwrap();
        named.set_display_name(db, "Aline, Acme").await.unwrap().unwrap();
        assert_eq!(names(&aline).await[0].as_deref(), Some("Aline, Acme"));

        let readers = readers_of(db, sales).await.unwrap();
        assert_eq!(readers.iter().map(|(user, access)| (user.id, *access)).collect::<Vec<_>>(), [(aline.id, MailboxAccess::Read)]);
        assert!(readers_of(db, billing).await.unwrap().is_empty());
        assert_eq!(readers_of(db, own).await.unwrap().len(), 1);

        // Back to the domain's level, then nothing at all.
        give_mailbox(db, aline.id, billing, None).await.unwrap();
        assert!(read(&aline).await.iter().any(|(address, _)| address == "billing@example.com"));
        give_domain(db, aline.id, &domain, MailboxAccess::Nothing).await.unwrap();
        assert_eq!(read(&aline).await.len(), 2, "her own, and support, given on its own");

        // The super admin reads the mail server's own once it is on.
        toasty::create!(MailServer {
            host: "mail.example.org".to_owned(),
            created_at: now(),
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
        assert_eq!(
            read(&admin).await,
            [
                ("postmaster@mail.example.org".to_owned(), MailboxAccess::Send),
                ("abuse@mail.example.org".to_owned(), MailboxAccess::Send),
            ]
        );
        assert!(read(&aline).await.iter().all(|(address, _)| !address.ends_with("@mail.example.org")));

        // A removed mailbox, a removed domain and a removed user take their grants along.
        let support_id = support.id;
        Mailbox::find_of(db, 1, support_id).await.unwrap().unwrap().remove(db).await.unwrap();
        assert!(grants_of(db, aline.id).await.unwrap().is_empty());
        give_domain(db, aline.id, &domain, MailboxAccess::Read).await.unwrap();
        domain.remove(db).await.unwrap();
        assert!(grants_of(db, aline.id).await.unwrap().is_empty());
        let domain = EmailDomain::add(db, 1, "example.net").await.unwrap().unwrap();
        give_domain(db, aline.id, &domain, MailboxAccess::Read).await.unwrap();
        let aline_id = aline.id;
        assert!(aline.remove(&cx).await.unwrap());
        assert!(grants_of(db, aline_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_inbox_asks_before_writing_to_an_address_that_is_gone() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let member = NewMember {
            first_name: "Aline",
            last_name: "Oliveira",
            email: "aline@example.com",
            inbox: true,
        };
        let (aline, _) = User::add(&cx, &member).await.unwrap().unwrap();
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let own = Mailbox::add(db, 1, domain.id, "aline").await.unwrap().unwrap();
        let key = format!("m{}", own.id);
        let written = |to: &'static str| Written { to, cc: "", subject: "Hi", text: "Hi", answering: None };

        assert_eq!(suppressed(db, &aline, &key, &written("bob@example.net")).await.unwrap(), None);
        Suppression::add(db, "aline@example.com", "bob@example.net", "550 5.1.1 Gone").await.unwrap();
        assert_eq!(
            suppressed(db, &aline, &key, &written("ana@example.net, Bob@example.net")).await.unwrap().as_deref(),
            Some("bob@example.net (550 5.1.1 Gone) did not exist when last written to. Take it out, or send anyway.")
        );
        // A mailbox she does not send from says nothing: sending it fails for its own reason.
        assert_eq!(suppressed(db, &aline, "m999", &written("bob@example.net")).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_reader_moves_a_message_to_spam_and_back() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let member = NewMember {
            first_name: "Aline",
            last_name: "Oliveira",
            email: "aline@example.com",
            inbox: true,
        };
        let (aline, _) = User::add(&cx, &member).await.unwrap().unwrap();
        let domain = EmailDomain::add(db, 1, "example.com").await.unwrap().unwrap();
        let own = Mailbox::add(db, 1, domain.id, "aline").await.unwrap().unwrap();
        let sales = Mailbox::add(db, 1, domain.id, "sales").await.unwrap().unwrap();
        let store = TestStore::new();
        let receiver = Receiver::for_tests(&store, db.clone());
        let mine = receiver.keep_for_tests("bot@spam.example", &["aline@example.com"], "Subject: Win\r\n\r\nWin\r\n").await;
        let theirs = receiver.keep_for_tests("ana@gmail.com", &["sales@example.com"], "Subject: Hi\r\n\r\nHi\r\n").await;
        let own_key = format!("m{}", own.id);
        let ids = async |folder: Folder| {
            receiver
                .received_at("aline@example.com", folder)
                .await
                .unwrap()
                .into_iter()
                .map(|message| (message.id, message.spam))
                .collect::<Vec<_>>()
        };

        mark_spam(db, &receiver, &aline, &own_key, mine, true).await.unwrap().unwrap();
        assert!(ids(Folder::Inbox).await.is_empty());
        assert_eq!(ids(Folder::Spam).await, [(mine, Some("Marked as spam by Aline Oliveira".to_owned()))]);
        mark_spam(db, &receiver, &aline, &own_key, mine, false).await.unwrap().unwrap();
        assert_eq!(ids(Folder::Inbox).await, [(mine, None)]);

        // Not in a mailbox she does not read, nor a message of another mailbox through hers.
        let sales_key = format!("m{}", sales.id);
        assert!(mark_spam(db, &receiver, &aline, &sales_key, theirs, true).await.unwrap().is_err());
        assert!(mark_spam(db, &receiver, &aline, &own_key, theirs, true).await.unwrap().is_err());
        give_mailbox(db, aline.id, &sales, Some(MailboxAccess::Read)).await.unwrap();
        mark_spam(db, &receiver, &aline, &sales_key, theirs, true).await.unwrap().unwrap();
        assert_eq!(receiver.received_at("sales@example.com", Folder::Spam).await.unwrap().len(), 1);
    }
}
