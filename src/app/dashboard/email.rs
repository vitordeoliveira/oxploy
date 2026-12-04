//! The active organization's email: the domains it receives and sends email at, on this
//! server's mail server, each with whether its DNS records are in place, and the
//! addresses its messages found gone, on the suppression list. Any of its projects may
//! use them. Each domain has a page of its own, with its mailboxes. See
//! [`email`](crate::features::email).

pub mod domain_id;

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{IconData, icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        href, page, raw_path_params, route,
    },
    runtime::{connected, shard},
    view::{View, attributes, component, element_id, view},
};

use super::mail_server::{Check, SuppressedRow, dkim_check, dmarc_check, spf_check, suppression_list};
use super::projects::project_id::services::service_id::settings_card;
use super::{allows, require_access, require_sign_in, settings};
use crate::features::permission::{Access, Area};
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::field::{field, field_description, field_label};
use crate::components::input::input;
use crate::db::db;
use crate::features::caddy::Caddy;
use crate::features::email::{EmailDomain, MAX_ADDRESS, Mail};
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::{self, MailServer, Mx, records};
use crate::features::suppression::Suppression;
use crate::features::user::Role;
use domain_id::DomainId;

/// The organization's domains, each with how its DNS records stand, and the form that
/// adds one.
#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let owns_server = require_sign_in(cx).await?.user.role == Role::SuperAdmin;
    let organization = require_access(cx, Area::Email, Access::View).await?;
    let manages = allows(cx, Area::Email, Access::Manage).await?;
    let mail = Mail::of(&db(cx), organization.id).await?;
    let server = MailServer::get_in(&db(cx)).await?;
    let action = href!(add_domain).resolve(cx);
    let domain_id = element_id(cx);
    let suppressed: Vec<SuppressedRow> = Suppression::of_organization(&db(cx), organization.id)
        .await?
        .into_iter()
        .map(|entry| SuppressedRow {
            id: entry.id,
            address: entry.address,
            who: organization.name.clone(),
            reason: entry.reason,
            at: entry.created_at,
        })
        .collect();
    let per_organization = server.as_ref().is_some_and(MailServer::suppresses_per_organization);
    let suppression_text = if per_organization {
        "The addresses a receiving server said do not exist when this organization wrote to them. Its mailboxes send them nothing more: an app's message skips them, and the Inbox asks first. One leaves the list once a message to it is taken, or when taken off."
    } else {
        "The addresses a receiving server said do not exist when this organization wrote to them. No mailbox of the server sends them anything more, as the super admin keeps the list for the whole server: an app's message skips them, and the Inbox asks first. One leaves the list once a message to it is taken, or when taken off."
    };
    let remove_url = href!(remove_suppression).resolve(cx);
    let domains: Vec<(u64, String, String, String)> = mail
        .domains
        .iter()
        .map(|domain| {
            let count = mail
                .mailboxes
                .iter()
                .filter(|(mailbox, _)| mailbox.domain_id == domain.id)
                .count();
            let mailboxes = match count {
                0 => "No mailbox yet".to_owned(),
                1 => "1 mailbox".to_owned(),
                count => format!("{count} mailboxes"),
            };
            let url = href!(domain_id::page, DomainId(domain.id)).resolve(cx);
            (domain.id, domain.name.clone(), mailboxes, url)
        })
        .collect();

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"Email"</h1>
                <p class="max-w-2xl text-sm text-muted-foreground">
                    "The domains " (&organization.name) " receives and sends email at, with their mailboxes, on this server's mail server. Any of its projects may use them."
                </p>
            </div>
            if server.is_none() {
                mail_server_off(owns_server: owns_server)
            }
            settings_card(
                title: "Domains",
                text: "Each one's MX record points to the mail server, which takes email only for its mailboxes and for postmaster, or for any address once it has a catch-all. Its TXT records let it send. Open a domain for its records and mailboxes.",
                if manages {
                <form method="post" action=(&action) class="flex flex-col gap-3 sm:flex-row sm:items-end">
                    field(
                        attrs: attributes! { class="flex-1" },
                        field_label(attrs: attributes! { for=(&domain_id) }, "Domain")
                        input(
                            attrs: attributes! {
                                id=(&domain_id)
                                name="name"
                                placeholder="example.com"
                                required=""
                                maxlength=(MAX_ADDRESS.to_string())
                                class="font-mono"
                                spellcheck="false"
                                autocomplete="off"
                                autocapitalize="off"
                            }
                        )
                    )
                    button(attrs: attributes! { type="submit" }, icon(data: iconify_icon!("lucide:plus")) "Add domain")
                </form>
                }
                if domains.is_empty() {
                    <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                        "No domain yet. To try it, add a subdomain, such as test.example.com, whose MX record you can point here without moving the domain's own email."
                    </p>
                } else {
                    <ul class="divide-y divide-border rounded-lg border border-border">
                        #[key(*id)]
                        for (id, name, mailboxes, url) in &domains {
                            <li class="relative flex flex-col gap-2 p-4 transition-colors hover:bg-muted/50 sm:flex-row sm:items-center sm:justify-between">
                                <div class="flex min-w-0 flex-col gap-0.5">
                                    // The link covers the row, so the whole row opens the domain.
                                    <a href=(url) class="truncate font-mono text-sm font-medium after:absolute after:inset-0">(name)</a>
                                    <span class="text-xs text-muted-foreground">(mailboxes)</span>
                                </div>
                                domain_status(domain_id: *id)
                            </li>
                        }
                    </ul>
                }
            )
            settings_card(
                title: "Suppression list",
                text: suppression_text,
                suppression_list(rows: &suppressed, remove_url: &remove_url, removes: manages, empty: "No address yet. One goes on it when a receiving server says it does not exist.")
            )
        </div>
    })
}

