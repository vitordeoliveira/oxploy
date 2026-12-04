//! The SMTP conversation of a server that receives email, as RFC 5321 describes it. The
//! sending server says hello, names the sender and each recipient, then sends the
//! message, and every step gets a reply with a three-digit code: 2xx done, 3xx go on, 4xx
//! try again later, 5xx never.
//!
//! The reply to the message itself is a promise: once it is 250, the sender forgets the
//! message. So it is kept before the reply goes out.
//!
//! The conversation starts unencrypted. Once the server has a certificate, the reply to
//! the hello offers `STARTTLS`, as RFC 3207 describes: the sender asks for it, the two
//! make a TLS handshake over the same connection, and the conversation starts over,
//! encrypted, with a new hello.

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{CommonState, ProtocolVersion};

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

/// How long a sending server refused as it connects may stay, to say QUIT.
const TURNED_AWAY: Duration = Duration::from_secs(30);

/// How long the TLS handshake after `STARTTLS` may take.
const HANDSHAKE: Duration = Duration::from_secs(60);

/// Whether email to an address is received here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recipient {
    Here,
    /// The domain is received here, but the address is not.
    NoSuchAddress,
    /// The domain is not received here.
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
    /// The TLS the message came over, after `STARTTLS`, as in
    /// `version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`. `None` when it came unencrypted.
    pub tls: Option<String>,
    /// The sender of `MAIL FROM`, empty for a bounce.
    pub from: String,
    /// The recipients of `RCPT TO`.
    pub to: Vec<String>,
    /// The message: its header fields, a blank line, and its body.
    pub data: Vec<u8>,
    /// Why a blocklist lists the sending server's address, if it does.
    pub listed: Option<String>,
}

/// What the server makes of the address a sending server connects from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screening {
    /// Nothing against it.
    Clear,
    /// A blocklist lists it, for the reason given: its messages are kept as spam.
    Listed(String),
    /// It is refused, for the reason given: the greeting says so, and nothing but `QUIT`
    /// is answered after it.
    Refused(String),
}

/// What became of a message that arrived whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// It is on disk for good.
    Yes,
    /// It could not be kept now, so the sender keeps it and tries again later.
    Later,
    /// It is refused for good, for the reason given, which the sending server passes on
    /// to whoever sent it.
    Refused(String),
}

/// The server a conversation runs for.
pub(super) trait Server {
    /// The hostname it greets with.
    fn host(&self) -> &str;

    /// What `STARTTLS` needs: the host's certificate, once there is one.
    fn tls(&self) -> Option<TlsAcceptor>;

    /// What it makes of the address `peer` connects from, before it greets it.
    async fn screen(&self, _peer: IpAddr) -> Screening {
        Screening::Clear
    }

    /// Whether email to `address` is received here.
    async fn recipient(&self, address: &str) -> Recipient;

    /// Keeps a message that arrived whole, or refuses it, and says which.
    async fn keep(&self, envelope: Envelope) -> Kept;
}

/// Holds the conversation with one sending server, until it ends it or goes quiet.
pub(super) async fn converse<S, D>(stream: S, peer: IpAddr, server: &D) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    D: Server,
{
    let mut stream = BufReader::new(stream);
    let listed = match server.screen(peer).await {
        Screening::Clear => None,
        Screening::Listed(why) => Some(why),
        Screening::Refused(why) => return turn_away(&mut stream, &why).await,
    };
    reply(&mut stream, &format!("220 {} ESMTP oxploy", server.host())).await?;
    let acceptor = server.tls();
    let Next::StartTls = talk(&mut stream, peer, server, acceptor.is_some(), None, &listed).await? else {
        return Ok(());
    };
    let Some(acceptor) = acceptor else {
        return Ok(());
    };
    let Ok(Ok(stream)) =
        tokio::time::timeout(HANDSHAKE, acceptor.accept(stream.into_inner())).await
    else {
        // A sender whose handshake fails sends again later, maybe unencrypted.
        return Ok(());
    };
    let tls = described(stream.get_ref().1);
    let mut stream = BufReader::new(stream);
    talk(&mut stream, peer, server, false, Some(tls), &listed).await?;
    Ok(())
}

