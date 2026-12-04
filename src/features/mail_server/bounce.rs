//! Telling whoever sent a message that it did not reach someone: a bounce.
//!
//! Once a delivery fails for good, refused by the receiving server or given up on after 5
//! days, oxploy writes a notice into the inbox the message came from, as Gmail's Mail
//! Delivery Subsystem does: "Undelivered", with the recipient, what the receiving server
//! answered, and what that means in plain words. It never leaves this server: it is kept
//! in `mail.db` as received by the inbox, and a reply to the message it is about.
//!
//! Notices only ever go to an inbox here, for what it sent. oxploy never writes one to an
//! address elsewhere about a message it received: the sender of spam is forged, so the
//! notice would land on someone who sent nothing, which is called backscatter and puts
//! the server on blocklists.
//!
//! What the receiving server answered says why it refused the message, in the enhanced
//! status code of RFC 3463 when it gives one, as in `550 5.1.1`: the number after the
//! class says what about. `5.1.x` is the address, `5.2.x` its mailbox, `5.7.x` a policy,
//! which is usually about the sending server rather than the address. See [`Failure`].
//!
//! Most refusals come while oxploy is still talking to the receiving server, since it
//! delivers to it directly. Some come later: a server that took the message finds it
//! cannot deliver it, and writes a delivery status notification (DSN, RFC 3464) back to
//! the sender of the envelope, the return path. Each message oxploy sends has a return
//! path of its own, `bounce+<token>@<domain>`, with a code no one can guess: a notice
//! that comes back to it names the very message and recipient, which is called VERP.
//! See [`read_report`]. The return path keeps to the domain of the mailbox, so SPF
//! still checks that domain.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mail_parser::MessageParser;
use toasty::Db;

use super::MailServer;
use super::compose;
use super::forward;
use super::sender::Sender;
use super::store::{Email, Outgoing};
use crate::features::email::{self, Delivery};
use crate::features::suppression::Suppression;

/// What the part before the `@` of a return path starts with, which no mailbox may.
pub const RETURN_PREFIX: &str = "bounce+";

/// How many hexadecimal digits the code of a return path has: 80 random bits.
const TOKEN_LEN: usize = 20;