/// A form that names an address on the suppression list.
#[derive(Deserialize)]
struct SuppressionForm {
    id: u64,
}

/// Takes one of the organization's addresses off the suppression list.
#[route(POST "./remove-suppression")]
async fn remove_suppression(cx: &Cx, Form(form): Form<SuppressionForm>) -> Result<SeeOther> {
    let organization = require_access(cx, Area::Email, Access::Manage).await?;
    let entry = Suppression::find(&db(cx), form.id)
        .await?
        .filter(|entry| entry.organization_id == Some(organization.id))
        .ok_or_not_found()?;
    entry.remove(&db(cx)).await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// What the email pages say while the mail server is off: how it is turned on, for the
/// super admin, who owns the server.
#[component]
async fn mail_server_off(cx: &Cx, owns_server: bool) -> Result<impl View> {
    let settings_url = href!(settings::page).resolve(cx);

    Ok(view! {
        <p class="flex items-start gap-2 rounded-lg bg-muted px-4 py-3 text-sm">
            icon(data: iconify_icon!("lucide:triangle-alert"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-amber-700 dark:text-amber-400" })
            if owns_server {
                <span>
                    "The mail server is off, so no email comes in or goes out. Turn it on in "
                    <a href=(&settings_url) class="font-medium underline underline-offset-2">"Settings"</a>
                    ", with the hostname other mail servers know this server by, for the MX records to point to."
                </span>
            } else {
                <span>"The mail server is off, so no email comes in or goes out. The server's super admin turns it on."</span>
            }
        </p>
    })
}

/// Whether the MX, SPF, DKIM and DMARC records of the domain of `domain_id` are in
/// place, looked up once the page is connected, since a lookup can take seconds. A
/// shard answers requests of its own, so it checks access itself.
#[shard]
async fn domain_status(cx: &Cx, domain_id: u64) -> Result<impl View> {
    let organization = require_access(cx, Area::Email, Access::View).await?;
    let domain = EmailDomain::find_of(&db(cx), organization.id, domain_id)
        .await?
        .ok_or_not_found()?;
    let checks = match MailServer::get_in(&db(cx)).await? {
        Some(server) if connected(cx) => {
            let key = DkimKey::of(&db(cx), &domain.name).await?;
            Some(look_up(cx, &domain.name, &server.host, &key).await)
        }
        Some(_) => Some(DnsChecks::checking()),
        None => None,
    };

    Ok(view! { status_badges(checks: checks.as_ref()) })
}

/// A badge for each of a domain's records, green once it is in place.
#[component]
async fn status_badges(checks: Option<&DnsChecks>) -> Result<impl View> {
    let badges: Vec<(&str, &str, &str, IconData)> = match checks {
        Some(checks) => checks
            .all()
            .into_iter()
            .map(|(name, check)| {
                let (color, text, symbol) = match check {
                    Check::Checking => (
                        "border-border text-muted-foreground",
                        "Checking…",
                        iconify_icon!("lucide:loader"),
                    ),
                    Check::Good(text) => (
                        "border-emerald-600/30 text-emerald-700 dark:text-emerald-400",
                        text.as_str(),
                        iconify_icon!("lucide:check"),
                    ),
                    Check::Bad(text) => (
                        "border-amber-600/40 text-amber-700 dark:text-amber-400",
                        text.as_str(),
                        iconify_icon!("lucide:x"),
                    ),
                };
                (name, color, text, symbol)
            })
            .collect(),
        None => Vec::new(),
    };

    Ok(view! {
        if !badges.is_empty() {
            <ul class="flex shrink-0 flex-wrap gap-1.5" aria-label="DNS records">
                #[key(*name)]
                for (name, color, text, symbol) in &badges {
                    <li
                        title=(format!("{name}: {text}"))
                        class=(format!("inline-flex items-center gap-1 rounded-full border px-2 py-0.5 font-mono text-xs {color}"))
                    >
                        icon(data: symbol.clone(), size: 12)
                        (*name)
                    </li>
                }
            </ul>
        }
    })
}

/// What the DNS holds for a domain's records, against what it needs.
struct DnsChecks {
    mx: Check,
    spf: Check,
    dkim: Check,
    dmarc: Check,
}

impl DnsChecks {
    /// Nothing looked up yet.
    fn checking() -> DnsChecks {
        DnsChecks {
            mx: Check::Checking,
            spf: Check::Checking,
            dkim: Check::Checking,
            dmarc: Check::Checking,
        }
    }

    /// Each record's name and check, in the order they are set up.
    fn all(&self) -> [(&'static str, &Check); 4] {
        [("MX", &self.mx), ("SPF", &self.spf), ("DKIM", &self.dkim), ("DMARC", &self.dmarc)]
    }
}

/// Looks up the MX, SPF, DKIM and DMARC records of `domain` at once, for the mail
/// server at `host`, which signs its email with `key`.
async fn look_up(cx: &Cx, domain: &str, host: &str, key: &DkimKey) -> DnsChecks {
    let address = mail_server::address(&Caddy::get(cx).ports().public_ips);
    let spf = async {
        match address {
            Some(address) => Some(records::spf(domain, address, host).await),
            None => None,
        }
    };
    let (mx, spf, dkim, dmarc) = tokio::join!(
        mail_server::mx(domain, host),
        spf,
        records::dkim(key),
        records::dmarc(domain)
    );
    DnsChecks {
        mx: mx_check(&mx),
        spf: match spf {
            Some(spf) => spf_check(Some(&spf), host),
            None => Check::Bad("This machine has no public IPv4 address to check it with.".to_owned()),
        },
        dkim: dkim_check(Some(&dkim)),
        dmarc: dmarc_check(Some(&dmarc)),
    }
}

/// What the MX records found say.
fn mx_check(mx: &Mx) -> Check {
    match mx {
        Mx::Here => Check::Good("Points here.".to_owned()),
        Mx::Elsewhere(exchanges) => Check::Bad(format!(
            "Points to {}: the domain's email still goes there.",
            exchanges.join(", ")
        )),
        Mx::Missing => Check::Bad("Has no MX record yet.".to_owned()),
        Mx::Unknown => Check::Bad("The DNS did not answer. Reload the page to look again.".to_owned()),
    }
}

/// The members of the mailbox at `address`, each with a button that removes it, and the
/// form that adds one, unless they are `read_only`. Both forms send `value` as `name`,
/// which names the mailbox, with the member's `id` or its `address`.
#[component]
pub(crate) async fn mailbox_members(
    cx: &Cx,
    address: &str,
    name: &str,
    value: &str,
    members: &[(u64, String)],
    add_url: &str,
    remove_url: &str,
    description: &str,
    #[default] read_only: bool,
) -> Result<impl View> {
    let description_id = element_id(cx);

    Ok(view! {
        <div class="flex flex-wrap items-center gap-2 text-sm">
            <span class="text-xs font-medium text-muted-foreground">"Members"</span>
            if members.is_empty() {
                <span class="text-xs text-muted-foreground">"none yet"</span>
            }
            #[key(*id)]
            for (id, member) in members {
                if read_only {
                    <span class="rounded-full border border-border px-2.5 py-0.5 font-mono text-xs">(member)</span>
                } else {
                <form method="post" action=(remove_url) class="inline-flex items-center gap-1 rounded-full border border-border py-0.5 pr-1 pl-2.5">
                    <input type="hidden" name=(name) value=(value)>
                    <input type="hidden" name="id" value=(id.to_string())>
                    <span class="font-mono text-xs">(member)</span>
                    <button
                        type="submit"
                        title="Remove"
                        aria-label=(format!("Remove {member} from {address}"))
                        class="rounded-full p-0.5 text-muted-foreground hover:bg-muted hover:text-destructive"
                    >
                        icon(data: iconify_icon!("lucide:x"), size: 12)
                    </button>
                </form>
                }
            }
        </div>
        if !read_only {
        <form method="post" action=(add_url) class="flex flex-col gap-2 sm:flex-row sm:items-center">
            <input type="hidden" name=(name) value=(value)>
            input(
                attrs: attributes! {
                    name="address"
                    type="email"
                    placeholder="ana@gmail.com"
                    required=""
                    maxlength=(MAX_ADDRESS.to_string())
                    aria-label=(format!("A member of {address}"))
                    aria-describedby=(&description_id)
                    class="font-mono sm:max-w-xs"
                    spellcheck="false"
                    autocomplete="off"
                    autocapitalize="off"
                }
            )
            button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Add member")
        </form>
        field_description(attrs: attributes! { id=(&description_id) }, (description))
        }
    })
}

/// The domain the current page is about, as a `(label, URL)` pair for the breadcrumb
/// after Email. Empty on the list of domains.
pub async fn trail(cx: &Cx) -> Result<Vec<(String, String)>> {
    if !raw_path_params(cx).any(|(param, _)| param == "domain_id") {
        return Ok(Vec::new());
    }
    let domain = domain_id::current_domain(cx, Access::View).await?;
    let url = href!(domain_id::page, DomainId(domain.id)).resolve(cx);
    Ok(vec![(domain.name, url)])
}

/// The domain form.
#[derive(Deserialize)]
struct DomainForm {
    name: String,
}

/// Adds a domain to the organization, and opens its page, with the records it needs.
#[route(POST)]
async fn add_domain(cx: &Cx, Form(form): Form<DomainForm>) -> Result<SeeOther> {
    let organization = require_access(cx, Area::Email, Access::Manage).await?;
    let domain = match EmailDomain::add(&db(cx), organization.id, &form.name).await? {
        Ok(domain) => domain,
        Err(problem) => return Err(bad_request(problem).into()),
    };
    Ok(see_other(href!(domain_id::page, DomainId(domain.id)).resolve(cx)))
}
