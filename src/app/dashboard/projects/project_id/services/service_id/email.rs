//! An Email service's page: the domains whose email it receives and sends, with the DNS
//! records each needs, their mailboxes with their members, a test email, and what came
//! in and went out. It has nothing to build or run, so it has no tabs. See
//! [`email`](crate::features::email).

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, not_found, see_other},
        href, route,
    },
    runtime::{Event, Signal, connected, shard, signal},
    view::{View, attributes, component, element_id, view},
};

use super::super::super::ProjectId;
use super::{ServiceId, ServiceTab, current_service, settings_card};
use crate::app::dashboard::require_organization;
use crate::app::dashboard::mail_server::{
    Check, check_line, dkim_check, dmarc_check, received_list, sending_records, sent_list, spf_check,
};
use crate::app::dashboard::settings;
use crate::components::alert_dialog::alert_dialog;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::dialog::{dialog_content, dialog_description, dialog_footer, dialog_header, dialog_title};
use crate::components::field::{field, field_description, field_label};
use crate::components::input::input;
use crate::components::select::select;
use crate::db::db;
use crate::features::caddy::Caddy;
use crate::features::email::{self, EmailDomain, MAX_ADDRESS, MAX_LOCAL_PART, Mail, Mailbox, MailboxMember};
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::receiver::Receiver;
use crate::features::mail_server::sender::Sender;
use crate::features::mail_server::{self, MailServer, Mx, records};
use crate::features::project::Project;
use crate::features::service::Service;

