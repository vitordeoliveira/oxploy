//! DKIM, the seal on the email this server sends, as RFC 6376 describes it. Each domain
//! that sends from here has a key pair of its own, made by oxploy:
//!
//! - The private key signs each message, in a `DKIM-Signature` field on top of it, and
//!   never leaves this server.
//! - The public key is published in the domain's DNS, at `oxploy._domainkey.<domain>`.
//!   The receiving server reads it there and checks the signature with it: the domain
//!   signed the message, and nothing changed on the way.
//!
//! The keys are RSA 2048, which every receiving server checks, and which Gmail signs its
//! own email with. Ed25519 (RFC 8463) is smaller and faster, but many still ignore it.
//!
//! A domain's key is made the first time it is needed, and forgotten with the domain. A
//! key kept for a domain that left could otherwise sign for whoever adds it next, and
//! pass with the record its owner left in the DNS.

use base64::Engine;
use mail_auth::crypto::{RsaKey, Sha256};
use mail_auth::dkim::DkimSigner;
use mail_auth::headers::HeaderWriter;
use rsa::RsaPrivateKey;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use toasty::Db;
use tokio_rustls::rustls::pki_types::PrivateKeyDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;

use crate::features::project::now;

/// The name each key is published under, before `._domainkey.<domain>`. A second key,
/// to change keys without a gap, would take another.
pub const SELECTOR: &str = "oxploy";

/// The size of the keys. RFC 8301 asks for at least 1024 bits and recommends 2048; 4096
/// makes a record too long for many DNS panels.
const BITS: usize = 2048;

/// The fields a signature covers, when the message has them. Any of them changed on the
/// way fails the signature, and one added later does too.
const SIGNED: [&str; 11] = [
    "From",
    "To",
    "Cc",
    "Reply-To",
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "MIME-Version",
    "Content-Type",
];

/// A domain's key pair.
#[derive(Debug, toasty::Model)]
pub struct DkimKey {
    #[key]
    #[auto]
    pub id: u64,

    /// The domain it signs for, in lowercase, such as `example.com`.
    #[unique]
    pub domain: String,

    /// The name it is published under: [`SELECTOR`].
    pub selector: String,

    /// The private key, in PKCS #8 PEM.
    pub private_key: String,

    /// The public key in base64, as the record's `p=` holds it: the DER of a
    /// SubjectPublicKeyInfo, as Gmail publishes its own.
    pub public_key: String,

    /// When it was made, in seconds since the Unix epoch.
    pub created_at: i64,
}

impl DkimKey {
    /// The key of `domain`, made now if it has none.
    pub async fn of(db: &Db, domain: &str) -> toasty::Result<DkimKey> {
        let mut conn = db.clone();
        if let Some(key) = DkimKey::filter_by_domain(domain)
            .first()
            .exec(&mut conn)
            .await?
        {
            return Ok(key);
        }
        // Making one takes the CPU a moment, so it is done off the async threads.
        let (private_key, public_key) = tokio::task::spawn_blocking(generate)
            .await
            .map_err(|error| toasty::Error::from_args(format_args!("{error}")))?
            .map_err(|error| toasty::Error::from_args(format_args!("{error}")))?;
        let made = toasty::create!(DkimKey {
            domain: domain.to_owned(),
            selector: SELECTOR.to_owned(),
            private_key,
            public_key,
            created_at: now(),
        })
        .exec(&mut conn)
        .await;
        match made {
            Ok(key) => Ok(key),
            // Two requests made one at once, and the other was saved first.
            Err(error) => DkimKey::filter_by_domain(domain)
                .first()
                .exec(&mut conn)
                .await?
                .ok_or(error),
        }
    }

    /// Forgets the key of `domain`, if it has one.
    pub async fn forget(db: &Db, domain: &str) -> toasty::Result<()> {
        DkimKey::filter_by_domain(domain)
            .delete()
            .exec(&mut db.clone())
            .await?;
        Ok(())
    }

    /// Where the public key is published: `oxploy._domainkey.<domain>`.
    pub fn name(&self) -> String {
        format!("{}._domainkey.{}", self.selector, self.domain)
    }