/// Refuses a sending server as it connects, saying `why`: RFC 5321 has the greeting say
/// 554, and the server answer nothing but QUIT after it.
async fn turn_away<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut BufReader<S>, why: &str) -> io::Result<()> {
    reply(stream, &format!("554 {}", why.replace(['\r', '\n'], " "))).await?;
    let mut line = Vec::new();
    for _ in 0..MAX_ERRORS {
        line.clear();
        match tokio::time::timeout(TURNED_AWAY, (&mut *stream).take(MAX_COMMAND).read_until(b'\n', &mut line)).await {
            Ok(Ok(read)) if read > 0 => {}
            _ => return Ok(()),
        }
        if line.len() >= 4 && line[..4].eq_ignore_ascii_case(b"QUIT") {
            return reply(stream, "221 Closing").await;
        }
        reply(stream, "503 Nothing but QUIT is taken from this sender").await?;
    }
    reply(stream, "421 Too many commands, closing").await
}

/// How a run of commands ended.
enum Next {
    /// The conversation is over.
    End,
    /// The sender asked for TLS, and was told to start the handshake.
    StartTls,
}

/// Answers the sender's commands until it ends the conversation or asks for TLS. The
/// reply to the hello offers TLS when `offers_tls`. `tls` is the TLS the commands come
/// over, once the conversation started over after `STARTTLS`: RFC 3207 has both sides
/// forget what was said before, since anyone on the way could have changed it. `listed`
/// says why a blocklist lists the sender, if it does, for each message it sends.
async fn talk<S: AsyncRead + AsyncWrite + Unpin, D: Server>(
    stream: &mut BufReader<S>,
    peer: IpAddr,
    server: &D,
    offers_tls: bool,
    tls: Option<String>,
    listed: &Option<String>,
) -> io::Result<Next> {
    let host = server.host();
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
            (&mut *stream)
                .take(MAX_COMMAND)
                .read_until(b'\n', &mut line),
        )
        .await
        {
            Err(_) => return end(stream, "421 Timed out, closing").await,
            Ok(Err(error)) => return Err(error),
            Ok(Ok(0)) => return Ok(Next::End),
            Ok(Ok(_)) => {}
        }
        if !line.ends_with(b"\n") {
            return end(stream, "500 Line too long, closing").await;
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
                let mut lines = vec![
                    format!("{host} greets {argument}"),
                    format!("SIZE {MAX_SIZE}"),
                    "8BITMIME".to_owned(),
                ];
                if offers_tls {
                    lines.push("STARTTLS".to_owned());
                }
                multiline(250, &lines)
            }
            "HELO" => {
                (helo, extended) = (Some(argument.to_owned()), false);
                (from, to) = (None, Vec::new());
                format!("250 {host}")
            }
            "STARTTLS" if tls.is_some() => "503 The conversation is encrypted already".to_owned(),
            "STARTTLS" if !offers_tls => "454 TLS is not available now".to_owned(),
            "STARTTLS" if !argument.is_empty() => "501 STARTTLS takes no argument".to_owned(),
            "STARTTLS" if helo.is_none() => "503 Say hello first".to_owned(),
            // What follows STARTTLS before the handshake came unencrypted, and anyone on
            // the way could have added it, to have it taken as sent over TLS.
            "STARTTLS" if !stream.buffer().is_empty() => {
                return end(
                    stream,
                    "421 Nothing may follow STARTTLS before the handshake, closing",
                )
                .await;
            }
            "STARTTLS" => {
                reply(stream, "220 Ready to start TLS").await?;
                return Ok(Next::StartTls);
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
                Some((address, _)) => match server.recipient(&address).await {
                    Recipient::Here => {
                        to.push(address);
                        "250 OK".to_owned()
                    }
                    Recipient::NoSuchAddress => format!("550 No such address here: {address}"),
                    Recipient::NotHere => {
                        let domain = address
                            .rsplit_once('@')
                            .map_or(address.as_str(), |(_, domain)| domain);
                        format!("550 This server does not receive email for {domain}")
                    }
                    Recipient::Unknown => {
                        format!("451 Cannot check {address} now, try again later")
                    }
                },
            },
            "DATA" if to.is_empty() => "503 Name a recipient first".to_owned(),
            "DATA" => {
                reply(
                    stream,
                    "354 Send the message, ending with a line of a single dot",
                )
                .await?;
                match read_data(stream).await? {
                    Data::Closed => return Ok(Next::End),
                    Data::TimedOut => return end(stream, "421 Timed out, closing").await,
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
                                tls: tls.clone(),
                                from: from.take().unwrap_or_default(),
                                to: std::mem::take(&mut to),
                                data,
                                listed: listed.clone(),
                            })
                            .await;
                        match kept {
                            Kept::Yes => "250 OK, kept".to_owned(),
                            Kept::Later => "451 Could not keep the message, try again later".to_owned(),
                            Kept::Refused(why) => format!("550 {}", why.replace(['\r', '\n'], " ")),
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
            "QUIT" => return end(stream, &format!("221 {host} closing")).await,
            _ => "502 Not a command this server knows".to_owned(),
        };
        if answer.starts_with('5') {
            errors += 1;
            if errors >= MAX_ERRORS {
                return end(stream, "421 Too many errors, closing").await;
            }
        }
        reply(stream, &answer).await?;
    }
}