/// The service's domains, mailboxes and messages.
#[component]
pub async fn email_page(cx: &Cx, project: &Project, service: &Service) -> Result<impl View> {
    let mail = Mail::of(&db(cx), service.id).await?;
    let server = MailServer::get_in(&db(cx)).await?;
    let (messages, error) = match Receiver::get(cx).received_for(mail.domain_names()).await {
        Ok(messages) => (messages, String::new()),
        Err(error) => (Vec::new(), error),
    };
    let (sent, sent_error) = match Sender::get(cx).sent_from(mail.domain_names()).await {
        Ok(sent) => (sent, String::new()),
        Err(error) => (Vec::new(), error),
    };
    let (project_id, service_id) = (project.id, service.id);
    let add_domain_url = href!(add_domain, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let remove_domain_url = href!(remove_domain, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let add_mailbox_url = href!(add_mailbox, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let remove_mailbox_url = href!(remove_mailbox, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let add_member_url = href!(add_member, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let remove_member_url = href!(remove_member, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let catch_all_url = href!(set_catch_all, ProjectId(project_id), ServiceId(service_id)).resolve(cx);
    let settings_url = href!(settings::page).resolve(cx);
    let host = server.map(|server| server.host);
    // Keyed by domain and by mailbox, so each one gets a dialog of its own.
    let removing_domains: Vec<Signal<bool>> = mail
        .domains
        .iter()
        .map(|domain| signal(&cx.keyed(("domain", domain.id)), || false))
        .collect();
    let removing_mailboxes: Vec<Signal<bool>> = mail
        .mailboxes
        .iter()
        .map(|(mailbox, _)| signal(&cx.keyed(("mailbox", mailbox.id)), || false))
        .collect();
    // The title and text of each domain's dialog, and the title of each mailbox's.
    let domain_dialogs: Vec<(String, String)> = mail
        .domains
        .iter()
        .map(|domain| {
            let mailboxes = mail
                .mailboxes
                .iter()
                .filter(|(mailbox, _)| mailbox.domain_id == domain.id)
                .count();
            let rest = "email to it is refused from then on. What it received stays, and its MX record stays as it is.";
            let text = match mailboxes {
                0 => format!("From then on, {rest}"),
                1 => format!("Its mailbox goes with it, and {rest}"),
                count => format!("Its {count} mailboxes go with it, and {rest}"),
            };
            (format!("Remove {}", domain.name), text)
        })
        .collect();
    let address_of = |id: u64| {
        mail.mailboxes
            .iter()
            .find(|(mailbox, _)| mailbox.id == id)
            .map(|(mailbox, _)| mailbox.address.as_str())
    };
    let mailbox_dialogs: Vec<(String, String)> = mail
        .mailboxes
        .iter()
        .map(|(mailbox, _)| {
            // Where email to it goes once it is gone: to its domain's catch-all, unless it is that.
            let caught = mail
                .domains
                .iter()
                .find(|domain| domain.id == mailbox.domain_id)
                .and_then(|domain| domain.catch_all_mailbox_id)
                .filter(|id| *id != mailbox.id)
                .and_then(address_of);
            let mut text = match caught {
                Some(catch_all) => format!(
                    "Email to it goes to {catch_all}, its domain's catch-all, from then on, and its members are forgotten."
                ),
                None => "Email to it is refused from then on, and its members are forgotten.".to_owned(),
            };
            let catching: Vec<&str> = mail
                .domains
                .iter()
                .filter(|domain| domain.catch_all_mailbox_id == Some(mailbox.id))
                .map(|domain| domain.name.as_str())
                .collect();
            match catching.as_slice() {
                [] => {}
                [domain] => text.push_str(&format!(
                    " It is the catch-all of {domain}, which then refuses email to addresses without a mailbox."
                )),
                domains => text.push_str(&format!(
                    " It is the catch-all of {}, which then refuse email to addresses without a mailbox.",
                    domains.join(" and ")
                )),
            }
            text.push_str(" What it received stays.");
            (format!("Remove {}", mailbox.address), text)
        })
        .collect();
    let mailbox_choices: Vec<(u64, String)> = mail
        .mailboxes
        .iter()
        .map(|(mailbox, _)| (mailbox.id, mailbox.address.clone()))
        .collect();
    let (domain_id, local_id) = (element_id(cx), element_id(cx));

    Ok(view! {
        <div class="flex flex-col gap-6">
            settings_card(
                title: "Domains",
                text: "The domains whose email this service receives and sends. Each one's MX record points to the mail server, which takes email only for the mailboxes below and for postmaster, or for any address once the domain has a catch-all. Its TXT records let it send.",
                if host.is_none() {
                    <p class="flex items-start gap-2 rounded-lg bg-muted px-4 py-3 text-sm">
                        icon(data: iconify_icon!("lucide:triangle-alert"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-amber-700 dark:text-amber-400" })
                        <span>
                            "The mail server is off. Turn it on in "
                            <a href=(&settings_url) class="font-medium underline underline-offset-2">"Settings"</a>
                            ", with the hostname other mail servers know this server by, for the MX records to point to."
                        </span>
                    </p>
                }
                <form method="post" action=(&add_domain_url) class="flex flex-col gap-3 sm:flex-row sm:items-end">
                    field(
                        attrs: attributes! { class="flex-1" },
                        field_label(attrs: attributes! { for=(&domain_id) }, "Domain")
                        input(
                            attrs: attributes! {
                                id=(&domain_id)
                                name="name"
                                placeholder="example.com"
                                required=""
                                class="font-mono"
                                spellcheck="false"
                                autocomplete="off"
                                autocapitalize="off"
                            }
                        )
                    )
                    button(attrs: attributes! { type="submit" }, icon(data: iconify_icon!("lucide:plus")) "Add domain")
                </form>
                if mail.domains.is_empty() {
                    <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                        "No domain yet. To try it, add a subdomain, such as test.example.com, whose MX record you can point here without moving the domain's own email."
                    </p>
                } else {
                    <ul class="divide-y divide-border rounded-lg border border-border">
                        #[key(domain.id)]
                        for (index, domain) in mail.domains.iter().enumerate() {
                            domain_row(
                                project_id: project.id,
                                service_id: service.id,
                                domain: domain,
                                host: host.as_deref(),
                                mailboxes: &mailbox_choices,
                                catch_all_url: &catch_all_url,
                                removing: &removing_domains[index]
                            )
                        }
                    </ul>
                }
            )
            settings_card(
                title: "Mailboxes",
                text: "The addresses that receive email. Their members will get a copy of what each receives at their own address, such as a Gmail one, and reply from there, once oxploy forwards email. Until then, read it below.",
                if mail.domains.is_empty() {
                    <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                        "Add a domain first, for the mailboxes to be at."
                    </p>
                } else {
                    <form method="post" action=(&add_mailbox_url) class="flex flex-col gap-3 sm:flex-row sm:items-end">
                        field(
                            attrs: attributes! { class="flex-1" },
                            field_label(attrs: attributes! { for=(&local_id) }, "Address")
                            // The domain wraps under the name, rather than being cut, when they do not fit.
                            <div class="flex flex-wrap items-center gap-2">
                                input(
                                    attrs: attributes! {
                                        id=(&local_id)
                                        name="local_part"
                                        placeholder="sales"
                                        required=""
                                        maxlength=(MAX_LOCAL_PART.to_string())
                                        class="min-w-40 flex-1 font-mono"
                                        spellcheck="false"
                                        autocomplete="off"
                                        autocapitalize="off"
                                    }
                                )
                                <span class="text-muted-foreground">"@"</span>
                                if let [domain] = mail.domains.as_slice() {
                                    <input type="hidden" name="domain_id" value=(domain.id.to_string())>
                                    <span class="font-mono text-sm break-all">(&domain.name)</span>
                                } else {
                                    select(
                                        attrs: attributes! { name="domain_id" aria-label="Domain" },
                                        #[key(domain.id)]
                                        for domain in &mail.domains {
                                            <option value=(domain.id.to_string())>(&domain.name)</option>
                                        }
                                    )
                                }
                            </div>
                        )
                        button(attrs: attributes! { type="submit" }, icon(data: iconify_icon!("lucide:plus")) "Add mailbox")
                    </form>
                    if mail.mailboxes.is_empty() {
                        <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                            "No mailbox yet. Email to any address but postmaster is refused until there is one."
                        </p>
                    } else {
                        <ul class="divide-y divide-border rounded-lg border border-border">
                            #[key(mailbox.id)]
                            for (index, (mailbox, members)) in mail.mailboxes.iter().enumerate() {
                                mailbox_row(
                                    mailbox: mailbox,
                                    members: members,
                                    add_member_url: &add_member_url,
                                    remove_member_url: &remove_member_url,
                                    removing: &removing_mailboxes[index]
                                )
                            }
                        </ul>
                    }
                }
            )
            settings_card(
                title: "Send a test email",
                text: "From one of the mailboxes, signed with the DKIM key of its domain. It goes out once the domain's DKIM record holds the key.",
                test_email_form(project_id: project.id, service_id: service.id)
            )
            settings_card(
                title: "Received",
                text: "What came in for this service's domains, the newest first, with whether each sender passed SPF, DKIM and DMARC.",
                received_list(
                    messages: &messages,
                    error: &error,
                    empty: "Nothing yet. Reload the page after sending an email to one of the mailboxes."
                )
            )
            settings_card(
                title: "Sent",
                text: "What this service's mailboxes sent, the newest first, with what each receiving server said. Reload the page to follow one. When a server says to try later, or cannot be reached, oxploy tries again for up to 5 days.",
                sent_list(messages: &sent, error: &sent_error, empty: "Nothing yet. Send a test email above.")
            )
        </div>
        #[key(domain.id)]
        for (index, domain) in mail.domains.iter().enumerate() {
            remove_dialog(
                open: &removing_domains[index],
                title: &domain_dialogs[index].0,
                text: &domain_dialogs[index].1,
                action: &remove_domain_url,
                id: domain.id,
                submit: "Remove domain"
            )
        }
        #[key(mailbox.id)]
        for (index, (mailbox, _)) in mail.mailboxes.iter().enumerate() {
            remove_dialog(
                open: &removing_mailboxes[index],
                title: &mailbox_dialogs[index].0,
                text: &mailbox_dialogs[index].1,
                action: &remove_mailbox_url,
                id: mailbox.id,
                submit: "Remove mailbox"
            )
        }
    })
}

/// One domain: the MX record it needs and where it points now, the TXT records it needs
/// to send, its catch-all among the service's `mailboxes`, and its button.
#[component]
async fn domain_row(
    cx: &Cx,
    project_id: u64,
    service_id: u64,
    domain: &EmailDomain,
    host: Option<&str>,
    mailboxes: &[(u64, String)],
    catch_all_url: &str,
    removing: &Signal<bool>,
) -> Result<impl View> {
    let removing = removing.clone();
    let catch_all_id = element_id(cx);

    Ok(view! {
        <li class="flex flex-col gap-2 p-4">
            <div class="flex items-center justify-between gap-2">
                <span class="truncate font-mono text-sm font-medium">(&domain.name)</span>
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Icon,
                    attrs: attributes! {
                        type="button"
                        class="hover:text-destructive"
                        title="Remove"
                        aria-label=(format!("Remove {}", domain.name))
                        @click=$(|_e: Event| removing.set(true))
                    },
                    icon(data: iconify_icon!("lucide:trash-2"))
                )
            </div>
            if let Some(host) = host {
                <div class="flex flex-wrap items-center gap-2">
                    <span class="rounded bg-muted px-1.5 py-0.5 font-mono text-xs font-medium">"MX"</span>
                    copy_text(text: &domain.name)
                    icon(data: iconify_icon!("lucide:arrow-right"), size: 14, attrs: attributes! { class="shrink-0 text-muted-foreground" })
                    copy_text(text: host)
                    <span class="text-xs text-muted-foreground">"priority 10"</span>
                </div>
                mx_status(project_id: project_id, service_id: service_id, domain: domain.name.clone())
                sending_status(project_id: project_id, service_id: service_id, domain: domain.name.clone())
            }
            if !mailboxes.is_empty() {
                <form method="post" action=(catch_all_url) class="flex flex-col gap-2 pt-1 sm:flex-row sm:items-center">
                    <input type="hidden" name="id" value=(domain.id.to_string())>
                    <label for=(&catch_all_id) class="shrink-0 text-xs font-medium text-muted-foreground">"Catch-all"</label>
                    select(
                        attrs: attributes! { id=(&catch_all_id) name="mailbox_id" class="font-mono sm:max-w-xs" },
                        <option value="" selected=(domain.catch_all_mailbox_id.is_none().then_some(""))>"Off: other addresses are refused"</option>
                        #[key(*id)]
                        for (id, address) in mailboxes {
                            <option value=(id.to_string()) selected=((domain.catch_all_mailbox_id == Some(*id)).then_some(""))>(address)</option>
                        }
                    )
                    button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Save")
                </form>
                <p class="text-xs text-muted-foreground">
                    "Email to an address of the domain that no mailbox has goes to the one picked, instead of being refused. It takes in the spam sent to made-up addresses too."
                </p>
            }
        </li>
    })
}

/// Where the MX records of `domain` point, looked up once the page is connected, since a
/// lookup can take seconds. A shard answers requests of its own, so it checks access
/// itself, and looks up only the service's own domains.
#[shard]
async fn mx_status(cx: &Cx, project_id: u64, service_id: u64, domain: String) -> Result<impl View> {
    let organization = require_organization(cx).await?;
    let project = Project::find_in(cx, organization.id, project_id)
        .await?
        .ok_or_not_found()?;
    let service = Service::find_in(cx, project.id, service_id)
        .await?
        .ok_or_not_found()?;
    let mail = Mail::of(&db(cx), service.id).await?;
    if !mail.domains.iter().any(|known| known.name == domain) {
        return Err(not_found().into());
    }
    let host = MailServer::get_in(&db(cx)).await?.map(|server| server.host);
    let check = match (host, connected(cx)) {
        (Some(host), true) => mx_check(&mail_server::mx(&domain, &host).await),
        _ => Check::Checking,
    };

    Ok(view! { check_line(check: &check) })
}

/// The TXT records `domain` needs to send, with what its DNS holds, looked up once the
/// page is connected. A shard answers requests of its own, so it checks access itself,
/// and looks up only the service's own domains.
#[shard]
async fn sending_status(cx: &Cx, project_id: u64, service_id: u64, domain: String) -> Result<impl View> {
    let organization = require_organization(cx).await?;
    let project = Project::find_in(cx, organization.id, project_id)
        .await?
        .ok_or_not_found()?;
    let service = Service::find_in(cx, project.id, service_id)
        .await?
        .ok_or_not_found()?;
    let mail = Mail::of(&db(cx), service.id).await?;
    if !mail.domains.iter().any(|known| known.name == domain) {
        return Err(not_found().into());
    }
    let host = MailServer::get_in(&db(cx)).await?.map(|server| server.host);
    let key = DkimKey::of(&db(cx), &domain).await?;
    let address = mail_server::address(&Caddy::get(cx).ports().public_ips);
    let (spf, dkim, dmarc) = match &host {
        Some(host) if connected(cx) => {
            let spf = async {
                match address {
                    Some(address) => Some(records::spf(&domain, address, host).await),
                    None => None,
                }
            };
            let (spf, dkim, dmarc) = tokio::join!(spf, records::dkim(&key), records::dmarc(&domain));
            let spf = match spf {
                Some(spf) => spf_check(Some(&spf), host),
                None => Check::Bad("This machine has no public IPv4 address to check it with.".to_owned()),
            };
            (spf, dkim_check(Some(&dkim)), dmarc_check(Some(&dmarc)))
        }
        _ => (Check::Checking, Check::Checking, Check::Checking),
    };

    Ok(view! {
        if let Some(host) = &host {
            <div class="mt-1 flex flex-col divide-y divide-border rounded-lg border border-border">
                sending_records(domain: &domain, host: host, key: &key, spf: &spf, dkim: &dkim, dmarc: &dmarc)
            </div>
        }
    })
}

/// The form that sends a test email from one of the service's mailboxes. A mailbox may
/// send once its domain's DKIM record holds the domain's key, looked up once the page is
/// connected: until then, it shows but cannot be picked. A shard answers requests of its
/// own, so it checks access itself.
#[shard]
async fn test_email_form(cx: &Cx, project_id: u64, service_id: u64) -> Result<impl View> {
    let organization = require_organization(cx).await?;
    let project = Project::find_in(cx, organization.id, project_id)
        .await?
        .ok_or_not_found()?;
    let service = Service::find_in(cx, project.id, service_id)
        .await?
        .ok_or_not_found()?;
    let mail = Mail::of(&db(cx), service.id).await?;
    let checking = !connected(cx);
    // The domains whose DKIM record holds their key, and whether the DNS failed to say.
    let mut ready = Vec::new();
    let mut unknown = false;
    if !checking {
        for domain in &mail.domains {
            match records::dkim(&DkimKey::of(&db(cx), &domain.name).await?).await {
                records::Dkim::Matches => ready.push(domain.id),
                records::Dkim::Unknown => unknown = true,
                records::Dkim::Missing | records::Dkim::Other => {}
            }
        }
    }
    let choices: Vec<(u64, String, bool)> = mail
        .mailboxes
        .iter()
        .map(|(mailbox, _)| {
            let can = ready.contains(&mailbox.domain_id);
            let label = if can || checking {
                mailbox.address.clone()
            } else {
                format!("{}: no DKIM record yet", mailbox.address)
            };
            (mailbox.id, label, can)
        })
        .collect();
    let first_ready = choices.iter().find(|(_, _, can)| *can).map(|(id, _, _)| *id);
    // Why the button waits, if it does.
    let waiting = if checking {
        Some(Check::Checking)
    } else if first_ready.is_some() {
        None
    } else if unknown {
        Some(Check::Bad("The DNS did not say what the DKIM records hold. Reload the page to look again.".to_owned()))
    } else {
        Some(Check::Bad(
            "A mailbox sends once its domain's DKIM record above holds its key. Publish it, then reload the page.".to_owned(),
        ))
    };
    let action = href!(send_test_email, ProjectId(project.id), ServiceId(service.id)).resolve(cx);
    let (from_id, to_id) = (element_id(cx), element_id(cx));

    Ok(view! {
        if mail.mailboxes.is_empty() {
            <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                "Add a mailbox first, for it to come from."
            </p>
        } else {
            <form method="post" action=(&action) class="flex flex-col gap-3 sm:flex-row sm:items-end">
                field(
                    field_label(attrs: attributes! { for=(&from_id) }, "From")
                    select(
                        attrs: attributes! { id=(&from_id) name="mailbox_id" class="font-mono" },
                        #[key(*id)]
                        for (id, label, can) in &choices {
                            <option
                                value=(id.to_string())
                                disabled=((!can && !checking).then_some(""))
                                selected=((first_ready == Some(*id)).then_some(""))
                            >
                                (label)
                            </option>
                        }
                    )
                )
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
            field_description(
                "Send it to a Gmail address, then open it there with Show original to see whether SPF, DKIM and DMARC passed. It shows under Sent below."
            )
        }
    })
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

/// One mailbox: its address, its members with a button each, the form that adds one,
/// and its button.
#[component]
async fn mailbox_row(
    mailbox: &Mailbox,
    members: &[MailboxMember],
    add_member_url: &str,
    remove_member_url: &str,
    removing: &Signal<bool>,
) -> Result<impl View> {
    let removing = removing.clone();
    let mailbox_id = mailbox.id.to_string();
    let members: Vec<(u64, String)> = members.iter().map(|member| (member.id, member.address.clone())).collect();

    Ok(view! {
        <li class="flex flex-col gap-3 p-4">
            <div class="flex items-center justify-between gap-2">
                copy_text(text: &mailbox.address)
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Icon,
                    attrs: attributes! {
                        type="button"
                        class="hover:text-destructive"
                        title="Remove"
                        aria-label=(format!("Remove {}", mailbox.address))
                        @click=$(|_e: Event| removing.set(true))
                    },
                    icon(data: iconify_icon!("lucide:trash-2"))
                )
            </div>
            mailbox_members(
                address: &mailbox.address,
                name: "mailbox_id",
                value: &mailbox_id,
                members: &members,
                add_url: add_member_url,
                remove_url: remove_member_url,
                description: "An address elsewhere, such as a Gmail one, of someone who reads and answers this mailbox."
            )
        </li>
    })
}

/// The members of the mailbox at `address`, each with a button that removes it, and the
/// form that adds one. Both forms send `value` as `name`, which names the mailbox, with
/// the member's `id` or its `address`.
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
        </div>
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
    })
}

/// A dialog that confirms removing a domain or a mailbox, which sends `id` to `action`.
#[component]
async fn remove_dialog(
    cx: &Cx,
    open: &Signal<bool>,
    title: &str,
    text: &str,
    action: &str,
    id: u64,
    submit: &str,
) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, (title))
                    dialog_description((text))
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(action)>
                        <input type="hidden" name="id" value=(id.to_string())>
                        button(variant: ButtonVariant::Destructive, attrs: attributes! { type="submit" }, (submit))
                    </form>
                )
            )
        )
    })
}

