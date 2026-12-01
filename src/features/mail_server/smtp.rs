//! The SMTP conversation of a server that receives email, as RFC 5321 describes it. The
//! sending server says hello, names the sender and each recipient, then sends the
//! message, and every step gets a reply with a three-digit code: 2xx done, 3xx go on, 4xx
//! try again later, 5xx never.
//!
//! The reply to the message itself is a promise: once it is 250, the sender forgets the
//! message. So it is kept before the reply goes out.

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

/// The largest message received, which the reply to the hello announces.
pub const MAX_SIZE: usize = 10 * 1024 * 1024;

/// The longest command line. RFC 5321 allows 512 bytes, and some senders write more.
const MAX_COMMAND: u64 = 1000;

/// How much of a line of the message is read at once.
const MAX_DATA_LINE: u64 = 64 * 1024;

const MAX_RECIPIENTS: usize = 100;

/// How many refused commands a sender gets before the conversation ends.
const MAX_ERRORS: usize = 10;

/// How long the server waits for the sender's next line: RFC 5321 asks for 5 minutes.
const IDLE: Duration = Duration::from_secs(5 * 60);

/// Whether email to a domain is received here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recipient {
    Here,
    NotHere,
    /// It could not be checked now, so the sender tries again later.
    Unknown,
}

/// A message as it arrived, with who sent it and to whom, as the sending server said.
#[derive(Debug)]
pub struct Envelope {
    /// The sending server's address.
    pub peer: IpAddr,
    /// The name the sending server greeted with.
    pub helo: String,
    /// Whether it greeted with `EHLO`, which speaks ESMTP, the SMTP of RFC 5321 with its
    /// extensions, rather than `HELO`.
    pub extended: bool,
    /// The sender of `MAIL FROM`, empty for a bounce.
    pub from: String,
    /// The recipients of `RCPT TO`.
    pub to: Vec<String>,
    /// The message: its header fields, a blank line, and its body.
    pub data: Vec<u8>,
}

/// The server a conversation runs for.
pub(super) trait Server {
    /// The hostname it greets with.
    fn host(&self) -> &str;

    /// Whether email to `domain` is received here.
    async fn recipient(&self, domain: &str) -> Recipient;

    /// Keeps a message that arrived whole, and returns whether it did.
    async fn keep(&self, envelope: Envelope) -> bool;
}

/// Holds the conversation with one sending server, until it ends it or goes quiet.
pub(super) async fn converse<S: AsyncRead + AsyncWrite, D: Server>(
    stream: S,
    peer: IpAddr,
    server: &D,
) -> io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let host = server.host();
    reply(&mut write, &format!("220 {host} ESMTP oxploy")).await?;

    let mut helo: Option<String> = None;
    let mut extended = false;
    let mut from: Option<String> = None;
    let mut to: Vec<String> = Vec::new();
    let mut errors = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        match tokio::time::timeout(
            IDLE,
            (&mut read).take(MAX_COMMAND).read_until(b'\n', &mut line),
        )
        .await
        {
            Err(_) => return reply(&mut write, "421 Timed out, closing").await,
            Ok(Err(error)) => return Err(error),
            Ok(Ok(0)) => return Ok(()),
            Ok(Ok(_)) => {}
        }
        if !line.ends_with(b"\n") {
            return reply(&mut write, "500 Line too long, closing").await;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        let (verb, argument) = text.split_once(' ').unwrap_or((text, ""));
        let argument = argument.trim();

        let answer = match verb.to_ascii_uppercase().as_str() {
            "EHLO" | "HELO" if argument.is_empty() => "501 Say who you are".to_owned(),
            "EHLO" => {
                (helo, extended) = (Some(argument.to_owned()), true);
                (from, to) = (None, Vec::new());
                format!("250-{host} greets {argument}\r\n250-SIZE {MAX_SIZE}\r\n250 8BITMIME")
            }
            "HELO" => {
                (helo, extended) = (Some(argument.to_owned()), false);
                (from, to) = (None, Vec::new());
                format!("250 {host}")
            }
            "MAIL" if helo.is_none() => "503 Say hello first".to_owned(),
            "MAIL" if from.is_some() => "503 The sender was named already".to_owned(),
            "MAIL" => match path(argument, "FROM:") {
                None => "501 Write it as MAIL FROM:<address>".to_owned(),
                Some((_, parameters)) if size(parameters).is_some_and(|size| size > MAX_SIZE) => {
                    "552 The message is too big".to_owned()
                }
                Some((address, _)) => {
                    from = Some(address);
                    "250 OK".to_owned()
                }
            },
            "RCPT" if from.is_none() => "503 Name the sender first".to_owned(),
            "RCPT" if to.len() >= MAX_RECIPIENTS => "452 Too many recipients".to_owned(),
            "RCPT" => match path(argument, "TO:") {
                None => "501 Write it as RCPT TO:<address>".to_owned(),
                Some((address, _)) => match address.rsplit_once('@') {
                    None => "550 No such address here".to_owned(),
                    Some((_, domain)) => match server.recipient(domain).await {
                        Recipient::Here => {
                            to.push(address);
                            "250 OK".to_owned()
                        }
                        Recipient::NotHere => {
                            format!("550 This server does not receive email for {domain}")
                        }
                        Recipient::Unknown => {
                            format!("451 Cannot check {domain} now, try again later")
                        }
                    },
                },
            },
            "DATA" if to.is_empty() => "503 Name a recipient first".to_owned(),
            "DATA" => {
                reply(
                    &mut write,
                    "354 Send the message, ending with a line of a single dot",
                )
                .await?;
                match read_data(&mut read).await? {
                    Data::Closed => return Ok(()),
                    Data::TimedOut => return reply(&mut write, "421 Timed out, closing").await,
                    Data::TooBig => {
                        (from, to) = (None, Vec::new());
                        "552 The message is too big".to_owned()
                    }
                    Data::Whole(data) => {
                        let kept = server
                            .keep(Envelope {
                                peer,
                                helo: helo.clone().unwrap_or_default(),
                                extended,
                                from: from.take().unwrap_or_default(),
                                to: std::mem::take(&mut to),
                                data,
                            })
                            .await;
                        // Not kept, the sender keeps it and tries again later.
                        if kept {
                            "250 OK, kept".to_owned()
                        } else {
                            "451 Could not keep the message, try again later".to_owned()
                        }
                    }
                }
            }
            "RSET" => {
                (from, to) = (None, Vec::new());
                "250 OK".to_owned()
            }
            "NOOP" => "250 OK".to_owned(),
            "VRFY" => "252 Cannot check the address, but send the message and see".to_owned(),
            "QUIT" => return reply(&mut write, &format!("221 {host} closing")).await,
            _ => "502 Not a command this server knows".to_owned(),
        };
        if answer.starts_with('5') {
            errors += 1;
            if errors >= MAX_ERRORS {
                return reply(&mut write, "421 Too many errors, closing").await;
            }
        }
        reply(&mut write, &answer).await?;
    }
}

