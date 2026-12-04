//! Copies of what an inbox receives, for its members, and their replies, sent on as the
//! inbox.
//!
//! The members of a mailbox are people's own addresses elsewhere, such as their Gmail or
//! Outlook one. Each gets a copy of what the mailbox receives, so that they read it where
//! they read the rest of their email. The mail server's own mailboxes, postmaster and
//! abuse, have members too.
//!
//! A copy is not the message passed on as it came. Its `From` field names the client,
//! whose domain never let this server send for it, so SPF and DMARC would fail, and the
//! copy would land in spam or be refused. A copy comes from the mailbox instead, signed
//! with the DKIM key of its domain, as Google Groups does:
//! `"Ana Souza via Porta Global" <contato@example.com>`. It keeps what the message says,
//! with its attachments, its subject, its date and its Message-ID, so that a member's
//! mail app puts it in the same conversation as the rest.
//!
//! Its `Reply-To` is an address of its own, `reply+<token>@<domain>`, with the token of
//! its return path. A member who answers the copy from their own address writes to this
//! server, which sends the answer on to the client as the mailbox, in the same
//! conversation, so the client sees only the mailbox's address. The answer is taken only
//! from the member the copy went to, while they still are one, and only signed by their
//! provider with DKIM: otherwise whoever learned the address could send email as the
//! mailbox. See [`reply`].
//!
//! Nothing kept as spam is copied, since a member's provider would learn that this server
//! sends spam, and nothing goes to an address on the suppression list. A copy names its
//! inbox in an `X-Oxploy-Forwarded` field. When it comes back with that field, as it would
//! if a member's provider passed their email on to the mailbox, it is not copied for that
//! inbox again, which would loop.

use mail_parser::{AddressList, MessageParser};
use toasty::Db;

use super::authentication::Authentication;
use super::bounce;
use super::compose;
use super::dkim::DkimKey;
use super::sender::Sender;
use super::smtp::Kept;
use super::store::{Email, Outgoing};
use crate::features::email::{self, Mailbox, MailboxMember, SERVER_MAILBOXES, ServerMailboxMember};
use crate::features::project::now;
use crate::features::suppression::Suppression;

/// What the part before the `@` of the address members reply to starts with. No mailbox
/// may start with it.
pub const REPLY_PREFIX: &str = "reply+";

/// The field in which a copy names the inbox it is from.
const MARK: &str = "X-Oxploy-Forwarded";

/// The header fields that a copy, and an answer sent on, take from the message as they
/// came. The others that describe its content, `Content-Type` and the rest, go too.
const KEPT: [&str; 7] = [
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "Auto-Submitted",
    "MIME-Version",
];

/// The address a member replies to a copy at: `reply+<token>@<domain>`, at the domain of
/// `inbox`, the inbox the copy is from.
pub fn reply_address(token: &str, inbox: &str) -> String {
    let domain = inbox.rsplit_once('@').map_or(inbox, |(_, domain)| domain);
    format!("{REPLY_PREFIX}{token}@{domain}")
}

/// The token of `address`, when it is one members reply to: `reply+<token>@<domain>`.
pub fn reply_token_of(address: &str) -> Option<String> {
    bounce::code_after(address, REPLY_PREFIX)
}

/// The members of the inbox at `inbox`, on the mail server at `host`, in alphabetical
/// order: those of the mailbox with that address, or of one of the mail server's own.
pub async fn members_of(db: &Db, host: &str, inbox: &str) -> toasty::Result<Vec<String>> {
    let mut db = db.clone();
    let inbox = inbox.to_ascii_lowercase();
    let mut members: Vec<String> = match inbox.rsplit_once('@') {
        Some((local, domain)) if domain == host && SERVER_MAILBOXES.contains(&local) => {
            ServerMailboxMember::filter_by_mailbox(local)
                .exec(&mut db)
                .await?
                .into_iter()
                .map(|member| member.address)
                .collect()
        }
        _ => match Mailbox::filter_by_address(&inbox).first().exec(&mut db).await? {
            Some(mailbox) => MailboxMember::filter_by_mailbox_id(mailbox.id)
                .exec(&mut db)
                .await?
                .into_iter()
                .map(|member| member.address)
                .collect(),
            None => Vec::new(),
        },
    };
    members.sort();
    members.dedup();
    Ok(members)
}