/// The Email service in the URL, or a not found error unless it is one.
async fn current_email_service(cx: &Cx) -> Result<(Project, Service)> {
    let (project, service) = current_service(cx).await?;
    if !service.is_email() {
        return Err(not_found().into());
    }
    Ok((project, service))
}

/// The service's page, where every form here goes back to.
fn back(cx: &Cx, project: &Project, service: &Service) -> SeeOther {
    see_other(ServiceTab::General.url(cx, project, service))
}

/// The domain form.
#[derive(Deserialize)]
struct DomainForm {
    name: String,
}

/// Adds a domain to the service.
#[route(POST "./add-email-domain")]
async fn add_domain(cx: &Cx, Form(form): Form<DomainForm>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    if let Err(problem) = EmailDomain::add(&db(cx), service.id, &form.name).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &project, &service))
}

/// A form that names a domain or a mailbox.
#[derive(Deserialize)]
struct Chosen {
    id: u64,
}

/// Removes one of the service's domains, with its mailboxes.
#[route(POST "./remove-email-domain")]
async fn remove_domain(cx: &Cx, Form(form): Form<Chosen>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let domain = EmailDomain::find_of(&db(cx), service.id, form.id).await?.ok_or_not_found()?;
    domain.remove(&db(cx)).await?;
    Ok(back(cx, &project, &service))
}

