//! The Advanced tab's Email card: whether the app sends email, as which of its
//! organization's mailboxes, and to how many people an hour at most. See
//! [`app_email`](crate::features::app_email).

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        href, route,
    },
    view::{View, attributes, component, element_id, view},
};

use super::super::super::ProjectId;
use super::{ServiceId, ServiceTab, current_service, settings_card};
use crate::app::dashboard::mail_server::{Check, check_line};
use crate::app::dashboard::{allows, require_access};
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::field::{field, field_description, field_label};
use crate::components::input::input;
use crate::components::select::select;
use crate::components::switch::switch;
use crate::db::db;
use crate::features::app_email::{AppEmail, DEFAULT_PER_HOUR, MAX_PER_HOUR};
use crate::features::email::Mail;
use crate::features::environment::{EMAIL_FROM_VARIABLE, EMAIL_TOKEN_VARIABLE, EMAIL_URL_VARIABLE};
use crate::features::mail_server::MailServer;
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::records::{self, Dkim};
use crate::features::permission::{Access, Area};
use crate::features::project::Project;
use crate::features::service::Service;

/// How an app sends a message, for the card to show.
const EXAMPLE: &str = r#"curl -X POST "$OXPLOY_EMAIL_URL" \
  -H "Authorization: Bearer $OXPLOY_EMAIL_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"to": "ana@gmail.com", "subject": "Your booking", "text": "Confirmed.", "html": "<p>Confirmed.</p>"}'"#;

/// The card: off, or the mailbox the app sends as and its limit, with the variables it
/// gets and how it sends. Changing it asks to manage the project and to operate its
/// organization's email.
#[component]
pub async fn email_card(cx: &Cx, project: &Project, service: &Service) -> Result<impl View> {
    let sending = AppEmail::of(&db(cx), service.id).await?;
    let mail = Mail::of(&db(cx), project.organization_id).await?;
    let server_on = MailServer::get_in(&db(cx)).await?.is_some();
    let changes = allows(cx, Area::Projects, Access::Manage).await? && allows(cx, Area::Email, Access::Operate).await?;
    let mailboxes: Vec<(u64, String)> = mail
        .mailboxes
        .iter()
        .map(|(mailbox, _)| (mailbox.id, mailbox.address.clone()))
        .collect();
    let from = sending
        .as_ref()
        .and_then(|sending| mailboxes.iter().find(|(id, _)| *id == sending.mailbox_id))
        .map(|(_, address)| address.clone());
    let chosen = sending.as_ref().map(|sending| sending.mailbox_id);
    // An app sends nothing until its mailbox's domain publishes its DKIM key.
    let waiting = match &from {
        Some(from) => {
            let domain = from.rsplit_once('@').map_or("", |(_, domain)| domain);
            let key = DkimKey::of(&db(cx), domain).await?;
            match records::dkim_recent(&key).await {
                Dkim::Matches => None,
                Dkim::Unknown => Some(Check::Bad(format!(
                    "The DNS did not say whether {domain} publishes its DKIM key. Reload the page to look again."
                ))),
                Dkim::Missing | Dkim::Other => Some(Check::Bad(format!(
                    "{domain} does not publish its DKIM key yet, so the app gets 503 until it does: add the TXT record {} that the domain's page under Email shows.",
                    key.name()
                ))),
            }
        }
        None => None,
    };
    let per_hour = sending.as_ref().map_or(DEFAULT_PER_HOUR, |sending| sending.per_hour);
    let save_url = href!(save_email, ProjectId(project.id), ServiceId(service.id)).resolve(cx);
    let renew_url = href!(renew_email_token, ProjectId(project.id), ServiceId(service.id)).resolve(cx);
    let (on_id, mailbox_id, per_hour_id) = (element_id(cx), element_id(cx), element_id(cx));

    Ok(view! {
        settings_card(
            title: "Email",
            text: "Lets the app send email as one of this organization's mailboxes. oxploy signs each message with its domain's DKIM key and sends it, so it shows in the mailbox's Sent folder, and answers come back to its inbox. The app gets what it needs in its variables when it restarts or deploys.",
            if !server_on {
                <p class="rounded-lg bg-muted px-4 py-3 text-sm">"The mail server is off, so the app sends nothing until the super admin turns it on in Settings."</p>
            }
            if mailboxes.is_empty() {
                <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                    "This organization has no mailbox yet. Make one on the Email page, such as noreply@ or contact@, for the app to send as."
                </p>
            } else {
                <form method="post" action=(&save_url) class="flex flex-col gap-4">
                    <label class="flex cursor-pointer items-start gap-3">
                        switch(attrs: attributes! { id=(&on_id) name="on" value="on" checked=(sending.is_some().then_some("")) disabled=((!changes).then_some("")) class="mt-0.5" })
                        <span class="flex flex-col gap-0.5">
                            <span class="text-sm font-medium">"The app sends email"</span>
                            <span class="text-xs text-muted-foreground">"Turning it off takes its token away at once."</span>
                        </span>
                    </label>
                    <div class="grid gap-4 sm:grid-cols-[minmax(0,1fr)_12rem]">
                        field(
                            field_label(attrs: attributes! { for=(&mailbox_id) }, "Sends as")
                            select(
                                attrs: attributes! { id=(&mailbox_id) name="mailbox_id" class="font-mono" disabled=((!changes).then_some("")) },
                                #[key(*id)]
                                for (id, address) in &mailboxes {
                                    <option value=(id.to_string()) selected=((chosen == Some(*id)).then_some(""))>(address)</option>
                                }
                            )
                        )
                        field(
                            field_label(attrs: attributes! { for=(&per_hour_id) }, "People an hour, at most")
                            input(
                                attrs: attributes! {
                                    id=(&per_hour_id)
                                    name="per_hour"
                                    type="number"
                                    min="1"
                                    max=(MAX_PER_HOUR.to_string())
                                    value=(per_hour.to_string())
                                    disabled=((!changes).then_some(""))
                                }
                            )
                        )
                    </div>
                    field_description(
                        "Each recipient counts, To and Cc. An app that reaches the limit gets 429 with Retry-After until the hour since its earliest message passes, so that one sending in a loop does not get the server's email taken for spam."
                    )
                    if changes {
                        <div class="flex justify-end">
                            button(attrs: attributes! { type="submit" }, "Save")
                        </div>
                    }
                </form>
            }
            if let Some(waiting) = &waiting {
                check_line(check: waiting)
            }
            if let Some(from) = &from {
                <div class="flex flex-col gap-2 rounded-lg border border-border p-4 text-sm">
                    <p class="font-medium">"What the app gets"</p>
                    <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[12rem_minmax(0,1fr)]">
                        <dt class="font-mono">(EMAIL_URL_VARIABLE)</dt>
                        <dd class="text-muted-foreground">"Where it posts each message, on 127.0.0.1."</dd>
                        <dt class="font-mono">(EMAIL_TOKEN_VARIABLE)</dt>
                        <dd class="text-muted-foreground">"Its token, which it sends as Authorization: Bearer <token>. The Environment tab shows it."</dd>
                        <dt class="font-mono">(EMAIL_FROM_VARIABLE)</dt>
                        <dd class="font-mono text-muted-foreground">(from)</dd>
                    </dl>
                    <p class="pt-2 text-xs text-muted-foreground">
                        "Each message is a JSON body: to and cc take an address or a list of them, with subject, text, html or both, and, if it wants, reply_to and from_name, which is the mailbox's display name when left out. oxploy answers 202 once it is queued, listing under skipped the addresses on the suppression list, which did not exist when last written to, and 422 when every address is."
                    </p>
                    copy_text(text: EXAMPLE, block: true)
                    if changes {
                        <form method="post" action=(&renew_url) class="flex justify-end pt-1">
                            button(
                                variant: ButtonVariant::Outline,
                                size: ButtonSize::Sm,
                                attrs: attributes! { type="submit" title="The old one stops working at once, and the app gets the new one when it restarts or deploys" },
                                "New token"
                            )
                        </form>
                    }
                </div>
            }
        )
    })
}