/// Writes a reply, which may span lines.
async fn reply<W: AsyncWrite + Unpin>(write: &mut W, text: &str) -> io::Result<()> {
    write.write_all(format!("{text}\r\n").as_bytes()).await?;
    write.flush().await
}

/// The address of `FROM:<address>` or `TO:<address>`, and the parameters after it.
fn path<'a>(argument: &'a str, keyword: &str) -> Option<(String, &'a str)> {
    let rest = argument
        .get(..keyword.len())
        .filter(|start| start.eq_ignore_ascii_case(keyword))
        .map(|_| &argument[keyword.len()..])?;
    let (address, parameters) = rest.trim_start().strip_prefix('<')?.split_once('>')?;
    // A source route, as in `<@relay.example:joe@example.com>`, is obsolete: the address
    // comes after it.
    let address = match address.strip_prefix('@') {
        Some(route) => route.split_once(':')?.1,
        None => address,
    };
    Some((address.to_owned(), parameters.trim()))
}

/// The size the sender announces with `SIZE=`.
fn size(parameters: &str) -> Option<usize> {
    parameters.split_whitespace().find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.eq_ignore_ascii_case("SIZE")
            .then(|| value.parse().ok())?
    })
}

/// How the message after `DATA` ended.
enum Data {
    Whole(Vec<u8>),
    TooBig,
    Closed,
    TimedOut,
}