/// The catch-all form: a domain, and a mailbox, or nothing to turn it off.
#[derive(Deserialize)]
struct CatchAllForm {
    id: u64,
    mailbox_id: String,
}

/// Sends the email to a domain's addresses that no mailbox has to one of the service's
/// mailboxes, or refuses it again.
#[route(POST "./set-catch-all")]
async fn set_catch_all(cx: &Cx, Form(form): Form<CatchAllForm>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let domain = EmailDomain::find_of(&db(cx), service.id, form.id).await?.ok_or_not_found()?;
    let mailbox = match form.mailbox_id.trim() {
        "" => None,
        id => {
            let id = id.parse().map_err(|_| bad_request("Choose one of this service's mailboxes"))?;
            Some(Mailbox::find_of(&db(cx), service.id, id).await?.ok_or_not_found()?)
        }
    };
    if let Err(problem) = domain.set_catch_all(&db(cx), mailbox.as_ref()).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &project, &service))
}

/// The mailbox form.
#[derive(Deserialize)]
struct MailboxForm {
    domain_id: u64,
    local_part: String,
}

/// Makes a mailbox at one of the service's domains.
#[route(POST "./add-mailbox")]
async fn add_mailbox(cx: &Cx, Form(form): Form<MailboxForm>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    if let Err(problem) = Mailbox::add(&db(cx), service.id, form.domain_id, &form.local_part).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &project, &service))
}