/// The display name of the mailbox at `inbox`, if it has one.
async fn display_name_of(db: &Db, inbox: &str) -> toasty::Result<Option<String>> {
    Ok(Mailbox::filter_by_address(inbox.to_ascii_lowercase())
        .first()
        .exec(&mut db.clone())
        .await?
        .and_then(|mailbox| mailbox.display_name))
}

/// Sends a copy of `email`, kept as `id`, to the members of each of `inboxes`, which it
/// went to. Each member gets one copy, from the first of them they are a member of, and
/// none of what they sent themselves. Returns how many were queued, or why they could not
/// be.
///
/// The members of an inbox whose domain does not publish its DKIM key yet get nothing,
/// since a copy unsigned would land in their spam.
pub(super) async fn copies(sender: &Sender, host: &str, id: u64, email: &Email, inboxes: &[String]) -> Result<usize, String> {
    if email.spam.is_some() || inboxes.is_empty() {
        return Ok(0);
    }
    let db = sender.db();
    let (fields, _) = split(&email.message);
    let marked: Vec<String> = fields
        .iter()
        .filter(|field| field.is(MARK))
        .map(|field| String::from_utf8_lossy(field.value(&email.message)).trim().to_ascii_lowercase())
        .collect();
    let author = MessageParser::default()
        .parse_headers(&email.message)
        .and_then(|message| first_address(message.from()))
        .map(|(_, address)| address);
    // A notice this server wrote has nobody to answer.
    let answerable = email.peer != bounce::WRITTEN_HERE
        && !email.mail_from.is_empty()
        && client_of(&email.message, &email.mail_from).is_some();
    let failed = |error: toasty::Error| error.to_string();

    let mut done: Vec<String> = Vec::new();
    for inbox in inboxes {
        if marked.contains(&inbox.to_ascii_lowercase()) {
            continue;
        }
        let mut members = members_of(db, host, inbox).await.map_err(failed)?;
        members.retain(|member| {
            !done.contains(member)
                && author.as_deref() != Some(member.as_str())
                && !member.eq_ignore_ascii_case(&email.mail_from)
        });
        let gone = Suppression::among(db, inbox, &members).await.map_err(failed)?;
        members.retain(|member| !gone.iter().any(|entry| entry.address == *member));
        if members.is_empty() {
            continue;
        }
        let domain = inbox.rsplit_once('@').map_or("", |(_, domain)| domain);
        let key = match sender.signing_key(domain).await.map_err(failed)? {
            Ok(key) => key,
            Err(problem) => {
                eprintln!("oxploy: the members of {inbox} got no copy of a message: {problem}");
                continue;
            }
        };
        let local = inbox.split('@').next().unwrap_or_default();
        let label = display_name_of(db, inbox).await.map_err(failed)?.unwrap_or_else(|| local.to_owned());
        for member in members {
            let token = bounce::new_token();
            let reply_to = answerable.then(|| reply_address(&token, inbox));
            let at = now();
            let message = copy(&email.message, inbox, &label, &member, reply_to.as_deref(), &key, at)?;
            sender.store().queue_copy(inbox.clone(), member.clone(), message, token, id, at).await?;
            done.push(member);
        }
    }
    if !done.is_empty() {
        sender.wake();
    }
    Ok(done.len())
}

/// A copy of `message`, which went to the inbox at `inbox`, for `member`: from the inbox
/// under `label`, its display name or the part of its address before the `@`, with
/// replies going to `reply_to` if given, signed with `key` at `at`, in seconds since the
/// Unix epoch.
fn copy(
    message: &[u8],
    inbox: &str,
    label: &str,
    member: &str,
    reply_to: Option<&str>,
    key: &DkimKey,
    at: i64,
) -> Result<Vec<u8>, String> {
    let (fields, body) = split(message);
    let author = MessageParser::default()
        .parse_headers(message)
        .and_then(|message| first_address(message.from()));
    let who = match &author {
        Some((Some(name), _)) => name.clone(),
        Some((None, address)) => address.clone(),
        None => "Someone".to_owned(),
    };
    let mut head = String::new();
    head.push_str(&format!("From: {} <{inbox}>\r\n", compose::phrase(&format!("{who} via {label}"))));
    if let Some(reply_to) = reply_to {
        head.push_str(&format!("Reply-To: {} <{reply_to}>\r\n", compose::phrase(&who)));
    }
    head.push_str(&format!("To: {member}\r\n"));
    let mut head = head.into_bytes();
    for field in &fields {
        if field.is("From") {
            head.extend_from_slice(b"X-Original-From:");
            head.extend_from_slice(field.value(message));
            ends_line(&mut head);
        } else if field.is(MARK) || field.describes_content() || KEPT.iter().any(|name| field.is(name)) {
            head.extend_from_slice(field.raw(message));
            ends_line(&mut head);
        }
    }
    if !fields.iter().any(|field| field.is("Date")) {
        head.extend_from_slice(format!("Date: {}\r\n", date(at)).as_bytes());
    }
    if !fields.iter().any(|field| field.is("Message-ID")) {
        head.extend_from_slice(format!("Message-ID: <{}@{}>\r\n", bounce::new_token(), key.domain).as_bytes());
    }
    head.extend_from_slice(format!("{MARK}: {inbox}\r\n\r\n").as_bytes());
    head.extend_from_slice(body);
    signed(head, key)
}