/// A new code for the return path of a message to send.
pub fn new_token() -> String {
    let mut bytes = [0u8; TOKEN_LEN / 2];
    getrandom::fill(&mut bytes).expect("the system provides random bytes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The sender of `MAIL FROM` for `outgoing`: its return path, at the domain of the
/// mailbox it comes from, or the mailbox itself for a message queued before return paths.
pub fn return_path(outgoing: &Outgoing) -> String {
    match outgoing.mail_from.rsplit_once('@') {
        Some((_, domain)) if !outgoing.token.is_empty() => {
            format!("{RETURN_PREFIX}{}@{domain}", outgoing.token)
        }
        _ => outgoing.mail_from.clone(),
    }
}

/// The code of `address`, when it is a return path: `bounce+<token>@<domain>`.
pub fn token_of(address: &str) -> Option<String> {
    code_after(address, RETURN_PREFIX)
}

/// The code of `address`, when the part before its `@` is `prefix` followed by one, as
/// [`new_token`] makes them.
pub(super) fn code_after(address: &str, prefix: &str) -> Option<String> {
    let (local, _) = address.rsplit_once('@')?;
    let token = local.to_ascii_lowercase().strip_prefix(prefix)?.to_owned();
    (token.len() == TOKEN_LEN && token.chars().all(|c| c.is_ascii_hexdigit())).then_some(token)
}

/// Whether `local_part`, the part of an address before the `@`, is kept for return
/// paths, or for the addresses members reply to copies at (see
/// [`forward`](super::forward)), so that no mailbox takes it.
pub fn is_reserved(local_part: &str) -> bool {
    let local = local_part.to_ascii_lowercase();
    local.starts_with(RETURN_PREFIX) || local.starts_with(forward::REPLY_PREFIX)
}

/// What a delivery status notification says of a recipient it failed for good.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// What the receiving server answered, or the status it gives.
    pub reply: String,
    /// The server that answered, or the one that wrote the notice.
    pub mx: String,
}

/// What `message` says of a recipient it failed for good, when it is a delivery status
/// notification, as RFC 3464 writes one: a `message/delivery-status` part, whose blocks
/// of fields name each recipient with its `Action`, `Status` and `Diagnostic-Code`.
/// `None` for any other message, such as an automatic reply, and for a notice that it
/// was only delayed, or delivered.
pub fn read_report(message: &[u8]) -> Option<Report> {
    let parsed = MessageParser::default().parse(message)?;
    let status = parsed.parts().find(|part| {
        part.content_type().is_some_and(|kind| {
            kind.ctype().eq_ignore_ascii_case("message")
                && kind.subtype().is_some_and(|subtype| subtype.eq_ignore_ascii_case("delivery-status"))
        })
    })?;
    let text = String::from_utf8_lossy(&status.decoded()).into_owned();
    let blocks = blocks(&text);
    let reporting = blocks.iter().find_map(|block| field(block, "reporting-mta"));
    blocks.iter().find_map(|block| {
        field(block, "action")
            .filter(|action| action.eq_ignore_ascii_case("failed"))
            .map(|_| Report {
                reply: field(block, "diagnostic-code")
                    .or_else(|| field(block, "status").map(|status| format!("Status {status}")))
                    .unwrap_or_else(|| "The receiving side says it was not delivered".to_owned()),
                mx: field(block, "remote-mta").or_else(|| reporting.clone()).unwrap_or_default(),
            })
    })
}

/// The blocks of fields of a `message/delivery-status` part, each a list of names in
/// lowercase with their values, folded lines unfolded.
fn blocks(text: &str) -> Vec<Vec<(String, String)>> {
    let mut blocks = Vec::new();
    let mut block: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !block.is_empty() {
                blocks.push(std::mem::take(&mut block));
            }
        } else if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = block.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            block.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    if !block.is_empty() {
        blocks.push(block);
    }
    blocks
}