/// Removes one of the service's mailboxes, with its members.
#[route(POST "./remove-mailbox")]
async fn remove_mailbox(cx: &Cx, Form(form): Form<Chosen>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let mailbox = Mailbox::find_of(&db(cx), service.id, form.id).await?.ok_or_not_found()?;
    mailbox.remove(&db(cx)).await?;
    Ok(back(cx, &project, &service))
}

/// The test email form: the mailbox it comes from, and who it goes to.
#[derive(Deserialize)]
struct TestEmailForm {
    mailbox_id: u64,
    to: String,
}

/// Sends a test email from one of the service's mailboxes.
#[route(POST "./send-test-email")]
async fn send_test_email(cx: &Cx, Form(form): Form<TestEmailForm>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let mailbox = Mailbox::find_of(&db(cx), service.id, form.mailbox_id).await?.ok_or_not_found()?;
    if let Err(problem) = email::send_test(&db(cx), Sender::get(cx), &mailbox.address, &form.to).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &project, &service))
}

/// The member form.
#[derive(Deserialize)]
struct MemberForm {
    mailbox_id: u64,
    address: String,
}

/// Adds a member to one of the service's mailboxes.
#[route(POST "./add-member")]
async fn add_member(cx: &Cx, Form(form): Form<MemberForm>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let mailbox = Mailbox::find_of(&db(cx), service.id, form.mailbox_id).await?.ok_or_not_found()?;
    if let Err(problem) = MailboxMember::add(&db(cx), &mailbox, &form.address).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &project, &service))
}

/// A form that names a member of a mailbox.
#[derive(Deserialize)]
struct ChosenMember {
    mailbox_id: u64,
    id: u64,
}

/// Removes a member of one of the service's mailboxes.
#[route(POST "./remove-member")]
async fn remove_member(cx: &Cx, Form(form): Form<ChosenMember>) -> Result<SeeOther> {
    let (project, service) = current_email_service(cx).await?;
    let mailbox = Mailbox::find_of(&db(cx), service.id, form.mailbox_id).await?.ok_or_not_found()?;
    let member = MailboxMember::find_of(&db(cx), &mailbox, form.id).await?.ok_or_not_found()?;
    member.remove(&db(cx)).await?;
    Ok(back(cx, &project, &service))
}