/// The card's form.
#[derive(Deserialize)]
struct EmailForm {
    /// `on` while the app sends.
    #[serde(default)]
    on: String,
    #[serde(default)]
    mailbox_id: String,
    #[serde(default)]
    per_hour: String,
}

/// Lets the app send as one of its organization's mailboxes, with its limit, or stops
/// it.
#[route(POST "./email")]
async fn save_email(cx: &Cx, Form(form): Form<EmailForm>) -> Result<SeeOther> {
    require_access(cx, Area::Email, Access::Operate).await?;
    let (project, service) = current_service(cx, Access::Manage).await?;
    if form.on != "on" {
        AppEmail::turn_off(&db(cx), service.id).await?;
        return Ok(see_other(ServiceTab::Advanced.url(cx, &project, &service)));
    }
    let mailbox_id: u64 = form.mailbox_id.parse().map_err(|_| bad_request("Choose a mailbox"))?;
    let mail = Mail::of(&db(cx), project.organization_id).await?;
    let (mailbox, _) = mail
        .mailboxes
        .into_iter()
        .find(|(mailbox, _)| mailbox.id == mailbox_id)
        .ok_or_not_found()?;
    let per_hour: u64 = form
        .per_hour
        .trim()
        .parse()
        .map_err(|_| bad_request(format!("The limit is a number of people, from 1 to {MAX_PER_HOUR}")))?;
    if let Err(problem) = AppEmail::turn_on(&db(cx), &service, &mailbox, per_hour).await? {
        return Err(bad_request(problem).into());
    }
    Ok(see_other(ServiceTab::Advanced.url(cx, &project, &service)))
}

/// Gives the app a new token, which it gets when it restarts or deploys.
#[route(POST "./email/token")]
async fn renew_email_token(cx: &Cx) -> Result<SeeOther> {
    require_access(cx, Area::Email, Access::Operate).await?;
    let (project, service) = current_service(cx, Access::Manage).await?;
    let mut sending = AppEmail::of(&db(cx), service.id).await?.ok_or_not_found()?;
    sending.renew_token(&db(cx)).await?;
    Ok(see_other(ServiceTab::Advanced.url(cx, &project, &service)))
}
