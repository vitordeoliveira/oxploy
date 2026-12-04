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

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mail_parser::MessageParser;

use super::compose;
use super::store::{Email, Outgoing};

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
            Failure::NoSuchAddress => format!("The address {to} does not exist. Check it for a typo."),
            Failure::NoSuchDomain => {
                format!("{domain} does not receive email. Check the part of the address after the @.")
            }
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