/// Writes the last reply of the conversation.
async fn end<W: AsyncWrite + Unpin>(write: &mut W, text: &str) -> io::Result<Next> {
    reply(write, text).await?;
    Ok(Next::End)
}

/// A reply of several lines with `code`: each but the last has a dash after the code.
fn multiline(code: u16, lines: &[String]) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let separator = if index + 1 == lines.len() { ' ' } else { '-' };
            format!("{code}{separator}{line}")
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// The TLS version and cipher a handshake settled on, as in
/// `version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`.
pub(super) fn described(connection: &CommonState) -> String {
    let version = match connection.protocol_version() {
        Some(ProtocolVersion::TLSv1_3) => "TLSv1.3".to_owned(),
        Some(ProtocolVersion::TLSv1_2) => "TLSv1.2".to_owned(),
        other => format!("{other:?}"),
    };
    // Rustls names the ciphers of TLS 1.3 TLS13_..., where the standard says TLS_...
    let cipher = connection
        .negotiated_cipher_suite()
        .map(|suite| format!("{:?}", suite.suite()).replacen("TLS13_", "TLS_", 1))
        .unwrap_or_default();
    format!("version={version} cipher={cipher}")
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
    use std::sync::{Arc, Mutex};

    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::crypto::ring;
    use tokio_rustls::rustls::pki_types::ServerName;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    use super::super::certificate;
    use super::*;

    struct Fake {
        /// Whether keeping a message works.
        keeps: bool,
        /// Why a message is refused, if it is.
        refuses: Option<String>,
        /// What it makes of the sender's address.
        screening: Screening,
        /// The certificate STARTTLS presents, if any.
        tls: Option<TlsAcceptor>,
        kept: Mutex<Vec<Envelope>>,
    }

    impl Fake {
        fn new(keeps: bool, tls: Option<TlsAcceptor>) -> Fake {
            Fake {
                keeps,
                refuses: None,
                screening: Screening::Clear,
                tls,
                kept: Mutex::new(Vec::new()),
            }
        }
    }

    impl Server for Fake {
        fn host(&self) -> &str {
            "mail.example.com"
        }

        fn tls(&self) -> Option<TlsAcceptor> {
            self.tls.clone()
        }

        async fn screen(&self, _peer: IpAddr) -> Screening {
            self.screening.clone()
        }

        async fn recipient(&self, address: &str) -> Recipient {
            match address.rsplit_once('@').map(|(_, domain)| domain) {
                _ if address == "nobody@example.com" => Recipient::NoSuchAddress,
                Some("example.com") => Recipient::Here,
                Some("flaky.example") => Recipient::Unknown,
                _ => Recipient::NotHere,
            }
        }

        async fn keep(&self, envelope: Envelope) -> Kept {
            if let Some(why) = &self.refuses {
                return Kept::Refused(why.clone());
            }
            if !self.keeps {
                return Kept::Later;
            }
            self.kept.lock().unwrap().push(envelope);
            Kept::Yes
        }
    }

    /// Plays `sent` to a conversation, and returns its replies and what it kept.
    async fn play(sent: &str) -> (String, Vec<Envelope>) {
        play_to(true, sent).await
    }

    /// Plays `sent` to a conversation whose server `keeps` messages or fails to.
    async fn play_to(keeps: bool, sent: &str) -> (String, Vec<Envelope>) {
        play_with(Fake::new(keeps, None), sent).await
    }

    /// Plays `sent`, all at once, to a conversation with `server`.
    async fn play_with(server: Fake, sent: &str) -> (String, Vec<Envelope>) {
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
        assert_eq!(kept[0].tls, None);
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
    async fn a_refused_message_is_refused_for_good_and_the_conversation_goes_on() {
        let server = Fake {
            refuses: Some("The message fails DMARC, and bank.example asks to reject what fails".to_owned()),
            ..Fake::new(true, None)
        };
        let (replies, kept) = play_with(
            server,
            concat!(
                "EHLO sender.example\r\n",
                "MAIL FROM:<ceo@bank.example>\r\n",
                "RCPT TO:<oi@example.com>\r\n",
                "DATA\r\n",
                "From: ceo@bank.example\r\n\r\nPay now\r\n",
                ".\r\n",
                "NOOP\r\n",
            ),
        )
        .await;

        assert!(kept.is_empty());
        assert!(
            replies.contains("\r\n550 The message fails DMARC, and bank.example asks to reject what fails\r\n250 OK\r\n"),
            "{replies}"
        );
    }

    #[tokio::test]
    async fn a_sender_refused_as_it_connects_gets_nothing_but_quit() {
        let server = Fake {
            screening: Screening::Refused("192.0.2.1 is listed in Spamhaus ZEN".to_owned()),
            ..Fake::new(true, None)
        };
        let (replies, kept) = play_with(
            server,
            concat!(
                "EHLO sender.example\r\n",
                "MAIL FROM:<ana@sender.example>\r\n",
                "QUIT\r\n",
                "RCPT TO:<oi@example.com>\r\n",
            ),
        )
        .await;

        assert!(kept.is_empty());
        assert_eq!(
            replies,
            concat!(
                "554 192.0.2.1 is listed in Spamhaus ZEN\r\n",
                "503 Nothing but QUIT is taken from this sender\r\n",
                "503 Nothing but QUIT is taken from this sender\r\n",
                "221 Closing\r\n",
            )
        );
    }

    #[tokio::test]
    async fn a_listed_senders_messages_say_why() {
        let server = Fake {
            screening: Screening::Listed("Listed in Spamhaus ZEN as an infected machine (XBL)".to_owned()),
            ..Fake::new(true, None)
        };
        let (replies, kept) = play_with(
            server,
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

        assert!(replies.starts_with("220 "), "{replies}");
        assert!(replies.ends_with("250 OK, kept\r\n"), "{replies}");
        assert_eq!(kept[0].listed.as_deref(), Some("Listed in Spamhaus ZEN as an infected machine (XBL)"));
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
            "RCPT TO:<nobody@example.com>\r\n",
            "QUIT\r\n",
        ))
        .await;

        let codes: Vec<&str> = replies.lines().map(|line| &line[..3]).collect();
        assert_eq!(
            codes,
            [
                "220", "503", "250", "503", "250", "503", "451", "550", "221"
            ]
        );
        assert!(replies.contains("550 No such address here: nobody@example.com\r\n"));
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

    /// Reads a reply, which may span lines.
    async fn read_reply<R: AsyncBufRead + Unpin>(read: &mut R) -> String {
        let mut reply = String::new();
        loop {
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            reply.push_str(&line);
            if line.len() < 4 || line.as_bytes()[3] == b' ' {
                return reply;
            }
        }
    }

    /// Sends a command and reads its reply.
    async fn say<S: AsyncRead + AsyncWrite + Unpin>(
        stream: &mut BufReader<S>,
        command: &str,
    ) -> String {
        stream
            .write_all(format!("{command}\r\n").as_bytes())
            .await
            .unwrap();
        read_reply(stream).await
    }

    #[tokio::test]
    async fn starttls_encrypts_the_rest_of_the_conversation() {
        let (acceptor, certificate) = certificate::self_signed("mail.example.com");
        let server = Arc::new(Fake::new(true, Some(acceptor)));
        let (client, stream) = tokio::io::duplex(64 * 1024);
        let conversation = tokio::spawn({
            let server = server.clone();
            async move { converse(stream, "192.0.2.1".parse().unwrap(), &*server).await }
        });

        let mut client = BufReader::new(client);
        assert!(read_reply(&mut client).await.starts_with("220 "));
        let hello = say(&mut client, "EHLO before.example").await;
        assert!(hello.ends_with("250 STARTTLS\r\n"), "{hello}");
        assert!(
            say(&mut client, "MAIL FROM:<forgotten@sender.example>")
                .await
                .starts_with("250 ")
        );
        assert_eq!(
            say(&mut client, "STARTTLS").await,
            "220 Ready to start TLS\r\n"
        );

        // The client checks the certificate as a sender does: against the authorities it
        // trusts, here only the certificate itself, and the name it connected to.
        let mut roots = RootCertStore::empty();
        roots.add(certificate).unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let encrypted = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("mail.example.com").unwrap(),
                client.into_inner(),
            )
            .await
            .unwrap();
        let mut client = BufReader::new(encrypted);

        // The conversation starts over: the hello again, without STARTTLS this time, and
        // the sender named before is forgotten.
        let hello = say(&mut client, "EHLO after.example").await;
        assert!(hello.ends_with("250 8BITMIME\r\n"), "{hello}");
        assert!(
            say(&mut client, "RCPT TO:<oi@example.com>")
                .await
                .starts_with("503 ")
        );
        assert!(say(&mut client, "STARTTLS").await.starts_with("503 "));
        for command in ["MAIL FROM:<ana@sender.example>", "RCPT TO:<oi@example.com>"] {
            assert!(say(&mut client, command).await.starts_with("250 "));
        }
        assert!(say(&mut client, "DATA").await.starts_with("354 "));
        assert_eq!(
            say(&mut client, "Subject: Hi\r\n\r\nSecret\r\n.").await,
            "250 OK, kept\r\n"
        );
        assert!(say(&mut client, "QUIT").await.starts_with("221 "));
        conversation.await.unwrap().unwrap();

        let kept = server.kept.lock().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].helo, "after.example");
        assert_eq!(kept[0].from, "ana@sender.example");
        assert_eq!(
            kept[0].tls.as_deref(),
            Some("version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384")
        );
    }

    #[tokio::test]
    async fn commands_after_starttls_before_the_handshake_are_not_taken() {
        let (acceptor, _) = certificate::self_signed("mail.example.com");
        let (replies, kept) = play_with(
            Fake::new(true, Some(acceptor)),
            concat!(
                "EHLO sender.example\r\n",
                "STARTTLS\r\n",
                "MAIL FROM:<forged@sender.example>\r\n",
            ),
        )
        .await;

        assert!(replies.ends_with(
            "250 STARTTLS\r\n421 Nothing may follow STARTTLS before the handshake, closing\r\n"
        ));
        assert!(kept.is_empty());
    }

    #[tokio::test]
    async fn starttls_is_not_offered_without_a_certificate() {
        let (replies, _) = play(concat!(
            "EHLO sender.example\r\n",
            "STARTTLS\r\n",
            "QUIT\r\n"
        ))
        .await;

        assert!(!replies.contains("STARTTLS"));
        assert!(replies.contains("250 8BITMIME\r\n454 TLS is not available now\r\n"));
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