/// An answer a member wrote to a copy, to send on to the client as the inbox.
#[derive(Debug)]
pub(super) struct Answer {
    /// The inbox it goes out from.
    pub from: String,
    /// The client: whoever wrote the message the copy was of.
    pub to: String,
    /// The answer as it goes out, signed.
    pub message: Vec<u8>,
    /// The member who wrote it, and the message it answers.
    pub author: super::store::Author,
}

/// What to send on of `data`, which came to the address members reply to `copy` at, with
/// what the checks of who sent it found: the answer to send to the client as the inbox
/// the copy is from, or `None` for an automatic reply, such as the member's
/// out-of-office one, which goes nowhere.
///
/// Refused when it does not come from the member the copy went to: its `From` field names
/// someone else, their provider did not sign it with DKIM, or they are no longer a
/// member.
pub(super) async fn reply(
    sender: &Sender,
    host: &str,
    copy: &Outgoing,
    data: &[u8],
    authentication: Option<&Authentication>,
) -> Result<Option<Answer>, Kept> {
    let refused = |reason: String| Err(Kept::Refused(reason));
    let later = |what: &str, error: String| {
        eprintln!("oxploy: could not {what}: {error}");
        Err(Kept::Later)
    };
    let inbox = &copy.mail_from;
    let member = &copy.rcpt_to;
    let Some(parsed) = MessageParser::default().parse_headers(data) else {
        return refused("The message has no header".to_owned());
    };
    if is_automatic(data) {
        return Ok(None);
    }

    let from = first_address(parsed.from()).map(|(_, address)| address);
    if from.as_deref() != Some(member.as_str()) {
        return refused(format!("{inbox} takes replies here only from the member the message was copied to"));
    }
    let Some(authentication) = authentication else {
        return later("check who sent a reply to a copy", "this server's DNS resolver is not set up".to_owned());
    };
    let domain = member.rsplit_once('@').map_or("", |(_, domain)| domain);
    if !signed_by(authentication, domain) {
        return refused(format!(
            "{domain} did not sign the reply with DKIM, so oxploy cannot tell it came from {member}, and does not send it on as {inbox}"
        ));
    }
    match members_of(sender.db(), host, inbox).await {
        Ok(members) if members.contains(member) => {}
        Ok(_) => return refused(format!("{member} is no longer a member of {inbox}")),
        Err(error) => return later("read the members of an inbox", error.to_string()),
    }
    let Some(original) = copy.copy_of else {
        return refused("This address takes no replies".to_owned());
    };
    let original = match sender.store().one_for(inbox.clone(), original).await {
        Ok(Some(original)) => original,
        Ok(None) => return refused("The message this answers is no longer here".to_owned()),
        Err(error) => return later("read the message a reply answers", error),
    };
    let Some(client) = client_of(&original.message, &original.mail_from) else {
        return refused("The message this answers has no address to reply to".to_owned());
    };
    let inbox_domain = inbox.rsplit_once('@').map_or("", |(_, domain)| domain);
    let key = match sender.signing_key(inbox_domain).await {
        Ok(Ok(key)) => key,
        Ok(Err(problem)) => return refused(problem),
        Err(error) => return later("read a DKIM key", error.to_string()),
    };
    let name = match display_name_of(sender.db(), inbox).await {
        Ok(name) => name,
        Err(error) => return later("read the name of a mailbox", error.to_string()),
    };
    match answer(data, inbox, name.as_deref(), &client, &original.message, &key, now()) {
        Ok(message) => Ok(Some(Answer {
            from: inbox.clone(),
            to: client.1,
            message,
            author: super::store::Author {
                answers: copy.copy_of,
                by: member.clone(),
            },
        })),
        Err(problem) => refused(format!("The answer could not be signed: {problem}")),
    }
}

