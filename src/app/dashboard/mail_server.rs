//! The mail server's page, which only the super admin sees: the DNS records its
//! hostname needs, its own mailboxes, the blocklist it asks about senders, the
//! suppression list of addresses that do not exist, a test email, and the messages it
//! received and sent. It is turned on and off in Settings. See
//! [`mail_server`](crate::features::mail_server).

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        href, page, route,
    },
    runtime::{connected, shard},
    view::{View, attributes, component, element_id, view},
};

use super::email::mailbox_members;
use super::projects::created_at;
use super::require_server_owner;
use super::settings;
use crate::app::dashboard::projects::project_id::services::service_id::settings_card;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::select::select;
use crate::components::copy_text::copy_text;
use crate::components::field::{field, field_description, field_label};
use crate::components::input::input;
use crate::components::switch::switch;
use crate::db::db;
use crate::features::caddy::Caddy;
use crate::features::domain::Resolution;
use crate::features::email::{self, MAX_ADDRESS, ServerMailboxMember};
use crate::features::mail_server::authentication::{Authentication, Verdict};
use crate::features::mail_server::blocklist;
use crate::features::mail_server::bounce::WRITTEN_HERE;
use crate::features::mail_server::certificate::CertificateStatus;
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::receiver::{self, Listening, Received, Receiver};
use crate::features::mail_server::records::{self, Dkim, Dmarc, Spf};
use crate::features::mail_server::sender::{self, OutgoingState, Sender, Sent};
use crate::features::mail_server::{self, MailServer, Reverse};
use crate::features::organization::Organization;
use crate::features::suppression::Suppression;
use crate::features::time_zone;

/// What the blocklist is, as its card says.
const BLOCKLIST_TEXT: &str = "A list of the addresses that send spam, which the mail server asks about each server that connects to deliver email, before it sends anything. It is off until you pick one: each list has terms of use of its own, which you accept by turning it on.";

/// What the suppression list is, as its card says.
const SUPPRESSION_TEXT: &str = "The addresses a receiving server said do not exist, or whose domain receives no email. oxploy sends them nothing more: an app's message skips them, and the Inbox asks before writing to one. Sending to addresses that are gone is what bought lists do, and it costs the server's address its name with the big providers. An address leaves the list once a message to it is taken, or when you take it off.";

/// What the server's own mailboxes are for, as their card says.
const MAILBOXES_TEXT: &str = "They always receive email, with no domain or mailbox to make: other mail servers write to postmaster about a problem with this one, and people report spam sent from it to abuse. Their members get a copy of what each receives at their own address, and may reply from there as it. Send one an email to try the mail server, and it shows under Received.";

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let mail = MailServer::get_in(&db(cx)).await?;
    let settings_url = href!(settings::page).resolve(cx);
    let host = mail.as_ref().map(|mail| mail.host.clone()).unwrap_or_default();
    let own_mailboxes = email::server_mailboxes(&db(cx)).await?;
    let (received, received_error) = match Receiver::get(cx).received().await {
        Ok(received) => (received, String::new()),
        Err(error) => (Vec::new(), error),
    };
    let (sent, sent_error) = match Sender::get(cx).sent().await {
        Ok(sent) => (sent, String::new()),
        Err(error) => (Vec::new(), error),
    };
    let test_text = format!(
        "From postmaster@{host}, signed with the hostname's DKIM key. Send it to a Gmail address, then open it there with Show original to see whether SPF, DKIM and DMARC passed."
    );
    let received_text = format!(
        "The last {}, for the server's mailboxes and every organization's domains, the newest first, with whether each sender passed SPF, DKIM and DMARC. One that fails DMARC is refused, or kept as spam, when its domain asks so. oxploy keeps every message as it arrived, in mail.db in its data folder, but shows what one says only in the Inbox of whoever reads its mailbox: postmaster's and abuse's are yours.",
        receiver::LISTED
    );
    let received_empty = format!(
        "Nothing yet. Reload the page after sending an email to postmaster@{host}, or to a mailbox of an organization's domain."
    );
    let sent_text = format!(
        "The last {}, from the server's postmaster and every organization's domains, with what each receiving server said. Reload the page to follow one. When a server says to try later, or cannot be reached, oxploy tries again for up to 5 days.",
        sender::LISTED
    );

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"Mail server"</h1>
                if let Some(mail) = &mail {
                    <p class="max-w-2xl text-sm text-muted-foreground">
                        "Receives and sends email at " <span class="font-mono text-foreground">(&mail.host)</span>
                        " for the organizations' domains, which each adds on its Email page, and for its own postmaster and abuse. Turned on "
                        created_at(seconds: mail.created_at)
                        " in " <a href=(&settings_url) class="font-medium text-foreground underline underline-offset-4">"Settings"</a>
                        ", where it is turned off too."
                    </p>
                } else {
                    <p class="max-w-2xl text-sm text-muted-foreground">
                        "The mail server is off. Turn it on in "
                        <a href=(&settings_url) class="font-medium text-foreground underline underline-offset-4">"Settings"</a>
                        ", with the hostname other mail servers will know this server by."
                    </p>
                }
            </div>
            if let Some(mail) = &mail {
                settings_card(
                    title: "DNS",
                    text: "The records the hostname needs, each with what the DNS says now, and whether email can come in and go out.",
                    mail_dns()
                )
                settings_card(
                    title: "Server mailboxes",
                    text: MAILBOXES_TEXT,
                    server_mailboxes(host: &mail.host, mailboxes: &own_mailboxes)
                )
                settings_card(title: "Blocklist", text: BLOCKLIST_TEXT, blocklist_form())
                settings_card(title: "Suppression list", text: SUPPRESSION_TEXT, suppression_card())
                settings_card(title: "Send a test email", text: &test_text, send_test())
                settings_card(
                    title: "Received",
                    text: &received_text,
                    received_list(messages: &received, error: &received_error, empty: &received_empty)
                )
                settings_card(
                    title: "Sent",
                    text: &sent_text,
                    sent_list(messages: &sent, error: &sent_error, empty: "Nothing yet. Send a test email above.")
                )
            }
        </div>
    })
}