/// The value of the field `name` in `block`, without the type before a `;`, as in
/// `smtp; 550 5.1.1 …` or `dns; mx.example.com`.
fn field(block: &[(String, String)], name: &str) -> Option<String> {
    block
        .iter()
        .find(|(field, _)| field == name)
        .map(|(_, value)| value.split_once(';').map_or(value.as_str(), |(_, rest)| rest).trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The inbox that email to `address` goes to, if any: the mailbox's, a catch-all's, or
/// one of the mail server's own.
pub async fn inbox_of(db: &Db, host: &str, address: &str) -> toasty::Result<Option<String>> {
    Ok(match email::delivery(db, host, address).await? {
        Delivery::Mailbox(inbox) | Delivery::Server(inbox) | Delivery::CatchAll(inbox) => Some(inbox),
        Delivery::NoSuchMailbox | Delivery::OtherDomain => None,
    })
}

/// Writes into the inbox `outgoing` came from that it did not reach its recipient, as
/// `mx` answered `reply`, and puts the recipient on the suppression list when it is gone.
/// The inbox's members get a copy of the notice, unless `outgoing` was itself a copy for
/// one of them, which would only fail again. An inbox gone since, or a mail server
/// turned off, gets nothing.
pub async fn tell(sender: &Sender, outgoing: &Outgoing, reply: &str, mx: &str) -> Result<(), String> {
    let db = sender.db();
    let Ok(Some(server)) = MailServer::get_in(db).await else {
        return Ok(());
    };
    if Failure::of(reply).is_gone() {
        Suppression::add(db, &outgoing.mail_from, &outgoing.rcpt_to, reply)
            .await
            .map_err(|error| error.to_string())?;
    }
    let Some(inbox) = inbox_of(db, &server.host, &outgoing.mail_from).await.map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let notice = notice(&server.host, &inbox, outgoing, reply, mx, crate::features::project::now());
    let id = sender.store().keep(notice.clone()).await?;
    if outgoing.copy_of.is_none() {
        forward::copies(sender, &server.host, id, &notice, &notice.delivered_to).await?;
    }
    Ok(())
}

/// What a notice oxploy wrote itself holds in place of the address of the server that
/// sent it.
pub const WRITTEN_HERE: &str = "local";

/// Why a delivery failed for good, from what the receiving server answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The address does not exist: `5.1.1` and its kin.
    NoSuchAddress,
    /// The domain does not receive email: `5.1.2`, or `5.1.10` for a null MX record.
    NoSuchDomain,
    /// The mailbox is full: `5.2.2`.
    MailboxFull,
    /// The mailbox is turned off: `5.2.1`.
    MailboxDisabled,
    /// The message is too big for the receiving server: `5.2.3` or `5.3.4`.
    TooBig,
    /// Refused by a policy of the receiving server, such as for this server's reputation
    /// or its authentication: `5.7.x`.
    Policy,
    /// oxploy tried for 5 days, and the receiving server never took the message.
    GaveUp,
    /// Refused for another reason, or one the answer does not say.
    Other,
}

/// What the reply of a delivery given up on starts with.
pub(super) const GAVE_UP: &str = "Gave up after 5 days";

impl Failure {
    /// Whether the address is gone: it does not exist, or its domain receives no email.
    /// Such an address goes on the suppression list.
    pub fn is_gone(self) -> bool {
        matches!(self, Failure::NoSuchAddress | Failure::NoSuchDomain)
    }

    /// Why a delivery failed, from `reply`, what the receiving server answered last.
    pub fn of(reply: &str) -> Failure {
        if reply.starts_with(GAVE_UP) {
            return Failure::GaveUp;
        }
        if let Some((class, subject, detail)) = enhanced_code(reply)
            && class == 5
        {
            match (subject, detail) {
                (1, 0 | 1 | 3 | 6) => return Failure::NoSuchAddress,
                (1, 2 | 10) => return Failure::NoSuchDomain,
                (2, 1) => return Failure::MailboxDisabled,
                (2, 2) => return Failure::MailboxFull,
                (2, 3) | (3, 4) => return Failure::TooBig,
                (7, _) => return Failure::Policy,
                _ => {}
            }
        }
        // Many servers, oxploy's own among them, answer without an enhanced code.
        let reply = reply.to_ascii_lowercase();
        let says = |words: &[&str]| words.iter().any(|word| reply.contains(word));
        if says(&["no such user", "user unknown", "unknown user", "does not exist", "no such address", "recipient not found", "no such recipient"]) {
            Failure::NoSuchAddress
        } else if says(&["mailbox full", "mailbox is full", "over quota", "quota exceeded"]) {
            Failure::MailboxFull
        } else {
            Failure::Other
        }
    }

    /// What it means for the message to `to`, in plain words.
    pub fn explained(self, to: &str) -> String {
        let domain = to.rsplit_once('@').map_or(to, |(_, domain)| domain);
        match self {
            Failure::NoSuchAddress => format!(
                "The address {to} does not exist. Check it for a typo. oxploy sends nothing more to it, unless someone takes it off the suppression list in the panel."
            ),
            Failure::NoSuchDomain => format!(
                "{domain} does not receive email. Check the part of the address after the @. oxploy sends nothing more to it, unless someone takes it off the suppression list in the panel."
            ),
            Failure::MailboxFull => format!("The mailbox of {to} is full. Try again later, or reach them another way."),
            Failure::MailboxDisabled => format!("The mailbox of {to} is turned off, so it receives nothing."),
            Failure::TooBig => "The message is too big for the receiving server.".to_owned(),
            Failure::Policy => "The receiving server refused it by a policy of its own, not for the address. That is usually about this server: its reputation, its address on a blocklist, or the SPF, DKIM and DMARC records of the domain, which the domain's page checks.".to_owned(),
            Failure::GaveUp => "oxploy tried for 5 days, but the receiving server never took the message, or could not be reached. The address may well be right: try again later, or reach them another way.".to_owned(),
            Failure::Other => "The receiving server refused the message for good. What it answered, below, may say why.".to_owned(),
        }
    }
}

/// The enhanced status code in `reply`, as RFC 3463 writes it, such as `5.1.1` in
/// `550-5.1.1 The email account that you tried to reach does not exist`.
fn enhanced_code(reply: &str) -> Option<(u16, u16, u16)> {
    reply
        .split(|c: char| c.is_whitespace() || c == '-' || c == '(' || c == ')' || c == ',' || c == ';')
        .find_map(|word| {
            let mut parts = word.trim_end_matches(['.', ':']).split('.');
            let class: u16 = parts.next()?.parse().ok()?;
            let subject: u16 = parts.next()?.parse().ok()?;
            let detail: u16 = parts.next()?.parse().ok()?;
            (parts.next().is_none() && matches!(class, 2 | 4 | 5) && subject < 1000 && detail < 1000)
                .then_some((class, subject, detail))
        })
}

/// The notice for the inbox at `inbox` that `outgoing`, a message it sent, did not reach
/// its recipient, written by the mail server at `host` at `at` seconds since the Unix
/// epoch. `reply` is what the receiving server answered last, and `mx` that server, if
/// one was reached.
pub fn notice(host: &str, inbox: &str, outgoing: &Outgoing, reply: &str, mx: &str, at: i64) -> Email {
    let parsed = MessageParser::default().parse(&outgoing.message);
    let subject = parsed
        .as_ref()
        .and_then(|message| message.subject())
        .map(str::trim)
        .filter(|subject| !subject.is_empty())
        .unwrap_or("(no subject)")
        .to_owned();
    let original = parsed
        .as_ref()
        .and_then(|message| message.message_id())
        .map(|id| format!("<{id}>"));
    let to = &outgoing.rcpt_to;
    let failure = Failure::of(reply);
    let answered = if mx.is_empty() { "What happened:".to_owned() } else { format!("What {mx} answered:") };
    let text = format!(
        "Your message to {to} was not delivered.\n\n{}\n\n{answered}\n    {}\n\nThe message: {subject}\nSent: {}\n",
        failure.explained(to),
        reply.replace(['\r', '\n'], " "),
        moment(outgoing.queued_at, "%Y-%m-%d %H:%M UTC"),
    );

    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("the system provides random bytes");
    let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut head = String::new();
    head.push_str("Return-Path: <>\r\n");
    head.push_str(&format!("From: Mail Delivery System <postmaster@{host}>\r\n"));
    head.push_str(&format!("To: {inbox}\r\n"));
    head.push_str(&format!("Subject: {}\r\n", compose::encoded(&format!("Undelivered: {subject}"))));
    head.push_str(&format!("Date: {}\r\n", rfc2822(at)));
    head.push_str(&format!("Message-ID: <{id}@{host}>\r\n"));
    if let Some(original) = &original {
        head.push_str(&format!("In-Reply-To: {original}\r\nReferences: {original}\r\n"));
    }
    // RFC 3834: a message written by a machine, which nothing should answer by itself.
    head.push_str("Auto-Submitted: auto-replied\r\n");
    head.push_str("MIME-Version: 1.0\r\n");
    let message = format!("{head}{}\r\n{}", compose::part_head("text/plain"), compose::body(&text));

    Email {
        received_at: at,
        peer: WRITTEN_HERE.to_owned(),
        helo: host.to_owned(),
        mail_from: String::new(),
        rcpt_to: vec![outgoing.mail_from.clone()],
        message: message.into_bytes(),
        delivered_to: vec![inbox.to_owned()],
        spam: None,
    }
}

/// `at`, in seconds since the Unix epoch, in UTC as `format` writes it.
fn moment(at: i64, format: &str) -> String {
    Timestamp::from_second(at)
        .map(|moment| moment.to_zoned(TimeZone::UTC).strftime(format).to_string())
        .unwrap_or_default()
}

/// `at`, in seconds since the Unix epoch, as a `Date` field writes it.
fn rfc2822(at: i64) -> String {
    Timestamp::from_second(at)
        .ok()
        .and_then(|moment| jiff::fmt::rfc2822::to_string(&moment.to_zoned(TimeZone::UTC)).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::mail_server::store::OutgoingState;

    #[test]
    fn a_reply_says_why_a_delivery_failed() {
        for (reply, failure) in [
            ("550-5.1.1 The email account that you tried to reach does not exist.", Failure::NoSuchAddress),
            ("550 5.1.10 RESOLVER.ADR.RecipientNotFound", Failure::NoSuchDomain),
            ("552-5.2.2 The recipient's inbox is out of storage space.", Failure::MailboxFull),
            ("550 5.2.1 Mailbox disabled", Failure::MailboxDisabled),
            ("552 5.3.4 Message size exceeds fixed limit", Failure::TooBig),
            ("550-5.7.26 Unauthenticated email from example.com is not accepted", Failure::Policy),
            ("550 5.7.1 Service unavailable, client host blocked using Spamhaus", Failure::Policy),
            // oxploy's own answer, and others' without an enhanced code.
            ("550 No such address here: nobody@example.com", Failure::NoSuchAddress),
            ("550 User unknown", Failure::NoSuchAddress),
            ("Gave up after 5 days. The last attempt: 451 4.7.1 Greylisted", Failure::GaveUp),
            ("554 Transaction failed", Failure::Other),
        ] {
            assert_eq!(Failure::of(reply), failure, "{reply}");
        }
        // Only an address that is gone goes on the suppression list.
        let gone: Vec<Failure> = [
            Failure::NoSuchAddress, Failure::NoSuchDomain, Failure::MailboxFull, Failure::MailboxDisabled,
            Failure::TooBig, Failure::Policy, Failure::GaveUp, Failure::Other,
        ]
        .into_iter()
        .filter(|failure| failure.is_gone())
        .collect();
        assert_eq!(gone, [Failure::NoSuchAddress, Failure::NoSuchDomain]);
    }

    /// A notice that a message to ana@example.net failed, as Gmail writes one.
    const REPORT: &str = concat!(
        "From: Mail Delivery Subsystem <mailer-daemon@googlemail.com>\r\n",
        "To: bounce+0123456789abcdef0123@example.com\r\n",
        "Subject: Delivery Status Notification (Failure)\r\n",
        "Auto-Submitted: auto-replied\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/report; boundary=\"b1\"; report-type=delivery-status\r\n",
        "\r\n",
        "--b1\r\n",
        "Content-Type: text/plain; charset=UTF-8\r\n",
        "\r\n",
        "Address not found\r\n",
        "--b1\r\n",
        "Content-Type: message/delivery-status\r\n",
        "\r\n",
        "Reporting-MTA: dns; googlemail.com\r\n",
        "Received-From-MTA: dns; mail.example.com\r\n",
        "\r\n",
        "Final-Recipient: rfc822; ana@example.net\r\n",
        "Action: failed\r\n",
        "Status: 5.1.1\r\n",
        "Remote-MTA: dns; mx.example.net. (192.0.2.7)\r\n",
        "Diagnostic-Code: smtp; 550-5.1.1 The email account that you tried to reach does\r\n",
        " not exist.\r\n",
        "--b1--\r\n",
    );

    #[test]
    fn a_notice_of_failure_is_read_and_anything_else_is_not() {
        let report = read_report(REPORT.as_bytes()).unwrap();
        assert_eq!(report.reply, "550-5.1.1 The email account that you tried to reach does not exist.");
        assert_eq!(report.mx, "mx.example.net. (192.0.2.7)");
        assert_eq!(Failure::of(&report.reply), Failure::NoSuchAddress);

        // Only delayed, or no report at all, as an automatic reply.
        let delayed = REPORT.replace("Action: failed", "Action: delayed");
        assert_eq!(read_report(delayed.as_bytes()), None);
        let vacation = "From: ana@example.net\r\nSubject: Out of office\r\nAuto-Submitted: auto-replied\r\n\r\nBack Monday.\r\n";
        assert_eq!(read_report(vacation.as_bytes()), None);

        // Without a Diagnostic-Code, the status says why.
        let bare = REPORT.replace("Diagnostic-Code: smtp; 550-5.1.1 The email account that you tried to reach does\r\n not exist.\r\n", "");
        assert_eq!(read_report(bare.as_bytes()).unwrap().reply, "Status 5.1.1");
    }

    #[test]
    fn a_return_path_names_its_message_at_the_mailboxs_domain() {
        let token = new_token();
        assert_eq!(token.len(), TOKEN_LEN);
        assert_ne!(token, new_token());
        let outgoing = |token: &str| Outgoing {
            queued_at: 0,
            mail_from: "contato@example.com".to_owned(),
            rcpt_to: "ana@example.net".to_owned(),
            message: Vec::new(),
            state: OutgoingState::Queued,
            attempts: 0,
            next_attempt_at: 0,
            finished_at: None,
            reply: String::new(),
            mx: String::new(),
            tls: None,
            token: token.to_owned(),
            copy_of: None,
            answers: None,
            sent_by: String::new(),
        };
        let path = return_path(&outgoing(&token));
        assert_eq!(path, format!("bounce+{token}@example.com"));
        assert_eq!(token_of(&path.to_uppercase()), Some(token));
        // A message queued before return paths keeps its mailbox.
        assert_eq!(return_path(&outgoing("")), "contato@example.com");
        for not_one in ["bounce+short@example.com", "bounce+0123456789abcdef012z@example.com", "contato@example.com"] {
            assert_eq!(token_of(not_one), None, "{not_one}");
        }
        assert!(is_reserved("Bounce+anything") && !is_reserved("bounces"));
    }

    #[test]
    fn a_notice_answers_the_message_in_the_inbox_it_came_from() {
        let sent = concat!(
            "From: Porta Global <contato@example.com>\r\n",
            "To: ana@gmail.com\r\n",
            "Subject: =?UTF-8?Q?Or=C3=A7amento?=\r\n",
            "Message-ID: <abc123@example.com>\r\n",
            "\r\n",
            "Hello\r\n",
        );
        let outgoing = Outgoing {
            queued_at: 1_796_000_000,
            mail_from: "contato@example.com".to_owned(),
            rcpt_to: "ana@gmail.com".to_owned(),
            message: sent.as_bytes().to_vec(),
            state: OutgoingState::Failed,
            attempts: 1,
            next_attempt_at: 0,
            finished_at: None,
            reply: String::new(),
            mx: String::new(),
            tls: None,
            token: new_token(),
            copy_of: None,
            answers: None,
            sent_by: String::new(),
        };
        let reply = "550-5.1.1 The email account that you tried to reach does not exist.";
        let email = notice("mail.example.com", "contato@example.com", &outgoing, reply, "gmail-smtp-in.l.google.com", 1_796_000_100);

        assert_eq!(email.mail_from, "", "a null sender, which nothing answers");
        assert_eq!(email.delivered_to, ["contato@example.com"]);
        assert_eq!(email.peer, WRITTEN_HERE);
        assert!(email.message.is_ascii());
        let parsed = MessageParser::default().parse(&email.message).unwrap();
        assert_eq!(parsed.subject(), Some("Undelivered: Orçamento"));
        assert_eq!(parsed.in_reply_to().and_then(|ids| ids.first()), Some("abc123@example.com"));
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!(from.address(), Some("postmaster@mail.example.com"));
        let text = parsed.body_text(0).unwrap();
        assert!(text.contains("Your message to ana@gmail.com was not delivered."), "{text}");
        assert!(text.contains("The address ana@gmail.com does not exist."), "{text}");
        assert!(text.contains("What gmail-smtp-in.l.google.com answered:"), "{text}");
        assert!(text.contains(reply), "{text}");
    }
}