/// Whether `message` was written by a machine, such as an out-of-office reply: it says
/// so in its `Auto-Submitted` field, as RFC 3834 asks, or in the older `Precedence` one.
fn is_automatic(message: &[u8]) -> bool {
    let (fields, _) = split(message);
    fields.iter().any(|field| {
        let value = String::from_utf8_lossy(field.value(message)).to_ascii_lowercase();
        let value = value.split(';').next().unwrap_or_default().trim().to_owned();
        (field.is("Auto-Submitted") && value != "no")
            || (field.is("Precedence") && ["bulk", "junk", "list", "auto_reply"].contains(&value.as_str()))
    })
}

/// Whether a DKIM signature of `domain` passed, or of a domain it is under, as DMARC
/// counts one aligned.
fn signed_by(authentication: &Authentication, domain: &str) -> bool {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    authentication.dkim.iter().any(|signature| {
        let signer = signature.verdict.domain.trim_end_matches('.').to_ascii_lowercase();
        signature.verdict.result == "pass"
            && !signer.is_empty()
            && (domain == signer || domain.ends_with(&format!(".{signer}")))
    })
}

/// The answer `data`, which a member wrote, as the inbox at `inbox` sends it on, under
/// `name` if given, to `client`, with their name if known: what the member wrote, in the
/// conversation of `original`, the message they answer. Signed with `key` at `at`.
fn answer(
    data: &[u8],
    inbox: &str,
    name: Option<&str>,
    client: &(Option<String>, String),
    original: &[u8],
    key: &DkimKey,
    at: i64,
) -> Result<Vec<u8>, String> {
    let (fields, body) = split(data);
    let has = |name: &str| fields.iter().any(|field| field.is(name));
    let mut head = String::new();
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => head.push_str(&format!("From: {} <{inbox}>\r\n", compose::phrase(name))),
        None => head.push_str(&format!("From: {inbox}\r\n")),
    }
    match &client.0 {
        Some(name) => head.push_str(&format!("To: {} <{}>\r\n", compose::phrase(name), client.1)),
        None => head.push_str(&format!("To: {}\r\n", client.1)),
    }
    head.push_str(&format!("Date: {}\r\n", date(at)));
    head.push_str(&format!("Message-ID: <{}@{}>\r\n", bounce::new_token(), key.domain));
    if !has("Subject") {
        let subject = MessageParser::default()
            .parse_headers(original)
            .and_then(|message| message.subject().map(str::to_owned))
            .unwrap_or_default();
        head.push_str(&format!("Subject: {}\r\n", compose::encoded(&compose::reply_subject(&subject))));
    }
    if !has("In-Reply-To") {
        let (id, mut references) = crate::features::inbox::conversation(original);
        if let Some(id) = id {
            references.push(id.clone());
            head.push_str(&format!("In-Reply-To: {id}\r\nReferences: {}\r\n", references.join("\r\n ")));
        }
    }
    let mut head = head.into_bytes();
    for field in &fields {
        let kept = ["Subject", "In-Reply-To", "References", "MIME-Version"].iter().any(|name| field.is(name));
        if kept || field.describes_content() {
            head.extend_from_slice(field.raw(data));
            ends_line(&mut head);
        }
    }
    head.extend_from_slice(b"\r\n");
    head.extend_from_slice(body);
    signed(head, key)
}

/// Whom a reply to `message`, which `mail_from` sent, goes to: the first address of its
/// `Reply-To` field, or else of its `From` field, or else `mail_from`, with their name if
/// the field gives one. `None` when there is no address to reply to.
fn client_of(message: &[u8], mail_from: &str) -> Option<(Option<String>, String)> {
    let parsed = MessageParser::default().parse_headers(message);
    let found = parsed.as_ref().and_then(|message| {
        first_address(message.reply_to()).or_else(|| first_address(message.from()))
    });
    match found {
        Some(found) => Some(found),
        None => email::recipient(mail_from).ok().map(|address| (None, address)),
    }
}

