//! Writing a message that someone sends from a mailbox, in the panel or from an app: its
//! header fields, with whatever is not plain ASCII in them encoded as RFC 2047 says, its
//! text, its HTML or both as alternatives, in base64, which keeps any language and any
//! line length safe to send, and the DKIM signature of its domain.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::dkim::DkimKey;

/// A message as its writer filled it in.
pub struct Draft<'a> {
    /// The mailbox it comes from, such as `sales@example.com`.
    pub from: &'a str,
    /// The name shown beside it, such as `Ana Silva`, if any.
    pub name: Option<&'a str>,
    pub to: &'a [String],
    pub cc: &'a [String],
    pub subject: &'a str,
    pub text: &'a str,
    /// The same message in HTML, which mail apps show in place of `text`, if any.
    pub html: Option<&'a str>,
    /// Where answers go, when not to `from`.
    pub reply_to: Option<&'a str>,
    /// The Message-ID of the message it answers, as in `<abc@example.com>`.
    pub in_reply_to: Option<&'a str>,
    /// The Message-IDs of the conversation before it, the oldest first.
    pub references: &'a [String],
}

/// The longest a line of base64 text is, as MIME asks.
const LINE: usize = 76;

/// The most bytes of text an encoded word holds, so that it fits on a folded line.
const WORD: usize = 45;

/// The message `draft` describes, sent at `at`, in seconds since the Unix epoch,
/// signed with `key`, the DKIM key of the domain it comes from.
pub fn message(draft: &Draft, key: &DkimKey, at: i64) -> Result<Vec<u8>, String> {
    let date = Timestamp::from_second(at)
        .map(|moment| moment.to_zoned(TimeZone::UTC))
        .ok()
        .and_then(|moment| jiff::fmt::rfc2822::to_string(&moment).ok())
        .unwrap_or_default();
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("the system provides random bytes");
    let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();

    let mut head = String::new();
    let from = match draft.name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{} <{}>", phrase(name), draft.from),
        None => draft.from.to_owned(),
    };
    head.push_str(&format!("From: {from}\r\n"));
    head.push_str(&format!("To: {}\r\n", draft.to.join(",\r\n ")));
    if !draft.cc.is_empty() {
        head.push_str(&format!("Cc: {}\r\n", draft.cc.join(",\r\n ")));
    }
    if let Some(reply_to) = draft.reply_to {
        head.push_str(&format!("Reply-To: {}\r\n", one_line(reply_to)));
    }
    head.push_str(&format!("Subject: {}\r\n", encoded(draft.subject)));
    head.push_str(&format!("Date: {date}\r\n"));
    head.push_str(&format!("Message-ID: <{id}@{}>\r\n", key.domain));
    if let Some(answered) = draft.in_reply_to {
        head.push_str(&format!("In-Reply-To: {}\r\n", one_line(answered)));
        let mut references: Vec<&str> = draft.references.iter().map(String::as_str).collect();
        if !references.contains(&answered) {
            references.push(answered);
        }
        let references: Vec<String> = references.into_iter().map(one_line).collect();
        head.push_str(&format!("References: {}\r\n", references.join("\r\n ")));
    }
    head.push_str("MIME-Version: 1.0\r\n");
    let html = draft.html.filter(|html| !html.trim().is_empty());
    let content = match html {
        None => format!("{}\r\n{}", part_head("text/plain"), body(draft.text)),
        Some(html) if draft.text.trim().is_empty() => format!("{}\r\n{}", part_head("text/html"), body(html)),
        Some(html) => {
            let boundary = format!("=_oxploy_{id}");
            format!(
                "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n{}\r\n{}--{boundary}\r\n{}\r\n{}--{boundary}--\r\n",
                part_head("text/plain"),
                body(draft.text),
                part_head("text/html"),
                body(html),
            )
        }
    };
    let message = format!("{head}{content}");
    let signature = key.sign(message.as_bytes())?;
    Ok(format!("{signature}{message}").into_bytes())
}

/// The subject of a reply to a message with `subject`: it, with `Re: ` before it unless
/// it starts so already.
pub fn reply_subject(subject: &str) -> String {
    let subject = subject.trim();
    if subject.get(..3).is_some_and(|start| start.eq_ignore_ascii_case("re:")) {
        subject.to_owned()
    } else {
        format!("Re: {subject}")
    }
}

/// `text` quoted for a reply, under a line that says who wrote it and when.
pub fn quoted(text: &str, who: &str, when: &str) -> String {
    let lines: Vec<String> = text
        .trim_end()
        .lines()
        .map(|line| if line.is_empty() { ">".to_owned() } else { format!("> {line}") })
        .collect();
    format!("\n\nOn {when}, {who} wrote:\n{}\n", lines.join("\n"))
}

/// `text` on one line, as a header field holds it: a line break would start a field of
/// its own.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ").trim().to_owned()
}

/// `text` as a header field's value: as it is when it is printable ASCII, and otherwise
/// in encoded words of UTF-8 in base64, on folded lines.
pub(super) fn encoded(text: &str) -> String {
    let text = one_line(text);
    if text.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return text;
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf8() > WORD {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
    }
    words.join("\r\n ")
}

