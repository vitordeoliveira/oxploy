//! The SMTP conversation of a server that sends email, the other side of
//! [`smtp`](super::smtp): oxploy says hello, names the sender and the recipient, sends the
//! message, and reads a reply with a three-digit code to each step. 2xx means done, 4xx
//! try again later, and 5xx never: the message failed for good.
//!
//! When the receiving server offers `STARTTLS`, the conversation goes on encrypted. Its
//! certificate is not checked, as most mail servers do between themselves: an MX record
//! names no certificate a sender could hold the server to, so TLS on port 25 keeps out
//! whoever listens on the way, not whoever answers in the server's place. Should the
//! handshake fail, the conversation is held again unencrypted, since a message sent that
//! way beats one never sent.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

use super::smtp::described;

/// How long oxploy waits for each reply, as RFC 5321 asks of a sender: 5 minutes.
const REPLY: Duration = Duration::from_secs(5 * 60);

/// How long the reply to the whole message may take, which RFC 5321 sets at 10 minutes:
/// the receiving server may check it before it answers.
const MESSAGE_REPLY: Duration = Duration::from_secs(10 * 60);

/// How long the TLS handshake after `STARTTLS` may take.
const HANDSHAKE: Duration = Duration::from_secs(60);

/// The longest reply line read. RFC 5321 allows 512 bytes.
const MAX_LINE: u64 = 4096;

/// The most lines a reply may have.
const MAX_LINES: usize = 100;

/// How a conversation with one receiving server ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    /// It took the message: its reply, and the TLS of the conversation, if encrypted.
    Delivered { reply: String, tls: Option<String> },
    /// It refused the message for good, with a 5xx reply to the sender, the recipient or
    /// the message.
    Refused(String),
    /// It said to try again later, with a 4xx reply to the sender, the recipient or the
    /// message.
    Deferred(String),
    /// It could not be talked to: it did not greet, or refused the hello, or the
    /// connection broke. Another server of the domain may take the message.
    Unreachable(String),
    /// The TLS handshake failed, which leaves nothing to say on the connection.
    TlsFailed(String),
}

/// A reply: its code, and its text, the lines joined with a space.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Reply {
    code: u16,
    lines: Vec<String>,
}

impl Reply {
    /// The reply as the page shows it, as in `250 2.0.0 OK`.
    fn text(&self) -> String {
        let text = format!("{} {}", self.code, self.lines.join(" "));
        printable(text.trim_end())
    }
}

/// The extensions a receiving server offers in its reply to `EHLO`.
#[derive(Debug, Default)]
struct Extensions {
    starttls: bool,
    size: bool,
    eight_bit: bool,
}

/// Holds the conversation that sends `message` from `from` to `to` over `stream`, to the
/// receiving server named `server`, greeting it as `helo`. Encrypts it when `tls` is
/// given and the server offers `STARTTLS`.
pub(super) async fn send<S>(
    stream: S,
    helo: &str,
    server: &str,
    tls: Option<&TlsConnector>,
    from: &str,
    to: &str,
    message: &[u8],
) -> Attempt
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    let extensions = match greet(&mut stream, helo).await {
        Ok(extensions) => extensions,
        Err(attempt) => return attempt,
    };
    let Some(connector) = tls.filter(|_| extensions.starttls) else {
        return deliver(&mut stream, &extensions, None, from, to, message).await;
    };
    match command(&mut stream, "STARTTLS", REPLY).await {
        Ok(reply) if reply.code == 220 => {}
        // It offered TLS, then said no: the conversation goes on unencrypted.
        Ok(_) => return deliver(&mut stream, &extensions, None, from, to, message).await,
        Err(error) => return Attempt::Unreachable(error.to_string()),
    }
    // What the server sent before the handshake came unencrypted, and anyone on the way
    // could have added it, so it is dropped with the buffer.
    let name = ServerName::try_from(server.to_owned())
        .unwrap_or_else(|_| ServerName::try_from("localhost").expect("a valid name"));
    let encrypted =
        match tokio::time::timeout(HANDSHAKE, connector.connect(name, stream.into_inner())).await {
            Ok(Ok(encrypted)) => encrypted,
            Ok(Err(error)) => return Attempt::TlsFailed(error.to_string()),
            Err(_) => return Attempt::TlsFailed("The TLS handshake took too long".to_owned()),
        };
    let described = described(encrypted.get_ref().1);
    let mut stream = BufReader::new(encrypted);
    // The conversation starts over, as after STARTTLS both sides forget what was said.
    let extensions = match hello(&mut stream, helo).await {
        Ok(extensions) => extensions,
        Err(attempt) => return attempt,
    };
    deliver(&mut stream, &extensions, Some(described), from, to, message).await
}