/// The DNS records the mail server's hostname needs, each with what the DNS says now,
/// and whether email can leave this server. It looks them up once the page is
/// connected. A shard answers requests of its own, so it checks access itself.
#[shard]
async fn mail_dns(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let mail = MailServer::get_in(&db(cx)).await?;
    let address = mail_server::address(&Caddy::get(cx).ports().public_ips);
    let key = match &mail {
        Some(mail) => Some(DkimKey::of(&db(cx), &mail.host).await?),
        None => None,
    };
    let found = match (&mail, address, &key) {
        (Some(mail), Some(address), Some(key)) if connected(cx) => Some(tokio::join!(
            mail_server::a_record(&mail.host, address),
            mail_server::reverse(address, &mail.host),
            mail_server::port_25_open(),
            records::spf(&mail.host, address, &mail.host),
            records::dkim(key),
            records::dmarc(&mail.host),
        )),
        _ => None,
    };
    let (resolution, reverse, port_open, spf, dkim, dmarc) = match found {
        Some((resolution, reverse, port_open, spf, dkim, dmarc)) => {
            (Some(resolution), Some(reverse), Some(port_open), Some(spf), Some(dkim), Some(dmarc))
        }
        None => (None, None, None, None, None, None),
    };
    let a = a_check(resolution.as_ref());
    let ptr = ptr_check(reverse.as_ref());
    let port = port_check(port_open);
    let host = mail.as_ref().map(|mail| mail.host.as_str()).unwrap_or_default();
    let (spf, dkim, dmarc) = (spf_check(spf.as_ref(), host), dkim_check(dkim.as_ref()), dmarc_check(dmarc.as_ref()));
    let receiver = Receiver::get(cx);
    let listening = listening_check(&receiver.listening(), receiver.port());
    let tls = mail.as_ref().map(|mail| tls_check(&receiver.certificate(&mail.host)));

    Ok(view! {
        if let Some(mail) = &mail {
            check_line(check: &listening)
            if let Some(tls) = &tls {
                check_line(check: tls)
            }
            if let Some(address) = address.map(|address| address.to_string()) {
                <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                    dns_record(kind: "A", name: &mail.host, value: &address, check: &a)
                    dns_record(
                        kind: "PTR",
                        name: &address,
                        value: &mail.host,
                        check: &ptr,
                        note: "Set it at the provider of this server, not where the domain's DNS is. Receiving servers compare it with the name this one greets them with."
                    )
                    mx_record(host: &mail.host)
                </div>
                if let Some(key) = &key {
                    <p class="text-xs font-medium text-muted-foreground">"To send email, as its postmaster does, the hostname needs these too."</p>
                    <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                        sending_records(domain: &mail.host, host: &mail.host, key: key, spf: &spf, dkim: &dkim, dmarc: &dmarc)
                    </div>
                }
                check_line(check: &port)
                field_description(
                    "oxploy asks the DNS servers in charge of each name, so a change shows here once they have it. Other mail servers may keep seeing the old value for a while."
                )
            } else {
                <p class="flex items-start gap-2 rounded-lg bg-muted px-4 py-3 text-sm">
                    icon(data: iconify_icon!("lucide:triangle-alert"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-amber-700 dark:text-amber-400" })
                    <span>
                        "This machine has no public IPv4 address, which a mail server needs. Behind NAT, set "
                        <span class="font-mono">"OXPLOY_PUBLIC_IP"</span>
                        " to the address the internet reaches it at."
                    </span>
                </p>
            }
        }
    })
}

/// What a check found: nothing yet, what it should be, or a problem to fix.
pub(crate) enum Check {
    Checking,
    Good(String),
    Bad(String),
}

/// The A record of the mail server's hostname.
fn a_check(resolution: Option<&Resolution>) -> Check {
    match resolution {
        None => Check::Checking,
        Some(Resolution::Here) => Check::Good("Points here.".to_owned()),
        Some(Resolution::Cloudflare) => Check::Bad(
            "Goes through Cloudflare's proxy, which passes only web traffic. Set the record to DNS only.".to_owned(),
        ),
        Some(Resolution::Elsewhere(addresses)) => Check::Bad(format!(
            "Points to {}.",
            addresses.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        )),
        Some(Resolution::Nowhere) => Check::Bad("Has no record yet.".to_owned()),
    }
}

/// The PTR record of the server's address.
fn ptr_check(reverse: Option<&Reverse>) -> Check {
    match reverse {
        None => Check::Checking,
        Some(Reverse::Host) => Check::Good("Points back to it.".to_owned()),
        Some(Reverse::Other(name)) => Check::Bad(format!("Points to {name}.")),
        Some(Reverse::Missing) => Check::Bad("Has none yet.".to_owned()),
    }
}

/// Whether oxploy listens for email coming in.
fn listening_check(listening: &Listening, port: u16) -> Check {
    match listening {
        Listening::On => Check::Good(format!("Listening on port {port} for email coming in.")),
        Listening::Off => Check::Bad(format!("Not listening on port {port}.")),
        Listening::Denied => Check::Bad(format!(
            "Cannot listen on port {port}: only root may, unless oxploy's systemd service has AmbientCapabilities=CAP_NET_BIND_SERVICE. Add it, then restart oxploy."
        )),
        Listening::Taken => Check::Bad(format!(
            "Cannot listen on port {port}: another program listens on it, such as a mail server of the machine."
        )),
        Listening::Failed(error) => Check::Bad(format!("Cannot listen on port {port}: {error}.")),
    }
}

/// Whether senders can encrypt the email they send here.
fn tls_check(status: &CertificateStatus) -> Check {
    let date = |seconds: i64| {
        time_zone::at(jiff::Timestamp::from_second(seconds).unwrap_or_default())
            .strftime("%Y-%m-%d")
            .to_string()
    };
    match (status.valid_until, &status.error, status.asking) {
        (Some(until), None, _) => Check::Good(format!(
            "Senders can encrypt email coming in with STARTTLS. Its certificate, from Let's Encrypt, is valid until {}.",
            date(until)
        )),
        (Some(until), Some(error), _) => Check::Bad(format!(
            "The certificate is valid until {}, but a new one could not be got: {error}. oxploy tries again every hour.",
            date(until)
        )),
        (None, _, true) => Check::Bad(
            "Asking Let's Encrypt for a certificate, so that senders can encrypt email coming in. Reload the page in a minute.".to_owned(),
        ),
        (None, Some(error), false) => Check::Bad(format!(
            "Email comes in unencrypted: Let's Encrypt gave no certificate. {error}. oxploy tries again every hour, or when the mail server is turned on again."
        )),
        (None, None, false) => Check::Bad("Email comes in unencrypted: there is no certificate yet.".to_owned()),
    }
}

/// Whether email can leave this server on port 25.
fn port_check(open: Option<bool>) -> Check {
    match open {
        None => Check::Checking,
        Some(true) => Check::Good("Port 25 is open for email going out.".to_owned()),
        Some(false) => Check::Bad(
            "Port 25 is closed for email going out, or Gmail did not answer. Many providers block it on new servers and open it when asked.".to_owned(),
        ),
    }
}

/// The SPF record of a domain sending from the mail server at `host`.
pub(crate) fn spf_check(spf: Option<&Spf>, host: &str) -> Check {
    match spf {
        None => Check::Checking,
        Some(Spf::Passes) => Check::Good("Lets this server send for the domain.".to_owned()),
        Some(Spf::Fails(record)) => Check::Bad(format!(
            "Holds {record}, which does not let this server send for the domain. Add a:{host} to it, before its all."
        )),
        Some(Spf::Missing) => Check::Bad("Has none yet. Receiving servers trust the domain's email less without it.".to_owned()),
        Some(Spf::Several) => Check::Bad(
            "The domain has more than one SPF record, which receiving servers take as an error. Make them one.".to_owned(),
        ),
        Some(Spf::Unknown) => Check::Bad("The DNS did not answer. Reload the page to look again.".to_owned()),
    }
}

/// The DKIM record of a domain, which it must have to send.
pub(crate) fn dkim_check(dkim: Option<&Dkim>) -> Check {
    match dkim {
        None => Check::Checking,
        Some(Dkim::Matches) => Check::Good("Holds the domain's key, so its email can be sent.".to_owned()),
        Some(Dkim::Other) => Check::Bad(
            "Holds another key. Paste the value again: the domain sends no email until it matches.".to_owned(),
        ),
        Some(Dkim::Missing) => Check::Bad("Has none yet. The domain sends no email until it does.".to_owned()),
        Some(Dkim::Unknown) => Check::Bad("The DNS did not answer. Reload the page to look again.".to_owned()),
    }
}

/// The DMARC record of a domain.
pub(crate) fn dmarc_check(dmarc: Option<&Dmarc>) -> Check {
    match dmarc {
        None => Check::Checking,
        Some(Dmarc::Policy(policy)) if policy.is_empty() => Check::Bad(
            "Has one without a policy, p=, which receiving servers ignore.".to_owned(),
        ),
        Some(Dmarc::Policy(policy)) => Check::Good(format!("Has one, with policy {policy}.")),
        Some(Dmarc::Missing) => Check::Bad(
            "Has none yet. Gmail and Yahoo ask for one of domains that send them many emails a day.".to_owned(),
        ),
        Some(Dmarc::Unknown) => Check::Bad("The DNS did not answer. Reload the page to look again.".to_owned()),
    }
}

/// The TXT records `domain` needs to send email from the mail server at `host`, signed
/// with `key`, each with what the DNS holds now.
#[component]
pub(crate) async fn sending_records(
    domain: &str,
    host: &str,
    key: &DkimKey,
    spf: &Check,
    dkim: &Check,
    dmarc: &Check,
) -> Result<impl View> {
    let spf_value = records::spf_value(host);
    let spf_note = format!(
        "The servers that may send the domain's email. A domain has a single SPF record: if it has one already, such as Google's, add a:{host} to it, before its all."
    );
    let (dkim_name, dkim_value) = (key.name(), key.record());
    let (dmarc_name, dmarc_value) = (records::dmarc_name(domain), records::dmarc_value(domain));

    Ok(view! {
        dns_record(kind: "TXT", name: domain, value: &spf_value, check: spf, note: &spf_note)
        dns_record(
            kind: "TXT",
            name: &dkim_name,
            value: &dkim_value,
            check: dkim,
            note: "The public half of the domain's DKIM key, which checks the signature on each message. Paste it whole: most DNS panels split it into the pieces of 255 characters a TXT record holds."
        )
        dns_record(
            kind: "TXT",
            name: &dmarc_name,
            value: &dmarc_value,
            check: dmarc,
            note: "What receiving servers do with email that passes neither SPF nor DKIM for the domain. p=none asks only for their daily reports, which go to postmaster. Once those show no sender but this server, p=quarantine sends the rest to spam, and p=reject refuses it."
        )
    })
}

/// A DNS record to create, with buttons that copy its name and value, and what the DNS
/// says now.
#[component]
pub(crate) async fn dns_record(kind: &str, name: &str, value: &str, check: &Check, #[default] note: &str) -> Result<impl View> {
    Ok(view! {
        <div class="flex flex-col gap-2 p-4">
            <div class="flex flex-wrap items-center gap-2">
                <span class="rounded bg-muted px-1.5 py-0.5 font-mono text-xs font-medium">(kind)</span>
                copy_text(text: name)
                icon(data: iconify_icon!("lucide:arrow-right"), size: 14, attrs: attributes! { class="shrink-0 text-muted-foreground" })
                copy_text(text: value)
            </div>
            check_line(check: check)
            if !note.is_empty() {
                <p class="text-xs text-muted-foreground">(note)</p>
            }
        </div>
    })
}

/// The MX record each domain that receives email here needs.
#[component]
async fn mx_record(host: &str) -> Result<impl View> {
    Ok(view! {
        <div class="flex flex-col gap-2 p-4">
            <div class="flex flex-wrap items-center gap-2">
                <span class="rounded bg-muted px-1.5 py-0.5 font-mono text-xs font-medium">"MX"</span>
                <span class="text-sm text-muted-foreground">"Each email domain"</span>
                icon(data: iconify_icon!("lucide:arrow-right"), size: 14, attrs: attributes! { class="shrink-0 text-muted-foreground" })
                copy_text(text: host)
            </div>
            <p class="text-xs text-muted-foreground">
                "With priority 10. Add the domain on the Email page of its organization, with its mailboxes: email comes in only for those and for postmaster, and any other address is refused, unless the domain has a catch-all. To try it, use a subdomain, such as test.example.com: the domain's own email stays where it is."
            </p>
        </div>
    })
}

/// The mail server's own mailboxes, at its hostname `host`, with their members.
#[component]
async fn server_mailboxes(
    cx: &Cx,
    host: &str,
    mailboxes: &[(&'static str, Vec<ServerMailboxMember>)],
) -> Result<impl View> {
    let add_url = href!(add_server_member).resolve(cx);
    let remove_url = href!(remove_server_member).resolve(cx);
    let rows: Vec<_> = mailboxes
        .iter()
        .map(|(mailbox, members)| {
            let members: Vec<(u64, String)> = members.iter().map(|member| (member.id, member.address.clone())).collect();
            (format!("{mailbox}@{host}"), *mailbox, members)
        })
        .collect();

    Ok(view! {
        <ul class="divide-y divide-border rounded-lg border border-border">
            #[key(address.clone())]
            for (address, mailbox, members) in &rows {
                <li class="flex flex-col gap-3 p-4">
                    <div class="flex items-center">copy_text(text: address)</div>
                    mailbox_members(
                        address: address,
                        name: "mailbox",
                        value: mailbox,
                        members: members,
                        add_url: &add_url,
                        remove_url: &remove_url,
                        description: "An address elsewhere, such as a Gmail one, of someone who looks after this server."
                    )
                </li>
            }
        </ul>
    })
}

/// The form that sends a test email from the mail server's postmaster. Its button waits
/// until the hostname's DKIM record holds its key, looked up once the page is connected.
/// A shard answers requests of its own, so it checks access itself.
#[shard]
async fn send_test(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let host = MailServer::get_in(&db(cx)).await?.map(|server| server.host);
    // Why the button waits, if it does.
    let waiting = match &host {
        Some(host) if connected(cx) => match records::dkim(&DkimKey::of(&db(cx), host).await?).await {
            Dkim::Matches => None,
            Dkim::Unknown => Some(Check::Bad(
                "The DNS did not say what the hostname's DKIM record holds. Reload the page to look again.".to_owned(),
            )),
            Dkim::Missing | Dkim::Other => Some(Check::Bad(
                "It sends once the hostname's DKIM record above holds its key. Publish it, then reload the page.".to_owned(),
            )),
        },
        _ => Some(Check::Checking),
    };
    let action = href!(send_test_email).resolve(cx);
    let to_id = element_id(cx);

    Ok(view! {
        <form method="post" action=(&action) class="flex flex-col gap-3 sm:flex-row sm:items-end">
            field(
                attrs: attributes! { class="flex-1" },
                field_label(attrs: attributes! { for=(&to_id) }, "To")
                input(
                    attrs: attributes! {
                        id=(&to_id)
                        name="to"
                        type="email"
                        placeholder="ana@gmail.com"
                        required=""
                        maxlength=(MAX_ADDRESS.to_string())
                        class="font-mono"
                        spellcheck="false"
                        autocomplete="off"
                        autocapitalize="off"
                    }
                )
            )
            button(
                attrs: attributes! { type="submit" disabled=(waiting.is_some().then_some("")) },
                icon(data: iconify_icon!("lucide:send"))
                "Send"
            )
        </form>
        if let Some(waiting) = &waiting {
            check_line(check: waiting)
        }
    })
}

/// The blocklist's form, with whether the list answers this server, which it looks up
/// once the page is connected, through its test entry. A shard answers requests of its
/// own, so it checks access itself.
#[shard]
async fn blocklist_form(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let server = MailServer::get_in(&db(cx)).await?;
    let zone = server.as_ref().and_then(|server| server.blocklist.clone());
    let refuses = server.as_ref().is_some_and(MailServer::refuses_listed);
    let check = match &zone {
        None => None,
        Some(_) if !connected(cx) => Some(Check::Checking),
        Some(zone) => Some(match mail_server::resolver() {
            Err(problem) => Check::Bad(format!("This server's DNS resolver cannot be set up: {problem}")),
            Ok(resolver) => match blocklist::test(&resolver, zone).await {
                Ok(_) => Check::Good(format!(
                    "{} answers this server: it lists its test entry 127.0.0.2, as it should.",
                    blocklist::name(zone)
                )),
                Err(why) => Check::Bad(format!("{why}. Until it answers, no sender is held back.")),
            },
        }),
    };
    let action = href!(set_blocklist).resolve(cx);
    let (zone_id, zone_about) = (element_id(cx), element_id(cx));

    Ok(view! {
        <form method="post" action=(&action) class="flex flex-col gap-4">
            field(
                field_label(attrs: attributes! { for=(&zone_id) }, "Zone")
                input(
                    attrs: attributes! {
                        id=(&zone_id)
                        name="zone"
                        value=(zone.clone().unwrap_or_default())
                        placeholder=(blocklist::SPAMHAUS)
                        maxlength="253"
                        aria-describedby=(&zone_about)
                        class="font-mono"
                        spellcheck="false"
                        autocomplete="off"
                        autocapitalize="off"
                    }
                )
                field_description(
                    attrs: attributes! { id=(&zone_about) },
                    "zen.spamhaus.org is Spamhaus's free public mirror, for non-commercial use only, which refuses lookups that come through public resolvers such as 1.1.1.1. A company uses Spamhaus's Data Query Service instead, with the zone that holds the key it gives: <key>.zen.dq.spamhaus.net. Another list works the same way, with its own zone. Leave it empty to turn it off."
                )
            )
            <label class="flex cursor-pointer items-start gap-3">
                switch(attrs: attributes! { name="refuses" value="on" checked=(refuses.then_some("")) class="mt-0.5" })
                <span class="flex flex-col gap-0.5">
                    <span class="text-sm font-medium">"Refuse listed senders as they connect"</span>
                    <span class="text-xs text-muted-foreground">"While it is off, what they send is kept in the Spam folder of its mailboxes, with why, so that a mistake of the list loses nothing. Turn it on once the list has made none for a while."</span>
                </span>
            </label>
            <div class="flex justify-end">
                button(attrs: attributes! { type="submit" }, "Save")
            </div>
        </form>
        if let Some(check) = &check {
            check_line(check: check)
        }
    })
}

/// The suppression list's scope, and every address on it, with the organization whose
/// message bounced. A shard answers requests of its own, so it checks access itself.
#[shard]
async fn suppression_card(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let per_organization = MailServer::get_in(&db(cx))
        .await?
        .is_some_and(|server| server.suppresses_per_organization());
    let mut rows = Vec::new();
    for entry in Suppression::all_in(&db(cx)).await? {
        let who = match entry.organization_id {
            Some(id) => Organization::filter_by_id(id)
                .first()
                .exec(&mut db(cx))
                .await?
                .map_or_else(|| "An organization gone since".to_owned(), |organization| organization.name),
            None => "The mail server's own mailboxes".to_owned(),
        };
        rows.push(SuppressedRow { id: entry.id, address: entry.address, who, reason: entry.reason, at: entry.created_at });
    }
    let scope_url = href!(set_suppression_scope).resolve(cx);
    let remove_url = href!(remove_suppression).resolve(cx);
    let scope_id = element_id(cx);

    Ok(view! {
        <form method="post" action=(&scope_url) class="flex flex-col gap-2 sm:flex-row sm:items-center">
            <label for=(&scope_id) class="shrink-0 text-sm font-medium">"An address on it holds for"</label>
            select(
                attrs: attributes! { id=(&scope_id) name="scope" class="sm:max-w-xs" },
                <option value="server" selected=((!per_organization).then_some(""))>"The whole server"</option>
                <option value="organization" selected=(per_organization.then_some(""))>"The organization whose message bounced"</option>
            )
            button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Save")
        </form>
        field_description(
            "The whole server keeps every organization from writing to an address one of them found gone, which spares the address all their email leaves from. The other way, each organization keeps its own list."
        )
        suppression_list(rows: &rows, remove_url: &remove_url, removes: true, empty: "No address yet. One goes on it when a receiving server says it does not exist.")
    })
}

/// An address on the suppression list, as a list of them shows it.
pub(crate) struct SuppressedRow {
    pub id: u64,
    pub address: String,
    /// Whose message bounced.
    pub who: String,
    pub reason: String,
    /// When it went on the list, in seconds since the Unix epoch.
    pub at: i64,
}

/// Addresses on the suppression list, each with why and when, and a button that takes it
/// off for whoever `removes`, which sends its ID to `remove_url`. `empty` when there are
/// none.
#[component]
pub(crate) async fn suppression_list(rows: &[SuppressedRow], remove_url: &str, removes: bool, empty: &str) -> Result<impl View> {
    Ok(view! {
        if rows.is_empty() {
            <p class="rounded-lg border border-dashed border-border px-4 py-3 text-sm text-muted-foreground">(empty)</p>
        } else {
            <ul class="divide-y divide-border rounded-lg border border-border">
                #[key(row.id)]
                for row in rows {
                    <li class="flex flex-col gap-2 p-4 sm:flex-row sm:items-start sm:justify-between">
                        <div class="flex min-w-0 flex-col gap-0.5">
                            <span class="font-mono text-sm break-all">(&row.address)</span>
                            <span class="text-xs break-all text-muted-foreground">(&row.reason)</span>
                            <span class="text-xs text-muted-foreground">(&row.who) " · " created_at(seconds: row.at)</span>
                        </div>
                        if removes {
                            <form method="post" action=(remove_url) class="shrink-0">
                                <input type="hidden" name="id" value=(row.id.to_string())>
                                button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Take off")
                            </form>
                        }
                    </li>
                }
            </ul>
        }
    })
}

/// The messages sent, the newest first, why they cannot be read, or `empty` when there
/// are none.
#[component]
pub(crate) async fn sent_list(messages: &[Sent], #[default] error: &str, empty: &str) -> Result<impl View> {
    Ok(view! {
        if !error.is_empty() {
            <p class="rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The messages cannot be read: " (error)</p>
        } else if messages.is_empty() {
            <p class="rounded-lg border border-dashed border-border px-4 py-3 text-sm text-muted-foreground">(empty)</p>
        } else {
            <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                #[key(message.id)]
                for message in messages {
                    sent_message(message: message)
                }
            </div>
        }
    })
}

/// A message sent, which opens to how its delivery went. What it said is not shown:
/// only whoever reads its mailbox reads it, in their inbox.
#[component]
async fn sent_message(message: &Sent) -> Result<impl View> {
    let (status, color) = match message.state {
        OutgoingState::Queued if message.attempts == 0 => ("Sending…".to_owned(), "text-muted-foreground"),
        OutgoingState::Queued => (
            format!(
                "Trying again at {}",
                time_zone::at(jiff::Timestamp::from_second(message.next_attempt_at).unwrap_or_default()).strftime("%H:%M")
            ),
            "text-amber-700 dark:text-amber-400",
        ),
        OutgoingState::Sent => ("Sent".to_owned(), "text-emerald-600 dark:text-emerald-400"),
        OutgoingState::Failed => ("Failed".to_owned(), "text-destructive"),
    };
    let when = message.finished_at.unwrap_or(message.queued_at);
    let to = if message.copy { "copy for the member " } else { "to " };
    let none_yet = |text: &str| if text.is_empty() { "None yet".to_owned() } else { text.to_owned() };
    let server = none_yet(&message.mx);
    let reply = none_yet(&message.reply);
    let encryption = match (&message.tls, message.state) {
        (Some(tls), _) => tls.clone(),
        (None, OutgoingState::Sent) => "None: it went unencrypted".to_owned(),
        (None, _) => "None yet".to_owned(),
    };

    Ok(view! {
        <details class="group">
            <summary class="flex cursor-pointer items-start gap-2 px-4 py-3 select-none">
                icon(data: iconify_icon!("lucide:chevron-right"), size: 14, attrs: attributes! { class="mt-1 shrink-0 transition-transform group-open:rotate-90" })
                <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                    <span class="truncate font-mono text-sm">(&message.from)</span>
                    <span class="truncate font-mono text-xs text-muted-foreground">(to) (&message.to)</span>
                </div>
                <div class="flex shrink-0 flex-col items-end gap-0.5 text-xs">
                    <span class=(color)>(&status)</span>
                    <span class="text-muted-foreground">created_at(seconds: when)</span>
                </div>
            </summary>
            <div class="flex flex-col gap-3 border-t border-border px-4 py-3">
                <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[8rem_minmax(0,1fr)]">
                    <dt class="font-medium">"MAIL FROM"</dt>
                    <dd class="font-mono break-all text-muted-foreground">(&message.from)</dd>
                    <dt class="font-medium">"RCPT TO"</dt>
                    <dd class="font-mono break-all text-muted-foreground">(&message.to)</dd>
                    <dt class="font-medium">"Server"</dt>
                    <dd class="font-mono break-all text-muted-foreground">(&server)</dd>
                    <dt class="font-medium">"Encryption"</dt>
                    <dd class="font-mono break-all text-muted-foreground">(&encryption)</dd>
                    <dt class="font-medium">"Reply"</dt>
                    <dd class=(format!("font-mono break-all {color}"))>(&reply)</dd>
                    <dt class="font-medium">"Attempts"</dt>
                    <dd class="text-muted-foreground">(message.attempts.to_string())</dd>
                </dl>
            </div>
        </details>
    })
}

/// The messages received, the newest first, why they cannot be read, or `empty` when
/// there are none.
#[component]
pub(crate) async fn received_list(messages: &[Received], #[default] error: &str, empty: &str) -> Result<impl View> {
    Ok(view! {
        if !error.is_empty() {
            <p class="rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The messages cannot be read: " (error)</p>
        } else if messages.is_empty() {
            <p class="rounded-lg border border-dashed border-border px-4 py-3 text-sm text-muted-foreground">(empty)</p>
        } else {
            <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                #[key(message.id)]
                for message in messages {
                    received_message(message: message)
                }
            </div>
        }
    })
}

/// A message received, which opens to how it came in, whether its sender passed SPF,
/// DKIM and DMARC, and why it is spam if it is. What it says is not shown: only whoever
/// reads its mailbox reads it, in their inbox.
#[component]
async fn received_message(message: &Received) -> Result<impl View> {
    // A notice oxploy wrote itself, that a message did not reach someone.
    let notice = message.peer == WRITTEN_HERE;
    let sender = if notice {
        "A notice from this server"
    } else if message.from.is_empty() {
        "A bounce"
    } else {
        message.from.as_str()
    };
    let to = message.to.join(", ");
    let envelope_from = if message.from.is_empty() { "<>".to_owned() } else { message.from.clone() };
    let sent_by = format!("{} ({})", message.helo, message.peer);
    let encryption = message.tls.as_deref().unwrap_or("None: it came unencrypted");
    let checks = checks(message.authentication.as_ref());
    let size = format!("{:.1} KB", message.message.len() as f64 / 1024.0);

    Ok(view! {
        <details class="group">
            <summary class="flex cursor-pointer items-start gap-2 px-4 py-3 select-none">
                icon(data: iconify_icon!("lucide:chevron-right"), size: 14, attrs: attributes! { class="mt-1 shrink-0 transition-transform group-open:rotate-90" })
                <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                    <span class="truncate font-mono text-sm">(sender)</span>
                    <span class="truncate font-mono text-xs text-muted-foreground">"to " (&to)</span>
                </div>
                <div class="flex shrink-0 flex-col items-end gap-0.5 text-xs">
                    if message.spam.is_some() {
                        <span class="rounded-full bg-amber-500/15 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-400">"Spam"</span>
                    }
                    <span class="text-muted-foreground">created_at(seconds: message.at)</span>
                </div>
            </summary>
            <div class="flex flex-col gap-3 border-t border-border px-4 py-3">
                <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[8rem_minmax(0,1fr)]">
                    if let Some(why) = &message.spam {
                        <dt class="font-medium">"Spam"</dt>
                        <dd class="break-all text-amber-700 dark:text-amber-400">(why)</dd>
                    }
                    if notice {
                        <dt class="font-medium">"Written by"</dt>
                        <dd class="text-muted-foreground">"This server, to tell the mailbox that a message it sent did not reach someone. It never left the server."</dd>
                        <dt class="font-medium">"To"</dt>
                        <dd class="font-mono break-all text-muted-foreground">(&to)</dd>
                    } else {
                        <dt class="font-medium">"MAIL FROM"</dt>
                        <dd class="font-mono break-all text-muted-foreground">(&envelope_from)</dd>
                        <dt class="font-medium">"RCPT TO"</dt>
                        <dd class="font-mono break-all text-muted-foreground">(&to)</dd>
                        <dt class="font-medium">"Sent by"</dt>
                        <dd class="font-mono break-all text-muted-foreground">(&sent_by)</dd>
                        <dt class="font-medium">"Encryption"</dt>
                        <dd class="font-mono break-all text-muted-foreground">(encryption)</dd>
                        #[key(index)]
                        for (index, (name, text, color)) in checks.iter().enumerate() {
                            <dt class="font-medium">(name)</dt>
                            <dd class=(format!("font-mono break-all {color}"))>(text)</dd>
                        }
                    }
                    <dt class="font-medium">"Size"</dt>
                    <dd class="text-muted-foreground">(&size)</dd>
                </dl>
            </div>
        </details>
    })
}

/// The rows that say whether a message's sender passed SPF, DKIM and DMARC, each with
/// its text and color.
fn checks(authentication: Option<&Authentication>) -> Vec<(&'static str, String, &'static str)> {
    let Some(authentication) = authentication else {
        return vec![(
            "Sender",
            "Not checked: it arrived before oxploy checked SPF, DKIM and DMARC".to_owned(),
            "text-muted-foreground",
        )];
    };
    let mut rows = vec![("SPF", verdict(&authentication.spf, ""), color(&authentication.spf))];
    if authentication.dkim.is_empty() {
        rows.push(("DKIM", "none: the message is not signed".to_owned(), "text-muted-foreground"));
    }
    for signature in &authentication.dkim {
        let key = if signature.selector.is_empty() {
            String::new()
        } else {
            format!("key {}", signature.selector)
        };
        rows.push(("DKIM", verdict(&signature.verdict, &key), color(&signature.verdict)));
    }
    let policy = if authentication.policy.is_empty() {
        String::new()
    } else {
        format!("policy {}", authentication.policy)
    };
    rows.push(("DMARC", verdict(&authentication.dmarc, &policy), color(&authentication.dmarc)));
    rows
}

/// A check's result, as in `pass · gmail.com · key 20251104`, and why it did not pass.
fn verdict(verdict: &Verdict, extra: &str) -> String {
    let mut text = [verdict.result.as_str(), verdict.domain.as_str(), extra]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if !verdict.reason.is_empty() {
        text = format!("{text}: {}", verdict.reason);
    }
    text
}

/// Green for a pass, muted when there was nothing to check, amber otherwise.
fn color(verdict: &Verdict) -> &'static str {
    match verdict.result.as_str() {
        "pass" => "text-emerald-600 dark:text-emerald-400",
        "none" => "text-muted-foreground",
        _ => "text-amber-700 dark:text-amber-400",
    }
}

/// What a check found, with an icon and a color.
#[component]
pub(crate) async fn check_line(check: &Check) -> Result<impl View> {
    let (symbol, color, text) = match check {
        Check::Checking => (iconify_icon!("lucide:loader"), "text-muted-foreground", "Checking…"),
        Check::Good(text) => (
            iconify_icon!("lucide:circle-check"),
            "text-emerald-600 dark:text-emerald-400",
            text.as_str(),
        ),
        Check::Bad(text) => (
            iconify_icon!("lucide:triangle-alert"),
            "text-amber-700 dark:text-amber-400",
            text.as_str(),
        ),
    };

    Ok(view! {
        <p class=(format!("flex items-start gap-1.5 text-xs {color}"))>
            icon(data: symbol, size: 12, attrs: attributes! { class="mt-0.5 shrink-0" })
            <span>(text)</span>
        </p>
    })
}

/// The test email form: who it goes to.
#[derive(Deserialize)]
struct TestEmailForm {
    to: String,
}

/// Sends a test email from the mail server's postmaster.
#[route(POST "./send-test-email")]
async fn send_test_email(cx: &Cx, Form(form): Form<TestEmailForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let Some(server) = MailServer::get_in(&db(cx)).await? else {
        return Err(bad_request("The mail server is off").into());
    };
    let from = format!("postmaster@{}", server.host);
    if let Err(problem) = email::send_test(&db(cx), Sender::get(cx), &from, None, &form.to).await? {
        return Err(bad_request(problem).into());
    }
    Ok(see_other(href!(page).resolve(cx)))
}

/// The blocklist form: its zone, empty for none, and whether listed senders are refused.
#[derive(Deserialize)]
struct BlocklistForm {
    #[serde(default)]
    zone: String,
    #[serde(default)]
    refuses: Option<String>,
}

/// Picks the blocklist the mail server asks about each sending server, or none.
#[route(POST "./set-blocklist")]
async fn set_blocklist(cx: &Cx, Form(form): Form<BlocklistForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let Some(mut server) = MailServer::get_in(&db(cx)).await? else {
        return Err(bad_request("The mail server is off").into());
    };
    if let Err(problem) = server.set_blocklist(&db(cx), &form.zone, form.refuses.is_some()).await? {
        return Err(bad_request(problem).into());
    }
    Ok(see_other(href!(page).resolve(cx)))
}

/// The suppression list's scope form: `server` or `organization`.
#[derive(Deserialize)]
struct SuppressionScopeForm {
    scope: String,
}

/// Has an address on the suppression list hold for the whole server, or for the
/// organization whose message bounced.
#[route(POST "./set-suppression-scope")]
async fn set_suppression_scope(cx: &Cx, Form(form): Form<SuppressionScopeForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let Some(mut server) = MailServer::get_in(&db(cx)).await? else {
        return Err(bad_request("The mail server is off").into());
    };
    let per_organization = match form.scope.as_str() {
        "server" => false,
        "organization" => true,
        _ => return Err(bad_request("Pick the whole server, or the organization").into()),
    };
    server.set_suppression_scope(&db(cx), per_organization).await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// A form that names an address on the suppression list.
#[derive(Deserialize)]
struct SuppressionForm {
    id: u64,
}

/// Takes an address off the suppression list.
#[route(POST "./remove-suppression")]
async fn remove_suppression(cx: &Cx, Form(form): Form<SuppressionForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let entry = Suppression::find(&db(cx), form.id).await?.ok_or_not_found()?;
    entry.remove(&db(cx)).await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// The form that adds a member to one of the mail server's own mailboxes.
#[derive(Deserialize)]
struct ServerMemberForm {
    mailbox: String,
    address: String,
}

/// Adds a member to one of the mail server's own mailboxes.
#[route(POST "./add-server-member")]
async fn add_server_member(cx: &Cx, Form(form): Form<ServerMemberForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    if let Err(problem) = ServerMailboxMember::add(&db(cx), &form.mailbox, &form.address).await? {
        return Err(bad_request(problem).into());
    }
    Ok(see_other(href!(page).resolve(cx)))
}

/// The form that names a member of one of the mail server's own mailboxes.
#[derive(Deserialize)]
struct ChosenServerMember {
    mailbox: String,
    id: u64,
}

/// Removes a member of one of the mail server's own mailboxes.
#[route(POST "./remove-server-member")]
async fn remove_server_member(cx: &Cx, Form(form): Form<ChosenServerMember>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let member = ServerMailboxMember::find_of(&db(cx), &form.mailbox, form.id)
        .await?
        .ok_or_not_found()?;
    member.remove(&db(cx)).await?;
    Ok(see_other(href!(page).resolve(cx)))
}