/// A name beside an address: quoted when plain ASCII, so that its commas and dots stay
/// part of it, and encoded otherwise.
pub(super) fn phrase(name: &str) -> String {
    let name = one_line(name);
    if name.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        format!("\"{}\"", name.replace(['"', '\\'], ""))
    } else {
        encoded(&name)
    }
}

/// The fields of a part of type `kind` in UTF-8, in base64.
pub(super) fn part_head(kind: &str) -> String {
    format!("Content-Type: {kind}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n")
}

/// `text`, with its lines ended by CRLF, in base64 on lines of [`LINE`] characters.
pub(super) fn body(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let encoded = STANDARD.encode(text.as_bytes());
    let mut lines = String::new();
    for chunk in encoded.as_bytes().chunks(LINE) {
        lines.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        lines.push_str("\r\n");
    }
    lines
}

#[cfg(test)]
mod tests {
    use mail_parser::MessageParser;

    use super::*;

    #[tokio::test]
    async fn a_reply_reads_back_as_it_was_written() {
        let test = crate::db::TestDb::new().await;
        let key = DkimKey::of(&test.db, "example.com").await.unwrap();
        let to = vec!["ana@gmail.com".to_owned(), "bia@gmail.com".to_owned()];
        let references = vec!["<first@gmail.com>".to_owned()];
        let draft = Draft {
            from: "vendas@example.com",
            name: Some("Aline Oliveira, Vendas"),
            to: &to,
            cc: &[],
            subject: "Re: Orçamento da viagem para Lisboa e Porto, em março de 2027",
            text: "Olá, Ana!\nSegue o orçamento.\n\n— Aline",
            html: None,
            reply_to: None,
            in_reply_to: Some("<second@gmail.com>"),
            references: &references,
        };
        let message = message(&draft, &key, 1_796_000_000).unwrap();
        let text = String::from_utf8(message.clone()).unwrap();
        assert!(text.starts_with("DKIM-Signature: "), "signed");
        assert!(text.lines().all(|line| line.len() <= 998), "no line too long for SMTP");
        assert!(text.is_ascii(), "everything encoded");

        let parsed = MessageParser::default().parse(&message).unwrap();
        assert_eq!(parsed.subject(), Some("Re: Orçamento da viagem para Lisboa e Porto, em março de 2027"));
        assert_eq!(parsed.body_text(0).as_deref(), Some("Olá, Ana!\r\nSegue o orçamento.\r\n\r\n— Aline"));
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!((from.name(), from.address()), (Some("Aline Oliveira, Vendas"), Some("vendas@example.com")));
        assert_eq!(parsed.to().unwrap().mailboxes().count(), 2);
        assert_eq!(parsed.in_reply_to().and_then(|ids| ids.first()), Some("second@gmail.com"));
        assert!(text.contains("References: <first@gmail.com>\r\n <second@gmail.com>\r\n"));
    }

    #[tokio::test]
    async fn text_and_html_go_as_alternatives() {
        let test = crate::db::TestDb::new().await;
        let key = DkimKey::of(&test.db, "example.com").await.unwrap();
        let to = vec!["ana@gmail.com".to_owned()];
        let draft = Draft {
            from: "noreply@example.com",
            name: Some("Porta Global"),
            to: &to,
            cc: &[],
            subject: "Sua reserva",
            text: "Reserva confirmada.",
            html: Some("<p>Reserva <b>confirmada</b>.</p>"),
            reply_to: Some("contato@example.com"),
            in_reply_to: None,
            references: &[],
        };
        let message = message(&draft, &key, 1_796_000_000).unwrap();
        let parsed = MessageParser::default().parse(&message).unwrap();
        assert_eq!(parsed.body_text(0).as_deref(), Some("Reserva confirmada."));
        assert_eq!(parsed.body_html(0).as_deref(), Some("<p>Reserva <b>confirmada</b>.</p>"));
        assert_eq!(parsed.reply_to().and_then(|list| list.first()).and_then(|mailbox| mailbox.address().map(str::to_owned)).as_deref(), Some("contato@example.com"));

        let html_only = Draft { text: "", ..draft };
        let parsed_html = message_of(&html_only, &key);
        assert!(parsed_html.contains("Content-Type: text/html; charset=utf-8"));
        assert!(!parsed_html.contains("multipart"));
    }

    fn message_of(draft: &Draft, key: &DkimKey) -> String {
        String::from_utf8(message(draft, key, 1_796_000_000).unwrap()).unwrap()
    }

    #[test]
    fn a_header_cannot_be_split_by_what_is_typed() {
        assert_eq!(encoded("Hi\r\nBcc: x@evil.example"), "Hi  Bcc: x@evil.example");
        assert_eq!(reply_subject("RE: hello"), "RE: hello");
        assert_eq!(reply_subject(" hello "), "Re: hello");
        assert_eq!(reply_subject("Orçamento"), "Re: Orçamento", "no letter cut in two");
        assert_eq!(reply_subject("Ré"), "Re: Ré");
        assert_eq!(quoted("line\n\nnext\n", "Ana", "2026-12-03"), "\n\nOn 2026-12-03, Ana wrote:\n> line\n>\n> next\n");
    }
}