/// The name, if any, and the address in lowercase of the first mailbox of `list`, when it
/// has an address.
fn first_address(list: Option<AddressList<'_>>) -> Option<(Option<String>, String)> {
    let mailbox = list?.first()?;
    let address = email::recipient(mailbox.address()?).ok()?;
    let name = mailbox.name().map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned);
    Some((name, address))
}

/// `head`, a message without a signature, with the DKIM signature of `key` on top.
fn signed(head: Vec<u8>, key: &DkimKey) -> Result<Vec<u8>, String> {
    let mut message = key.sign(&head)?.into_bytes();
    message.extend_from_slice(&head);
    Ok(message)
}

/// `at`, in seconds since the Unix epoch, as a `Date` field writes it.
fn date(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .map(|moment| moment.to_zoned(jiff::tz::TimeZone::UTC))
        .ok()
        .and_then(|moment| jiff::fmt::rfc2822::to_string(&moment).ok())
        .unwrap_or_default()
}

/// Ends what `head` holds with a line break, unless it does already.
fn ends_line(head: &mut Vec<u8>) {
    if !head.ends_with(b"\n") {
        head.extend_from_slice(b"\r\n");
    }
}

/// A header field of a message, as it came: where its text starts and ends, from its
/// name to the line break that ends it, folded lines included.
struct Field {
    name: String,
    start: usize,
    end: usize,
}

impl Field {
    /// Whether it is the field `name`, whatever its case.
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Whether it describes the content, as `Content-Type` and `Content-Transfer-Encoding`
    /// do, so that it goes with the body.
    fn describes_content(&self) -> bool {
        self.name.len() > 8 && self.name[..8].eq_ignore_ascii_case("content-")
    }

    /// Its whole text in `message`.
    fn raw<'a>(&self, message: &'a [u8]) -> &'a [u8] {
        &message[self.start..self.end]
    }

    /// Its text after the colon, folded lines and line break included.
    fn value<'a>(&self, message: &'a [u8]) -> &'a [u8] {
        let raw = self.raw(message);
        let colon = raw.iter().position(|&byte| byte == b':').map_or(raw.len(), |at| at + 1);
        &raw[colon..]
    }
}