/// Reads the server's greeting, and says hello.
async fn greet<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    helo: &str,
) -> Result<Extensions, Attempt> {
    match read_reply(stream, REPLY).await {
        Ok(reply) if reply.code == 220 => {}
        Ok(reply) => return Err(Attempt::Unreachable(reply.text())),
        Err(error) => return Err(Attempt::Unreachable(error.to_string())),
    }
    hello(stream, helo).await
}

/// Says `EHLO`, or `HELO` to a server that does not speak ESMTP, and returns the
/// extensions it offers.
async fn hello<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    helo: &str,
) -> Result<Extensions, Attempt> {
    let reply = command(stream, &format!("EHLO {helo}"), REPLY)
        .await
        .map_err(|error| Attempt::Unreachable(error.to_string()))?;
    if reply.code == 250 {
        let mut extensions = Extensions::default();
        // The first line is the server's name; each other names an extension.
        for line in reply.lines.iter().skip(1) {
            let keyword = line
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            match keyword.as_str() {
                "STARTTLS" => extensions.starttls = true,
                "SIZE" => extensions.size = true,
                "8BITMIME" => extensions.eight_bit = true,
                _ => {}
            }
        }
        return Ok(extensions);
    }
    let reply = command(stream, &format!("HELO {helo}"), REPLY)
        .await
        .map_err(|error| Attempt::Unreachable(error.to_string()))?;
    if reply.code == 250 {
        Ok(Extensions::default())
    } else {
        Err(Attempt::Unreachable(reply.text()))
    }
}

/// Names the sender and the recipient, sends the message, and says goodbye.
async fn deliver<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    extensions: &Extensions,
    tls: Option<String>,
    from: &str,
    to: &str,
    message: &[u8],
) -> Attempt {
    let data = data(message);
    let mut mail = format!("MAIL FROM:<{from}>");
    if extensions.size {
        mail.push_str(&format!(" SIZE={}", data.len()));
    }
    if extensions.eight_bit && !message.is_ascii() {
        mail.push_str(" BODY=8BITMIME");
    }
    let rcpt = format!("RCPT TO:<{to}>");
    for (line, expected) in [(mail.as_str(), 250), (rcpt.as_str(), 250), ("DATA", 354)] {
        let reply = match command(stream, line, REPLY).await {
            Ok(reply) => reply,
            Err(error) => return Attempt::Unreachable(error.to_string()),
        };
        // RCPT may also be answered 251, "not here, but I will pass it on".
        let accepted = reply.code == expected || (line.starts_with("RCPT") && reply.code == 251);
        if !accepted {
            let _ = quit(stream).await;
            return refused(reply);
        }
    }
    let reply = match send_data(stream, &data).await {
        Ok(reply) => reply,
        Err(error) => return Attempt::Unreachable(error.to_string()),
    };
    if reply.code / 100 != 2 {
        let _ = quit(stream).await;
        return refused(reply);
    }
    let _ = quit(stream).await;
    Attempt::Delivered {
        reply: reply.text(),
        tls,
    }
}

/// What a reply that refused a step means: try again later for a 4xx, never for a 5xx or
/// any other.
fn refused(reply: Reply) -> Attempt {
    if reply.code / 100 == 4 {
        Attempt::Deferred(reply.text())
    } else {
        Attempt::Refused(reply.text())
    }
}

/// Says goodbye, waiting a little for the reply.
async fn quit<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut BufReader<S>) -> io::Result<Reply> {
    command(stream, "QUIT", Duration::from_secs(10)).await
}