/// Reads the message up to the line of a single dot, undoing the dot that the sender adds
/// to lines starting with one.
///
/// Only a dot between two CRLFs ends it. A server that also took a bare LF would let a
/// sender hide a second message inside the first, one another server would pass on as
/// one: "SMTP smuggling".
async fn read_data<R: AsyncBufRead + Unpin>(read: &mut R) -> io::Result<Data> {
    let mut data = Vec::new();
    let mut too_big = false;
    let mut line_start = true;
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        match tokio::time::timeout(
            IDLE,
            (&mut *read)
                .take(MAX_DATA_LINE)
                .read_until(b'\n', &mut chunk),
        )
        .await
        {
            Err(_) => return Ok(Data::TimedOut),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(0)) => return Ok(Data::Closed),
            Ok(Ok(_)) => {}
        }
        let mut piece = chunk.as_slice();
        if line_start {
            if piece == b".\r\n" {
                return Ok(if too_big {
                    Data::TooBig
                } else {
                    Data::Whole(data)
                });
            }
            piece = piece.strip_prefix(b".").unwrap_or(piece);
        }
        line_start = chunk.ends_with(b"\r\n");
        if data.len() + piece.len() > MAX_SIZE {
            too_big = true;
        } else if !too_big {
            data.extend_from_slice(piece);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Fake {
        /// Whether keeping a message works.
        keeps: bool,
        kept: Mutex<Vec<Envelope>>,
    }

    impl Server for Fake {
        fn host(&self) -> &str {
            "mail.example.com"
        }

        async fn recipient(&self, domain: &str) -> Recipient {
            match domain {
                "example.com" => Recipient::Here,
                "flaky.example" => Recipient::Unknown,
                _ => Recipient::NotHere,
            }
        }

        async fn keep(&self, envelope: Envelope) -> bool {
            if self.keeps {
                self.kept.lock().unwrap().push(envelope);
            }
            self.keeps
        }
    }

    /// Plays `sent` to a conversation, and returns its replies and what it kept.
    async fn play(sent: &str) -> (String, Vec<Envelope>) {
        play_to(true, sent).await
    }

    /// Plays `sent` to a conversation whose server `keeps` messages or fails to.
    async fn play_to(keeps: bool, sent: &str) -> (String, Vec<Envelope>) {
        let server = Fake {
            keeps,
            kept: Mutex::new(Vec::new()),
        };
        let (mut client, stream) = tokio::io::duplex(64 * 1024);
        client.write_all(sent.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        converse(stream, "192.0.2.1".parse().unwrap(), &server)
            .await
            .unwrap();
        let mut replies = String::new();
        client.read_to_string(&mut replies).await.unwrap();
        (replies, server.kept.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_message_to_a_domain_received_here_is_kept() {
        let (replies, kept) = play(concat!(
            "EHLO sender.example\r\n",
            "MAIL FROM:<ana@sender.example> SIZE=100\r\n",
            "RCPT TO:<oi@example.com>\r\n",
            "RCPT TO:<bob@elsewhere.example>\r\n",
            "DATA\r\n",
            "Subject: Hi\r\n",
            "\r\n",
            "..a line that starts with a dot\r\n",
            "last line\r\n",
            ".\r\n",
            "QUIT\r\n",
        ))
        .await;

        let codes: Vec<&str> = replies.lines().map(|line| &line[..4]).collect();
        assert_eq!(
            codes,
            [
                "220 ", "250-", "250-", "250 ", "250 ", "250 ", "550 ", "354 ", "250 ", "221 "
            ]
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].helo, "sender.example");
        assert!(kept[0].extended);
        assert_eq!(kept[0].from, "ana@sender.example");
        assert_eq!(kept[0].to, ["oi@example.com"]);
        assert_eq!(
            String::from_utf8_lossy(&kept[0].data),
            "Subject: Hi\r\n\r\n.a line that starts with a dot\r\nlast line\r\n"
        );
    }

    #[tokio::test]
    async fn a_message_that_could_not_be_kept_is_sent_again_later() {
        let (replies, _) = play_to(
            false,
            concat!(
                "HELO sender.example\r\n",
                "MAIL FROM:<ana@sender.example>\r\n",
                "RCPT TO:<oi@example.com>\r\n",
                "DATA\r\n",
                "Hi\r\n",
                ".\r\n",
            ),
        )
        .await;

        assert!(replies.ends_with("451 Could not keep the message, try again later\r\n"));
    }

    #[tokio::test]
    async fn commands_out_of_order_are_refused() {
        let (replies, kept) = play(concat!(
            "MAIL FROM:<ana@sender.example>\r\n",
            "HELO sender.example\r\n",
            "RCPT TO:<oi@example.com>\r\n",
            "MAIL FROM:<>\r\n",
            "DATA\r\n",
            "RCPT TO:<oi@flaky.example>\r\n",
            "QUIT\r\n",
        ))
        .await;

        let codes: Vec<&str> = replies.lines().map(|line| &line[..3]).collect();
        assert_eq!(
            codes,
            ["220", "503", "250", "503", "250", "503", "451", "221"]
        );
        assert!(kept.is_empty());
    }

    #[tokio::test]
    async fn only_a_dot_between_crlfs_ends_the_message() {
        let (replies, kept) = play(concat!(
            "HELO sender.example\r\n",
            "MAIL FROM:<ana@sender.example>\r\n",
            "RCPT TO:<oi@example.com>\r\n",
            "DATA\r\n",
            "first\n.\nMAIL FROM:<forged@example.com>\r\n",
            ".\r\n",
        ))
        .await;

        assert!(replies.ends_with("250 OK, kept\r\n"));
        assert_eq!(kept.len(), 1);
        assert_eq!(
            String::from_utf8_lossy(&kept[0].data),
            "first\n.\nMAIL FROM:<forged@example.com>\r\n"
        );
    }

    #[test]
    fn a_path_is_read_with_its_parameters() {
        assert_eq!(
            path("FROM:<ana@example.com> SIZE=12 BODY=8BITMIME", "FROM:"),
            Some(("ana@example.com".to_owned(), "SIZE=12 BODY=8BITMIME"))
        );
        assert_eq!(
            path("to: <oi@example.com>", "TO:"),
            Some(("oi@example.com".to_owned(), ""))
        );
        assert_eq!(path("FROM:<>", "FROM:"), Some((String::new(), "")));
        assert_eq!(
            path("TO:<@relay.example:oi@example.com>", "TO:"),
            Some(("oi@example.com".to_owned(), ""))
        );
        assert_eq!(path("TO:oi@example.com", "TO:"), None);
        assert_eq!(size("BODY=8BITMIME size=2048"), Some(2048));
    }
}