/// The header fields of `message`, in their order, and its body: what follows the blank
/// line after them.
fn split(message: &[u8]) -> (Vec<Field>, &[u8]) {
    let mut fields: Vec<Field> = Vec::new();
    let mut at = 0;
    while at < message.len() {
        let end = message[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(message.len(), |found| at + found + 1);
        let line = &message[at..end];
        if line == b"\r\n" || line == b"\n" {
            return (fields, &message[end..]);
        }
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            if let Some(last) = fields.last_mut() {
                last.end = end;
            }
        } else if let Some(colon) = line.iter().position(|&byte| byte == b':') {
            fields.push(Field {
                name: String::from_utf8_lossy(&line[..colon]).trim().to_owned(),
                start: at,
                end,
            });
        }
        at = end;
    }
    (fields, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::mail_server::authentication::{Signature, Verdict};

    /// A message from a client, as it came to contato@example.com.
    const ASKED: &str = concat!(
        "Return-Path: <ana@cliente.example>\r\n",
        "Received: from mail.cliente.example ([192.0.2.9])\r\n\tby mail.example.com with ESMTPS;\r\n\tThu, 3 Dec 2026 12:00:00 +0000\r\n",
        "DKIM-Signature: v=1; a=rsa-sha256; d=cliente.example; s=x;\r\n\tb=abc\r\n",
        "From: =?UTF-8?Q?Ana_Concei=C3=A7=C3=A3o?= <Ana@Cliente.example>\r\n",
        "To: contato@example.com\r\n",
        "Cc: bia@cliente.example\r\n",
        "Subject: =?UTF-8?Q?Or=C3=A7amento?=\r\n",
        "Date: Thu, 3 Dec 2026 11:59:00 -0300\r\n",
        "Message-ID: <first@cliente.example>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed;\r\n boundary=\"b1\"\r\n",
        "\r\n",
        "--b1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Quanto custa?\r\n",
        "--b1\r\n",
        "Content-Type: application/pdf; name=\"roteiro.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "JVBERi0=\r\n",
        "--b1--\r\n",
    );

    #[tokio::test]
    async fn a_copy_comes_from_the_inbox_and_keeps_what_the_message_said() {
        let test = crate::db::TestDb::new().await;
        let key = DkimKey::of(&test.db, "example.com").await.unwrap();
        let reply_to = reply_address("0123456789abcdef0123", "contato@example.com");
        let copy = copy(ASKED.as_bytes(), "contato@example.com", "Porta Global", "vitor@gmail.com", Some(&reply_to), &key, 1_796_000_000).unwrap();
        let text = String::from_utf8(copy.clone()).unwrap();
        assert!(text.starts_with("DKIM-Signature: "), "signed by the inbox's domain");
        assert!(!text.contains("d=cliente.example"), "without the client's signature");
        assert!(!text.contains("Received:") && !text.contains("Return-Path:") && !text.contains("Cc:"));
        assert!(text.contains("X-Original-From: =?UTF-8?Q?Ana_Concei=C3=A7=C3=A3o?= <Ana@Cliente.example>\r\n"));
        assert!(text.contains("\r\nX-Oxploy-Forwarded: contato@example.com\r\n"));
        assert!(text.ends_with(&ASKED[ASKED.find("\r\n\r\n").unwrap()..]), "the body as it came");

        let parsed = MessageParser::default().parse(&copy).unwrap();
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!((from.name(), from.address()), (Some("Ana Conceição via Porta Global"), Some("contato@example.com")));
        let reply_to = parsed.reply_to().unwrap().first().unwrap();
        assert_eq!(reply_to.name(), Some("Ana Conceição"));
        assert_eq!(reply_to.address(), Some("reply+0123456789abcdef0123@example.com"));
        assert_eq!(parsed.to().unwrap().first().unwrap().address(), Some("vitor@gmail.com"));
        assert_eq!(parsed.subject(), Some("Orçamento"));
        assert_eq!(parsed.message_id(), Some("first@cliente.example"), "the same conversation");
        assert_eq!(parsed.attachments().count(), 1);

        // A notice has nobody to answer, and a sender without a name shows its address.
        let bare = ASKED.replace("=?UTF-8?Q?Ana_Concei=C3=A7=C3=A3o?= <Ana@Cliente.example>", "ana@cliente.example");
        let copy = super::copy(bare.as_bytes(), "contato@example.com", "Porta Global", "vitor@gmail.com", None, &key, 1_796_000_000).unwrap();
        let parsed = MessageParser::default().parse(&copy).unwrap();
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!(from.name(), Some("ana@cliente.example via Porta Global"));
        assert!(parsed.reply_to().is_none());
    }

    /// A reply Vitor wrote in Gmail to his copy.
    const REPLIED: &str = concat!(
        "DKIM-Signature: v=1; a=rsa-sha256; d=gmail.com; s=20230601;\r\n\tb=xyz\r\n",
        "From: Vitor de Oliveira <vitor@gmail.com>\r\n",
        "To: =?UTF-8?Q?Ana_Concei=C3=A7=C3=A3o?= <reply+0123456789abcdef0123@example.com>\r\n",
        "Cc: chefe@gmail.com\r\n",
        "Subject: =?UTF-8?Q?Re=3A_Or=C3=A7amento?=\r\n",
        "Date: Thu, 3 Dec 2026 12:30:00 -0300\r\n",
        "Message-ID: <CAB123@mail.gmail.com>\r\n",
        "In-Reply-To: <first@cliente.example>\r\n",
        "References: <first@cliente.example>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/plain; charset=\"UTF-8\"\r\n",
        "\r\n",
        "Custa 100 reais.\r\n",
    );

    #[tokio::test]
    async fn an_answer_goes_to_the_client_as_the_inbox_in_the_same_conversation() {
        let test = crate::db::TestDb::new().await;
        let key = DkimKey::of(&test.db, "example.com").await.unwrap();
        let client = client_of(ASKED.as_bytes(), "ana@cliente.example").unwrap();
        assert_eq!(client, (Some("Ana Conceição".to_owned()), "ana@cliente.example".to_owned()));
        let answer = answer(REPLIED.as_bytes(), "contato@example.com", Some("Porta Global"), &client, ASKED.as_bytes(), &key, 1_796_000_000).unwrap();
        let text = String::from_utf8(answer.clone()).unwrap();
        assert!(!text.contains("gmail"), "nothing of the member's own address: {text}");
        assert!(text.starts_with("DKIM-Signature: ") && text.contains("d=example.com"));

        let parsed = MessageParser::default().parse(&answer).unwrap();
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!((from.name(), from.address()), (Some("Porta Global"), Some("contato@example.com")));
        let to: Vec<_> = parsed.to().unwrap().mailboxes().map(|to| to.address().unwrap().to_owned()).collect();
        assert_eq!(to, ["ana@cliente.example"], "only the client, not the member's Cc");
        assert!(parsed.cc().is_none());
        assert_eq!(parsed.subject(), Some("Re: Orçamento"));
        assert_eq!(parsed.in_reply_to().and_then(|ids| ids.first()), Some("first@cliente.example"));
        assert_eq!(parsed.body_text(0).as_deref(), Some("Custa 100 reais.\r\n"));

        // A reply without a subject or the conversation's fields gets them from the message
        // it answers.
        let bare = "From: vitor@gmail.com\r\n\r\nOk\r\n";
        let answer = super::answer(bare.as_bytes(), "contato@example.com", None, &client, ASKED.as_bytes(), &key, 1_796_000_000).unwrap();
        let parsed = MessageParser::default().parse(&answer).unwrap();
        assert_eq!(parsed.subject(), Some("Re: Orçamento"));
        assert_eq!(parsed.in_reply_to().and_then(|ids| ids.first()), Some("first@cliente.example"));
        assert_eq!(parsed.from().unwrap().first().unwrap().name(), None);
    }

    #[test]
    fn only_a_signature_of_the_members_provider_vouches_for_a_reply() {
        let signed = |result: &str, domain: &str| Authentication {
            spf: Verdict { result: "pass".to_owned(), domain: "gmail.com".to_owned(), reason: String::new() },
            dkim: vec![Signature {
                verdict: Verdict { result: result.to_owned(), domain: domain.to_owned(), reason: String::new() },
                selector: "s".to_owned(),
            }],
            dmarc: Verdict { result: "pass".to_owned(), domain: "gmail.com".to_owned(), reason: String::new() },
            policy: "none".to_owned(),
        };
        assert!(signed_by(&signed("pass", "gmail.com"), "gmail.com"));
        assert!(signed_by(&signed("pass", "Example.com"), "mail.example.com"), "a domain it is under");
        assert!(!signed_by(&signed("fail", "gmail.com"), "gmail.com"));
        assert!(!signed_by(&signed("pass", "evil.example"), "gmail.com"));
        assert!(!signed_by(&signed("pass", "ail.com"), "gmail.com"));
        assert!(!signed_by(&signed("pass", ""), "gmail.com"));
    }

    #[test]
    fn an_out_of_office_reply_is_told_from_one_a_person_wrote() {
        assert!(!is_automatic(REPLIED.as_bytes()));
        assert!(is_automatic(b"Auto-Submitted: auto-replied\r\n\r\nAway\r\n"));
        assert!(is_automatic(b"auto-submitted: Auto-Generated; owner-email=x@example.com\r\n\r\n"));
        assert!(is_automatic(b"Precedence: bulk\r\n\r\n"));
        assert!(!is_automatic(b"Auto-Submitted: no\r\n\r\nHi\r\n"));
    }

    #[test]
    fn a_reply_address_is_kept_apart_from_any_mailbox() {
        let address = reply_address("0123456789abcdef0123", "contato@example.com");
        assert_eq!(address, "reply+0123456789abcdef0123@example.com");
        assert_eq!(reply_token_of(&address.to_uppercase()).as_deref(), Some("0123456789abcdef0123"));
        assert_eq!(reply_token_of("reply+short@example.com"), None);
        assert_eq!(bounce::token_of(&address), None, "no return path");
        assert!(bounce::is_reserved("Reply+anything") && !bounce::is_reserved("replies"));
    }

    #[test]
    fn the_fields_are_read_as_they_came() {
        let (fields, body) = split(b"A: 1\r\nB: 2\r\n  more\r\nbroken line\r\nC:3\r\n\r\nbody\r\n");
        let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(names, ["A", "B", "C"]);
        let message = b"A: 1\r\nB: 2\r\n  more\r\nbroken line\r\nC:3\r\n\r\nbody\r\n";
        assert_eq!(fields[1].raw(message), b"B: 2\r\n  more\r\n");
        assert_eq!(fields[1].value(message), b" 2\r\n  more\r\n");
        assert_eq!(body, b"body\r\n");
        let (fields, body) = split(b"Subject: no body");
        assert_eq!((fields.len(), body), (1, &b""[..]));
    }
}