/// Sends a command, and reads its reply.
async fn command<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    line: &str,
    wait: Duration,
) -> io::Result<Reply> {
    let writer = stream.get_mut();
    writer.write_all(format!("{line}\r\n").as_bytes()).await?;
    writer.flush().await?;
    read_reply(stream, wait).await
}

/// Sends the message, ended by a line of a single dot, and reads the reply.
async fn send_data<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
    data: &[u8],
) -> io::Result<Reply> {
    let writer = stream.get_mut();
    writer.write_all(data).await?;
    writer.write_all(b".\r\n").await?;
    writer.flush().await?;
    read_reply(stream, MESSAGE_REPLY).await
}

/// The message as SMTP sends it: each line ends with CRLF, even the last, and a line that
/// starts with a dot gets another, which the receiving server takes off. A lone LF or CR
/// becomes CRLF, since RFC 5321 allows no other line end, and a server that read them
/// differently could take a message hidden in this one for a second: "SMTP smuggling".
fn data(message: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(message.len() + message.len() / 50 + 3);
    let mut line_start = true;
    let mut bytes = message.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if line_start && byte == b'.' {
            data.push(b'.');
        }
        match byte {
            b'\r' => {
                bytes.next_if_eq(&b'\n');
                data.extend_from_slice(b"\r\n");
                line_start = true;
            }
            b'\n' => {
                data.extend_from_slice(b"\r\n");
                line_start = true;
            }
            _ => {
                data.push(byte);
                line_start = false;
            }
        }
    }
    if !line_start {
        data.extend_from_slice(b"\r\n");
    }
    data
}

/// Reads a reply of one line or several: each but the last has a dash after its code.
async fn read_reply<R: AsyncBufRead + Unpin>(read: &mut R, wait: Duration) -> io::Result<Reply> {
    tokio::time::timeout(wait, async {
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            let read_now = (&mut *read)
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
                .await?;
            if read_now == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "The server closed the connection",
                ));
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            let parsed = line
                .get(..3)
                .and_then(|digits| digits.parse::<u16>().ok())
                .filter(|code| (200..600).contains(code));
            let Some(code) = parsed else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Not an SMTP reply: {}", printable(line)),
                ));
            };
            let more = line.as_bytes().get(3) == Some(&b'-');
            lines.push(line.get(4..).unwrap_or_default().to_owned());
            if !more {
                return Ok(Reply { code, lines });
            }
            if lines.len() >= MAX_LINES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("A {code} reply of too many lines"),
                ));
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "The server took too long to reply"))?
}

/// `text` without what is not printable ASCII, cut at 1000 characters.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(1000)
        .collect()
}