    /// The TXT record that publishes the public key.
    pub fn record(&self) -> String {
        format!("v=DKIM1; k=rsa; p={}", self.public_key)
    }

    /// The `DKIM-Signature` field of `message`, which goes on top of it, ending in CRLF.
    pub fn sign(&self, message: &[u8]) -> Result<String, String> {
        let der = PrivateKeyDer::from_pem_slice(self.private_key.as_bytes())
            .map_err(|error| error.to_string())?;
        let key = RsaKey::<Sha256>::from_key_der(der).map_err(|error| error.to_string())?;
        let signature = DkimSigner::from_key(key)
            .domain(&self.domain)
            .selector(&self.selector)
            .headers(SIGNED)
            .sign(message)
            .map_err(|error| error.to_string())?;
        Ok(signature.to_header())
    }
}

/// A new key pair: the private key in PKCS #8 PEM, and the public key in base64.
fn generate() -> Result<(String, String), String> {
    let private =
        RsaPrivateKey::new(&mut rsa::rand_core::OsRng, BITS).map_err(|error| error.to_string())?;
    let pem = private
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|error| error.to_string())?;
    let public = private
        .to_public_key()
        .to_public_key_der()
        .map_err(|error| error.to_string())?;
    Ok((
        pem.to_string(),
        base64::engine::general_purpose::STANDARD.encode(public.as_bytes()),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mail_auth::dkim::DomainKey;
    use mail_auth::dns::TxtRecordParser;
    use mail_auth::{AuthenticatedMessage, DkimResult, Parameters, TxtRecord};

    use super::*;
    use crate::db::TestDb;
    use crate::features::mail_server::records::Known;

    #[tokio::test]
    async fn a_domain_gets_one_key_until_it_is_forgotten() {
        let test = TestDb::new().await;
        let db = &test.db;
        let key = DkimKey::of(db, "example.com").await.unwrap();
        assert_eq!(key.name(), "oxploy._domainkey.example.com");
        assert!(key.private_key.starts_with("-----BEGIN PRIVATE KEY-----"));
        // A SubjectPublicKeyInfo of RSA 2048 starts as Gmail's does, and takes 392
        // characters.
        assert!(
            key.record()
                .starts_with("v=DKIM1; k=rsa; p=MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA")
        );
        assert_eq!(key.public_key.len(), 392);

        assert_eq!(DkimKey::of(db, "example.com").await.unwrap().id, key.id);
        DkimKey::forget(db, "example.com").await.unwrap();
        let again = DkimKey::of(db, "example.com").await.unwrap();
        assert_ne!(
            again.public_key, key.public_key,
            "a new key, not the old one"
        );
    }

    #[tokio::test]
    async fn a_signed_message_passes_with_the_published_key() {
        let test = TestDb::new().await;
        let key = DkimKey::of(&test.db, "example.com").await.unwrap();
        let message =
            "From: ana@example.com\r\nTo: bob@example.net\r\nSubject: Hi\r\n\r\nHello.\r\n";
        let signed = format!("{}{message}", key.sign(message.as_bytes()).unwrap());
        assert!(
            signed.starts_with("DKIM-Signature: v=1; a=rsa-sha256; s=oxploy; d=example.com;"),
            "{signed}"
        );

        let dns = Known::txt(
            "oxploy._domainkey.example.com.".to_owned(),
            TxtRecord::DomainKey(Arc::new(DomainKey::parse(key.record().as_bytes()).unwrap())),
        );
        let authenticator = super::super::authenticator().unwrap();
        let verify = async |message: &str| {
            let parsed = AuthenticatedMessage::parse(message.as_bytes()).unwrap();
            let found = authenticator
                .verify_dkim(Parameters::new(&parsed).with_cache(&dns))
                .await;
            found[0].result().clone()
        };
        assert_eq!(verify(&signed).await, DkimResult::Pass);
        assert_ne!(
            verify(&signed.replace("Hello.", "Pay me.")).await,
            DkimResult::Pass
        );
        assert_ne!(
            verify(&signed.replace("Subject: Hi", "Subject: Urgent")).await,
            DkimResult::Pass
        );
    }
}