/// What STARTTLS needs of the sending side: TLS that takes whatever certificate the
/// receiving server shows, as said above.
pub(super) fn connector() -> TlsConnector {
    let provider = Arc::new(ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

/// Takes any certificate, but still checks that the server holds its key, as the
/// handshake asks.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio_rustls::TlsAcceptor;

    use super::super::certificate;
    use super::super::smtp::{self, Envelope, Kept, Recipient, Server};
    use super::*;

    /// A receiving server that takes email for example.com, as [`smtp`] answers.
    struct Receiving {
        tls: Option<TlsAcceptor>,
        kept: Mutex<Vec<Envelope>>,
    }

    impl Server for Receiving {
        fn host(&self) -> &str {
            "mail.example.com"
        }

        fn tls(&self) -> Option<TlsAcceptor> {
            self.tls.clone()
        }

        async fn recipient(&self, address: &str) -> Recipient {
            match address {
                "oi@example.com" => Recipient::Here,
                "busy@example.com" => Recipient::Unknown,
                _ => Recipient::NoSuchAddress,
            }
        }

        async fn keep(&self, envelope: Envelope) -> Kept {
            self.kept.lock().unwrap().push(envelope);
            Kept::Yes
        }
    }

    /// Sends `message` to `to` through a conversation with a [`Receiving`] server.
    async fn send_to(tls: bool, to: &str, message: &str) -> (Attempt, Vec<Envelope>) {
        let server = Receiving {
            tls: tls.then(|| certificate::self_signed("mail.example.com").0),
            kept: Mutex::new(Vec::new()),
        };
        let (client, stream) = tokio::io::duplex(64 * 1024);
        let connector = connector();
        let (_, attempt) = tokio::join!(
            smtp::converse(stream, "192.0.2.1".parse().unwrap(), &server),
            send(
                client,
                "mail.sender.example",
                "mail.example.com",
                Some(&connector),
                "ana@sender.example",
                to,
                message.as_bytes()
            ),
        );
        (attempt, server.kept.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_message_is_delivered_over_tls_when_offered() {
        let (attempt, kept) =
            send_to(true, "oi@example.com", "Subject: Hi\r\n\r\n.hidden\nlast").await;
        assert_eq!(
            attempt,
            Attempt::Delivered {
                reply: "250 OK, kept".to_owned(),
                tls: Some("version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384".to_owned()),
            }
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].helo, "mail.sender.example");
        assert_eq!(kept[0].from, "ana@sender.example");
        assert_eq!(kept[0].to, ["oi@example.com"]);
        assert_eq!(
            kept[0].tls.as_deref(),
            Some("version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384")
        );
        // The dot came back off, and the lone LF and the missing end became CRLF.
        assert_eq!(
            String::from_utf8_lossy(&kept[0].data),
            "Subject: Hi\r\n\r\n.hidden\r\nlast\r\n"
        );
    }

    #[tokio::test]
    async fn a_message_goes_unencrypted_to_a_server_without_tls() {
        let (attempt, kept) =
            send_to(false, "oi@example.com", "Subject: Hi\r\n\r\nHello\r\n").await;
        assert_eq!(
            attempt,
            Attempt::Delivered {
                reply: "250 OK, kept".to_owned(),
                tls: None
            }
        );
        assert_eq!(kept[0].tls, None);
    }

    #[tokio::test]
    async fn a_refusal_is_final_and_a_4xx_is_tried_again() {
        let (attempt, kept) = send_to(true, "nobody@example.com", "Hi\r\n").await;
        assert_eq!(
            attempt,
            Attempt::Refused("550 No such address here: nobody@example.com".to_owned())
        );
        assert!(kept.is_empty());

        let (attempt, _) = send_to(false, "busy@example.com", "Hi\r\n").await;
        assert_eq!(
            attempt,
            Attempt::Deferred("451 Cannot check busy@example.com now, try again later".to_owned())
        );
    }

    #[tokio::test]
    async fn a_server_that_does_not_greet_is_unreachable() {
        let (client, mut server) = tokio::io::duplex(1024);
        server.write_all(b"554 No thanks\r\n").await.unwrap();
        let attempt = send(
            client,
            "mail.sender.example",
            "mail.example.com",
            None,
            "a@b.example",
            "c@d.example",
            b"Hi\r\n",
        )
        .await;
        assert_eq!(attempt, Attempt::Unreachable("554 No thanks".to_owned()));
    }

    #[tokio::test]
    async fn a_reply_of_several_lines_is_read_whole() {
        let mut read = BufReader::new(
            &b"250-mail.example.com greets you\r\n250-SIZE 100\r\n250 STARTTLS\r\n"[..],
        );
        let reply = read_reply(&mut read, REPLY).await.unwrap();
        assert_eq!(reply.code, 250);
        assert_eq!(
            reply.lines,
            ["mail.example.com greets you", "SIZE 100", "STARTTLS"]
        );

        let mut read = BufReader::new(&b"hello\r\n"[..]);
        assert!(read_reply(&mut read, REPLY).await.is_err());
    }

    #[test]
    fn lines_end_with_crlf_and_a_leading_dot_is_doubled() {
        assert_eq!(data(b"a\r\n.b\n..c\rd"), b"a\r\n..b\r\n...c\r\nd\r\n");
        assert_eq!(data(b"a\r\n"), b"a\r\n");
        assert_eq!(data(b""), b"");
    }
}
