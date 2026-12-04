//! The Users page, which only the super admin sees: the people who can sign in to the
//! panel.
//!
//! The super admin adds someone with a temporary password, which the page shows once to
//! hand over, and gives a new one to someone who forgot theirs or let it expire. They
//! choose their own password when they sign in. A member reaches what their permissions
//! give them in each organization, also set here: see
//! [`permission`](crate::features::permission).
//!
//! While the mail server is on, someone added can get an address at one of its domains,
//! such as `ana.silva@example.com`, and oxploy makes its mailbox too, which they read in
//! the panel, their inbox, unless it is turned off for them here.

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, see_other},
        href, page, query_params, route,
    },
    runtime::{Event, Signal, signal},
    view::{View, attributes, component, element_id, view},
};

use super::projects::created_at;
use super::{once, panel_url, require_server_owner};
use crate::components::alert_dialog::alert_dialog;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::dialog::{
    dialog, dialog_content, dialog_description, dialog_footer, dialog_header, dialog_title,
};
use crate::components::field::{field, field_description, field_error, field_label};
use crate::components::input::input;
use crate::components::select::select;
use crate::components::switch::switch;
use crate::db::db;
use crate::features::email::{EmailDomain, MAX_LOCAL_PART, Mailbox, address_at};
use crate::features::inbox::{self, MailboxAccess};
use crate::features::mail_server::MailServer;
use crate::features::organization::Organization;
use crate::features::permission::{Access, Area, Grants, Membership};
use crate::features::project::now;
use std::collections::HashMap;
use crate::features::user::{AddError, NewMember, Role, TEMPORARY_PASSWORD_DAYS, User};

/// What a form left for the page to show once, after it sent the browser back.
enum Shown {
    /// A temporary password, of a user just added or given a new one.
    Password(TemporaryPassword),
    /// The user the add form turned down, to fix in the dialog.
    Refused(Refused),
}

/// A temporary password to hand over, which oxploy keeps only the hash of.
struct TemporaryPassword {
    name: String,
    email: String,
    password: String,
    /// Whether the user was just added, rather than given a new password.
    added: bool,
    /// The mailbox at their address, when they were added at a domain of this server.
    mailbox: Option<String>,
    /// Whether they read it in the panel.
    reads_inbox: bool,
}

/// The details of a user the add form turned down, and why.
struct Refused {
    first_name: String,
    last_name: String,
    email: String,
    local_part: String,
    /// The domain picked, or empty for another address.
    domain_id: String,
    /// Whether they were to read their inbox in the panel.
    inbox: bool,
    problem: AddError,
}

/// The page's address, with what a form left in `shown`.
#[query_params]
struct PageQuery {
    shown: Option<String>,
}

/// The Users page, with the temporary password a form just made or the user it turned
/// down.
#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let signed_in = require_server_owner(cx).await?;
    let shown = query_params::<PageQuery>(cx)
        .ok()
        .and_then(|query| query.shown.clone())
        .and_then(|id| once::take::<Shown>(signed_in.user.id, &id));

    Ok(view! { users_view(shown: shown.as_ref()) })
}

#[component]
async fn users_view(cx: &Cx, shown: Option<&Shown>) -> Result<impl View> {
    let signed_in = require_server_owner(cx).await?;
    let (password, refused) = match shown {
        Some(Shown::Password(password)) => (Some(password), None),
        Some(Shown::Refused(refused)) => (None, Some(refused)),
        None => (None, None),
    };
    let users = User::list(cx).await?;
    // The domains someone added can get an address at, while the mail server is on.
    let domains: Vec<(u64, String)> = if MailServer::get_in(&db(cx)).await?.is_some() {
        EmailDomain::all_in(&db(cx))
            .await?
            .into_iter()
            .map(|domain| (domain.id, domain.name))
            .collect()
    } else {
        Vec::new()
    };
    // Whose email is a mailbox here, for the switch that lets them read it.
    let mut has_mailbox = Vec::new();
    for user in &users {
        let found = Mailbox::filter_by_address(&user.email)
            .first()
            .exec(&mut db(cx))
            .await?;
        has_mailbox.push(found.is_some());
    }
    // Who reads an inbox at all, theirs or one they were given.
    let mut reads_inbox = Vec::new();
    for user in &users {
        reads_inbox.push(!inbox::inboxes_of(&db(cx), user).await?.is_empty());
    }
    // What each member may do in each organization, every organization listed.
    let organizations = Organization::every(&db(cx)).await?;
    let mut permissions = Vec::new();
    for user in &users {
        let memberships = Membership::of_user(&db(cx), user.id).await?;
        let of_user: Vec<(u64, String, Grants)> = organizations
            .iter()
            .map(|organization| {
                let grants = memberships
                    .iter()
                    .find(|membership| membership.organization_id == organization.id)
                    .map_or(Grants::NONE, Membership::grants);
                (organization.id, organization.name.clone(), grants)
            })
            .collect();
        permissions.push(of_user);
    }
    let editing_permissions: Vec<_> = users
        .iter()
        .map(|user| signal(&cx.keyed(("permissions", user.id)), || false))
        .collect();
    // Every domain with its mailboxes, and each user's grants to them.
    let mut mail = Vec::new();
    for domain in EmailDomain::all_in(&db(cx)).await? {
        let organization = organizations
            .iter()
            .find(|organization| organization.id == domain.organization_id)
            .map(|organization| organization.name.clone())
            .unwrap_or_default();
        let mut mailboxes: Vec<(u64, String)> = Mailbox::filter_by_domain_id(domain.id)
            .exec(&mut db(cx))
            .await?
            .into_iter()
            .map(|mailbox| (mailbox.id, mailbox.address))
            .collect();
        mailboxes.sort_by(|a, b| a.1.cmp(&b.1));
        mail.push(MailDomain {
            id: domain.id,
            name: domain.name,
            organization,
            mailboxes,
        });
    }
    let mut mail_grants = Vec::new();
    for user in &users {
        let grants: Vec<MailGrant> = inbox::grants_of(&db(cx), user.id)
            .await?
            .into_iter()
            .map(|grant| (grant.domain_id, grant.mailbox_id, grant.access))
            .collect();
        mail_grants.push(grants);
    }
    // A user turned down opens the dialog again, to be fixed.
    let adding = signal(cx, || refused.is_some());
    let open_adding = adding.clone();
    let resetting: Vec<_> = users
        .iter()
        .map(|user| signal(&cx.keyed(user.id), || false))
        .collect();
    let deleting: Vec<_> = users
        .iter()
        .map(|user| signal(&cx.keyed(user.id), || false))
        .collect();

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-wrap items-end justify-between gap-3">
                <div class="flex min-w-64 flex-1 flex-col gap-1">
                    <h1 class="text-2xl font-semibold tracking-tight">"Users"</h1>
                    <p class="text-sm text-muted-foreground">
                        "The people who can sign in to this server. Someone you add gets a temporary password to choose their own with, and reaches what you give them with Permissions, besides their inbox."
                    </p>
                </div>
                button(
                    attrs: attributes! { type="button" @click=$(|_e: Event| open_adding.set(true)) },
                    icon(data: iconify_icon!("lucide:user-plus"))
                    "New user"
                )
            </div>
            <section class="flex flex-col rounded-xl border border-border bg-card">
                if let Some(password) = password {
                    temporary_password(password: password)
                }
                <ul class="divide-y divide-border">
                    #[key(user.id)]
                    for (index, user) in users.iter().enumerate() {
                        user_row(
                            user: user,
                            you: user.id == signed_in.user.id,
                            reads_inbox: reads_inbox[index],
                            permissions: &permissions[index],
                            editing_permissions: &editing_permissions[index],
                            resetting: &resetting[index],
                            deleting: &deleting[index]
                        )
                    }
                </ul>
            </section>
        </div>
        add_dialog(open: &adding, refused: refused, domains: &domains)
        #[key(user.id)]
        for (index, user) in users.iter().enumerate() {
            permissions_dialog(
                open: &editing_permissions[index],
                user: user,
                has_mailbox: has_mailbox[index],
                organizations: &permissions[index],
                mail: &mail,
                mail_grants: &mail_grants[index]
            )
            if user.role != Role::SuperAdmin {
                reset_dialog(open: &resetting[index], user: user)
                delete_dialog(open: &deleting[index], user: user)
            }
        }
    })
}

/// The add form, as the browser submits it: an address, or the part before the `@` of
/// one at the domain of `domain_id`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct AddForm {
    first_name: String,
    last_name: String,
    email: String,
    local_part: String,
    domain_id: String,
    /// `on` when they read their inbox in the panel.
    inbox: String,
}

/// Adds a user with a temporary password, and sends the browser on to the page, which
/// shows it once. Someone added at a domain of this server gets its mailbox too. Details
/// it turns down go back to the dialog with why.
#[route(POST "./add")]
async fn add(cx: &Cx, Form(form): Form<AddForm>) -> Result<SeeOther> {
    let signed_in = require_server_owner(cx).await?;
    let domain = match form.domain_id.trim() {
        "" => None,
        id => {
            let id = id.parse().ok().ok_or_not_found()?;
            Some(EmailDomain::find(&db(cx), id).await?.ok_or_not_found()?)
        }
    };
    // Only someone added at a domain is asked: anyone else reads it, should they get one.
    let inbox = domain.is_none() || form.inbox == "on";
    let address = match &domain {
        Some(domain) => address_at(&form.local_part, &domain.name).ok_or(AddError::LocalPart),
        None => Ok(form.email.clone()),
    };
    let added = match address {
        Ok(email) => {
            let new = NewMember {
                first_name: &form.first_name,
                last_name: &form.last_name,
                email: &email,
                inbox,
            };
            User::add(cx, &new).await?
        }
        Err(problem) => Err(problem),
    };
    let shown = match added {
        Ok((user, password)) => {
            let mailbox = match &domain {
                Some(domain) => match Mailbox::ensure(&db(cx), domain, &form.local_part, &format!("{} {}", user.first_name, user.last_name)).await? {
                    Ok(mailbox) => Some(mailbox.address),
                    // The address passed, so its mailbox is made or found.
                    Err(_) => None,
                },
                None => None,
            };
            Shown::Password(TemporaryPassword {
                name: format!("{} {}", user.first_name, user.last_name),
                reads_inbox: user.reads_inbox(),
                email: user.email,
                password,
                added: true,
                mailbox,
            })
        }
        Err(problem) => Shown::Refused(Refused {
            first_name: form.first_name,
            last_name: form.last_name,
            email: form.email,
            local_part: form.local_part,
            domain_id: form.domain_id,
            inbox,
            problem,
        }),
    };
    let id = once::leave(signed_in.user.id, shown);
    Ok(see_other(format!("{}?shown={id}", href!(page).resolve(cx))))
}

/// The form that acts on one user.
#[derive(Deserialize)]
struct UserForm {
    id: u64,
}

/// Returns the member with this ID. The super admin is not one, so it is not found.
async fn find_member(cx: &Cx, id: u64) -> Result<User> {
    let user = User::find(cx, id).await?;
    Ok(user.filter(|user| user.role != Role::SuperAdmin).ok_or_not_found()?)
}

/// Gives a member a new temporary password, which signs them out everywhere, and sends
/// the browser on to the page, which shows it once.
#[route(POST "./reset")]
async fn reset(cx: &Cx, Form(form): Form<UserForm>) -> Result<SeeOther> {
    let signed_in = require_server_owner(cx).await?;
    let mut user = find_member(cx, form.id).await?;
    let password = user.reset_password(cx).await?;
    let shown = Shown::Password(TemporaryPassword {
        name: format!("{} {}", user.first_name, user.last_name),
        reads_inbox: user.reads_inbox(),
        email: user.email,
        password,
        added: false,
        mailbox: None,
    });
    let id = once::leave(signed_in.user.id, shown);
    Ok(see_other(format!("{}?shown={id}", href!(page).resolve(cx))))
}

/// Sets what a user may do: whether they read their inbox, from `inbox` once
/// `inbox_shown` says the switch was there; the mailboxes they read, from
/// `domain.<ID>`, which names a level for every mailbox of the domain, and
/// `mailbox.<ID>`, a level for one, or `default` for its domain's to count; and, for a
/// member, their access to each area of each organization, from
/// `<organization ID>.<area>`, such as `3.projects`. An organization or an area the
/// form leaves out gets nothing; the super admin may do everything in each.
#[route(POST "./permissions")]
async fn set_permissions(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    let id = form.get("id").and_then(|id| id.parse().ok()).ok_or_not_found()?;
    let mut user = User::find(cx, id).await?.ok_or_not_found()?;
    if form.contains_key("inbox_shown") {
        user.set_inbox(cx, form.get("inbox").is_some_and(|on| on == "on")).await?;
    }
    for domain in EmailDomain::all_in(&db(cx)).await? {
        if let Some(access) = form
            .get(&format!("domain.{}", domain.id))
            .and_then(|level| MailboxAccess::from_key(level))
        {
            inbox::give_domain(&db(cx), user.id, &domain, access).await?;
        }
        for mailbox in Mailbox::filter_by_domain_id(domain.id).exec(&mut db(cx)).await? {
            match form.get(&format!("mailbox.{}", mailbox.id)).map(String::as_str) {
                Some("default") => inbox::give_mailbox(&db(cx), user.id, &mailbox, None).await?,
                Some(level) => {
                    if let Some(access) = MailboxAccess::from_key(level) {
                        inbox::give_mailbox(&db(cx), user.id, &mailbox, Some(access)).await?;
                    }
                }
                None => {}
            }
        }
    }
    if user.is_super_admin() {
        return Ok(see_other(href!(page).resolve(cx)));
    }
    for organization in Organization::every(&db(cx)).await? {
        let mut grants = Grants::NONE;
        for area in Area::ALL {
            let key = format!("{}.{}", organization.id, area.key());
            if let Some(access) = form.get(&key).and_then(|level| Access::from_key(level)) {
                grants.set(area, access);
            }
        }
        Membership::set(&db(cx), user.id, organization.id, grants).await?;
    }
    Ok(see_other(href!(page).resolve(cx)))
}

/// Deletes a member, which signs them out everywhere.
#[route(POST "./delete")]
async fn delete(cx: &Cx, Form(form): Form<UserForm>) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    find_member(cx, form.id).await?.remove(cx).await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// The temporary password just made, with a message to send the person.
#[component]
async fn temporary_password(cx: &Cx, password: &TemporaryPassword) -> Result<impl View> {
    let sign_in_url = format!(
        "{}{}",
        panel_url(cx).unwrap_or_default(),
        href!(crate::app::login::page).resolve(cx)
    );
    let (what, opening) = if password.added {
        ("Added ", "Your account on oxploy is ready.")
    } else {
        (
            "New temporary password for ",
            "Your password on oxploy was reset, and the old one no longer works.",
        )
    };
    let message = format!(
        "{opening}\n\nSign in at: {sign_in_url}\nEmail: {}\nTemporary password: {}\n\nYou will choose your own password when you sign in. This one works for {TEMPORARY_PASSWORD_DAYS} days.",
        password.email, password.password,
    );

    Ok(view! {
        <div class="flex flex-col gap-3 border-b border-border bg-primary/5 p-5">
            <div class="flex items-start gap-2">
                icon(data: iconify_icon!("lucide:key-round"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-primary" })
                <p class="text-sm">
                    (what) <strong class="font-medium">(&password.name)</strong>
                    ". Copy the temporary password now and send it to them: oxploy keeps only its hash, so it cannot show it again. It works for "
                    (TEMPORARY_PASSWORD_DAYS.to_string())
                    " days."
                </p>
            </div>
            copy_text(text: &password.password, block: true)
            if let Some(mailbox) = &password.mailbox {
                <p class="flex items-start gap-2 text-sm">
                    icon(data: iconify_icon!("lucide:mail"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-primary" })
                    <span>
                        "Their mailbox, " <span class="font-mono">(mailbox)</span>
                        if password.reads_inbox {
                            ", receives email from now on, and they read it here, under Inbox, once they sign in."
                        } else {
                            ", receives email from now on. They do not read it here: turn their inbox on below to let them."
                        }
                    </span>
                </p>
            }
            <div class="flex flex-col gap-1.5">
                <p class="text-xs font-medium">"Or a message to send, with where to sign in"</p>
                copy_text(text: &message, block: true)
            </div>
        </div>
    })
}

/// One user: who they are, whether they chose their password, and, for a member, the
/// buttons that give them a new temporary password or delete them.
#[component]
async fn user_row(
    user: &User,
    you: bool,
    reads_inbox: bool,
    permissions: &[(u64, String, Grants)],
    editing_permissions: &Signal<bool>,
    resetting: &Signal<bool>,
    deleting: &Signal<bool>,
) -> Result<impl View> {
    let initials: String = [&user.first_name, &user.last_name]
        .iter()
        .filter_map(|name| name.chars().next())
        .flat_map(char::to_uppercase)
        .collect();
    let is_super_admin = user.role == Role::SuperAdmin;
    let status = status(user);
    let open_resetting = resetting.clone();
    let open_deleting = deleting.clone();
    let open_permissions = editing_permissions.clone();
    // What a member reaches, in short: their inbox and the organizations they are in.
    let mut reaches: Vec<String> = Vec::new();
    if reads_inbox {
        reaches.push("Inbox".to_owned());
    }
    reaches.extend(
        permissions
            .iter()
            .filter(|(_, _, grants)| grants.any())
            .map(|(_, name, _)| name.clone()),
    );
    let reaches = if reaches.is_empty() { "Reaches nothing yet".to_owned() } else { format!("Reaches: {}", reaches.join(" · ")) };

    Ok(view! {
        <li class="flex flex-wrap items-center gap-x-4 gap-y-2 p-4">
            <span class="flex size-9 shrink-0 items-center justify-center rounded-md bg-primary/10 text-xs font-semibold text-primary">
                (initials)
            </span>
            <div class="flex min-w-48 flex-1 flex-col">
                <span class="flex flex-wrap items-center gap-1.5 text-sm font-medium">
                    (&user.first_name) " " (&user.last_name)
                    if you {
                        <span class="text-xs font-normal text-muted-foreground">"(you)"</span>
                    }
                    if is_super_admin {
                        <span class="rounded bg-primary/10 px-1.5 py-0.5 text-[11px] font-medium text-primary">
                            "Super admin"
                        </span>
                    }
                </span>
                <span class="truncate text-xs text-muted-foreground">(&user.email)</span>
                if !is_super_admin {
                    <span class="truncate text-xs text-muted-foreground">(&reaches)</span>
                }
            </div>
            <div class="flex flex-col items-start gap-0.5 text-xs sm:items-end">
                <span class=(status.class)>(status.label)</span>
                if let Some(added) = user.created_at {
                    <span class="text-muted-foreground">"Added " created_at(seconds: added)</span>
                }
            </div>
            if is_super_admin {
                button(
                    variant: ButtonVariant::Outline,
                    size: ButtonSize::Sm,
                    attrs: attributes! {
                        type="button"
                        aria-label="The mailboxes you read"
                        @click=$(|_e: Event| open_permissions.set(true))
                    },
                    icon(data: iconify_icon!("lucide:mail"))
                    "Mailboxes"
                )
            }
            if !is_super_admin {
                <div class="flex items-center gap-1">
                    button(
                        variant: ButtonVariant::Outline,
                        size: ButtonSize::Sm,
                        attrs: attributes! {
                            type="button"
                            aria-label=(format!("Permissions of {} {}", user.first_name, user.last_name))
                            @click=$(|_e: Event| open_permissions.set(true))
                        },
                        icon(data: iconify_icon!("lucide:shield"))
                        "Permissions"
                    )
                    button(
                        variant: ButtonVariant::Ghost,
                        size: ButtonSize::Icon,
                        attrs: attributes! {
                            type="button"
                            class="text-muted-foreground hover:text-foreground"
                            title="New temporary password"
                            aria-label="New temporary password"
                            @click=$(|_e: Event| open_resetting.set(true))
                        },
                        icon(data: iconify_icon!("lucide:key-round"))
                    )
                    button(
                        variant: ButtonVariant::Ghost,
                        size: ButtonSize::Icon,
                        attrs: attributes! {
                            type="button"
                            class="text-muted-foreground hover:text-destructive"
                            title="Delete user"
                            aria-label="Delete user"
                            @click=$(|_e: Event| open_deleting.set(true))
                        },
                        icon(data: iconify_icon!("lucide:trash-2"))
                    )
                </div>
            }
        </li>
    })
}

/// Whether a user chose their password, as a row shows it.
struct Status {
    label: String,
    class: &'static str,
}

/// Where `user` is: signed in with their own password, or still to, before or after
/// their temporary password stops working.
fn status(user: &User) -> Status {
    const WAITING: &str = "rounded bg-amber-500/10 px-1.5 py-0.5 font-medium text-amber-700 dark:text-amber-400";
    match user.temporary_password_expires_at {
        None => Status {
            label: "Active".to_owned(),
            class: "rounded bg-emerald-500/10 px-1.5 py-0.5 font-medium text-emerald-700 dark:text-emerald-400",
        },
        Some(_) if user.temporary_password_expired() => Status {
            label: "Temporary password expired".to_owned(),
            class: "rounded bg-destructive/10 px-1.5 py-0.5 font-medium text-destructive",
        },
        Some(expires_at) => Status {
            label: format!("Waiting for first sign-in · {}", expires_in(expires_at - now())),
            class: WAITING,
        },
    }
}

/// When a temporary password with `seconds` left stops working, such as `expires in
/// 6 days`, rounded to the nearest hour or day, so one just made says the whole week.
fn expires_in(seconds: i64) -> String {
    let (count, unit) = match seconds {
        ..3_600 => (1, "hour"),
        3_600..86_400 => ((seconds + 1_800) / 3_600, "hour"),
        _ => ((seconds + 43_200) / 86_400, "day"),
    };
    match count {
        1 => format!("expires in 1 {unit}"),
        count => format!("expires in {count} {unit}s"),
    }
}

/// The dialog that adds a user, filled with the details turned down, if any, and why.
/// With `domains`, the address is the part before the `@` at one of them, which gets
/// its mailbox, or another address.
#[component]
async fn add_dialog(
    cx: &Cx,
    open: &Signal<bool>,
    refused: Option<&Refused>,
    domains: &[(u64, String)],
) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let first_name_id = element_id(cx);
    let last_name_id = element_id(cx);
    let email_id = element_id(cx);
    let problem = refused.map(|refused| refused.problem);
    let value = |pick: fn(&Refused) -> &str| refused.map_or("", pick).to_owned();
    let first_name = value(|refused| &refused.first_name);
    let last_name = value(|refused| &refused.last_name);
    let email = value(|refused| &refused.email);
    let local_part = value(|refused| &refused.local_part);
    let inbox = refused.is_none_or(|refused| refused.inbox);
    // The domain picked, or empty for another address: the first one at first.
    let first_domain = domains.first().map(|(id, _)| id.to_string()).unwrap_or_default();
    let chosen = refused.map_or(first_domain, |refused| refused.domain_id.clone());
    let domain = signal(cx, || chosen.clone());
    let choose_domain = domain.clone();
    let local_part_id = element_id(cx);
    let error_on = |fields: &[AddError]| problem.filter(|problem| fields.contains(problem));
    let first_name_error = error_on(&[AddError::FirstName]);
    let last_name_error = error_on(&[AddError::LastName]);
    let email_error = error_on(&[AddError::Email, AddError::LocalPart, AddError::Taken]);

    Ok(view! {
        dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "New user")
                    dialog_description(
                        "oxploy makes a temporary password, shown once, which works for "
                        (TEMPORARY_PASSWORD_DAYS.to_string())
                        " days. They choose their own password when they sign in."
                    )
                )
                <form method="post" action=(href!(add)) class="flex flex-col gap-4">
                    <div class="grid gap-4 sm:grid-cols-2">
                        field(
                            field_label(attrs: attributes! { for=(&first_name_id) }, "First name")
                            input(
                                attrs: attributes! {
                                    id=(&first_name_id)
                                    name="first_name"
                                    value=(&first_name)
                                    placeholder="Ana"
                                    autocomplete="off"
                                    required=""
                                    aria-invalid=(first_name_error.is_some().then_some("true"))
                                }
                            )
                            if let Some(error) = first_name_error {
                                field_error((error.to_string()))
                            }
                        )
                        field(
                            field_label(attrs: attributes! { for=(&last_name_id) }, "Last name")
                            input(
                                attrs: attributes! {
                                    id=(&last_name_id)
                                    name="last_name"
                                    value=(&last_name)
                                    placeholder="Silva"
                                    autocomplete="off"
                                    required=""
                                    aria-invalid=(last_name_error.is_some().then_some("true"))
                                }
                            )
                            if let Some(error) = last_name_error {
                                field_error((error.to_string()))
                            }
                        )
                    </div>
                    if domains.is_empty() {
                        field(
                            field_label(attrs: attributes! { for=(&email_id) }, "Email")
                            input(
                                attrs: attributes! {
                                    id=(&email_id)
                                    type="email"
                                    name="email"
                                    value=(&email)
                                    placeholder="ana@example.com"
                                    autocomplete="off"
                                    required=""
                                    aria-invalid=(email_error.is_some().then_some("true"))
                                }
                            )
                            if let Some(error) = email_error {
                                field_error((error.to_string()))
                            }
                        )
                    } else {
                        field(
                            field_label(attrs: attributes! { for=(&local_part_id) }, "Email")
                            <div class="flex flex-col gap-2 sm:flex-row">
                                <div class="flex-1" :hidden=$(domain.get() == "")>
                                    input(
                                        attrs: attributes! {
                                            id=(&local_part_id)
                                            name="local_part"
                                            value=(&local_part)
                                            placeholder="ana.silva"
                                            maxlength=(MAX_LOCAL_PART.to_string())
                                            class="font-mono"
                                            autocomplete="off"
                                            autocapitalize="off"
                                            spellcheck="false"
                                            :required=$(domain.get() != "")
                                            aria-invalid=(email_error.is_some().then_some("true"))
                                        }
                                    )
                                </div>
                                <div class="flex-1" :hidden=$(domain.get() != "")>
                                    input(
                                        attrs: attributes! {
                                            id=(&email_id)
                                            type="email"
                                            name="email"
                                            value=(&email)
                                            placeholder="ana@gmail.com"
                                            aria-label="Email"
                                            autocomplete="off"
                                            :required=$(domain.get() == "")
                                            aria-invalid=(email_error.is_some().then_some("true"))
                                        }
                                    )
                                </div>
                                select(
                                    attrs: attributes! {
                                        name="domain_id"
                                        aria-label="Domain"
                                        class="font-mono sm:max-w-64"
                                        @change=$(|e: Event| choose_domain.set(e.target.value))
                                    },
                                    #[key(*id)]
                                    for (id, name) in domains {
                                        <option value=(id.to_string()) selected=((chosen == id.to_string()).then_some(""))>"@" (name)</option>
                                    }
                                    <option value="" selected=(chosen.is_empty().then_some(""))>"Another address"</option>
                                )
                            </div>
                            if let Some(error) = email_error {
                                field_error((error.to_string()))
                            }
                            field_description(
                                "At one of this server's domains, oxploy makes the mailbox too, which receives email from then on and sends under their name. Another address, such as a Gmail one, is only for signing in."
                            )
                        )
                        <div :hidden=$(domain.get() == "")>
                            <label class="flex cursor-pointer items-start gap-3">
                                switch(attrs: attributes! { name="inbox" value="on" checked=(inbox.then_some("")) class="mt-0.5" })
                                <span class="flex flex-col gap-0.5">
                                    <span class="text-sm font-medium">"Reads their inbox here"</span>
                                    <span class="text-xs text-muted-foreground">"They sign in to read what their mailbox receives. Turn it off to keep them out of it: it can be turned on later."</span>
                                </span>
                            </label>
                        </div>
                    }
                    dialog_footer(
                        button(
                            variant: ButtonVariant::Ghost,
                            attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                            "Cancel"
                        )
                        button(attrs: attributes! { type="submit" }, "Add user")
                    )
                </form>
            )
        )
    })
}

/// A domain in the permissions dialog: its ID and name, its organization's name, and its
/// mailboxes' IDs and addresses.
struct MailDomain {
    id: u64,
    name: String,
    organization: String,
    mailboxes: Vec<(u64, String)>,
}

/// A domain as the permissions dialog shows it: its ID, name and organization's name, the
/// level for all its mailboxes, and each mailbox's ID, address and level of its own.
type MailSection = (u64, String, String, MailboxAccess, Vec<(u64, String, Option<MailboxAccess>)>);

/// A grant as the permissions dialog shows it: the domain, the mailbox, or `None` for
/// every mailbox of the domain, and the level.
type MailGrant = (u64, Option<u64>, MailboxAccess);

/// One area in the permissions dialog: the name its select sends, the area's name, its
/// levels, and the one given now.
type AreaField = (String, &'static str, &'static [(Access, &'static str)], Access);

/// The dialog that sets what `user`, a member, may do: whether they read their inbox,
/// when they have one, and their access to each area of each of the `organizations`.
#[component]
async fn permissions_dialog(
    cx: &Cx,
    open: &Signal<bool>,
    user: &User,
    has_mailbox: bool,
    organizations: &[(u64, String, Grants)],
    mail: &[MailDomain],
    mail_grants: &[MailGrant],
) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let is_super_admin = user.is_super_admin();
    let organizations = if is_super_admin { &[][..] } else { organizations };
    // Each domain with its level for all its mailboxes, and each of its mailboxes but
    // theirs with its own level, `None` when the domain's counts.
    let mail_sections: Vec<MailSection> = mail
        .iter()
        .map(|domain| {
            let all = mail_grants
                .iter()
                .find(|(domain_id, mailbox, _)| *domain_id == domain.id && mailbox.is_none())
                .map_or(MailboxAccess::Nothing, |(_, _, access)| *access);
            let mailboxes = domain
                .mailboxes
                .iter()
                .filter(|(_, address)| *address != user.email)
                .map(|(id, address)| {
                    let own = mail_grants
                        .iter()
                        .find(|(_, mailbox, _)| *mailbox == Some(*id))
                        .map(|(_, _, access)| *access);
                    (*id, address.clone(), own)
                })
                .collect();
            (domain.id, domain.name.clone(), domain.organization.clone(), all, mailboxes)
        })
        .collect();
    let (title, description) = if is_super_admin {
        (
            "The mailboxes you read".to_owned(),
            "You read the mail server's postmaster and abuse, and your own mailbox, always. Give yourself any other here: the organizations' mailboxes are not read by anyone they are not given to.",
        )
    } else {
        (
            format!("Permissions of {} {}", user.first_name, user.last_name),
            "What they may do in each organization, and the mailboxes they read. Each level allows what the ones before it do. The pages about the whole server stay yours.",
        )
    };
    // Each organization with each area's field name, choices and current level.
    let sections: Vec<(u64, String, Vec<AreaField>)> = organizations
        .iter()
        .map(|(id, name, grants)| {
            let areas = Area::ALL
                .into_iter()
                .map(|area| (format!("{id}.{}", area.key()), area.name(), area.levels(), grants.of(area)))
                .collect();
            (*id, name.clone(), areas)
        })
        .collect();

    Ok(view! {
        dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                attrs: attributes! { class="[&]:max-w-2xl" },
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, (&title))
                    dialog_description((description))
                )
                <form method="post" action=(href!(set_permissions)) class="flex flex-col gap-5">
                    <input type="hidden" name="id" value=(user.id.to_string())>
                    if has_mailbox {
                        <input type="hidden" name="inbox_shown" value="1">
                        <label class="flex cursor-pointer items-start gap-3 rounded-lg border border-border p-3">
                            switch(attrs: attributes! { name="inbox" value="on" checked=(user.reads_inbox().then_some("")) class="mt-0.5" })
                            <span class="flex flex-col gap-0.5">
                                <span class="text-sm font-medium">"Reads their inbox"</span>
                                <span class="text-xs text-muted-foreground">"What " <span class="font-mono">(&user.email)</span> " receives, in the panel."</span>
                            </span>
                        </label>
                    }
                    <div class="flex max-h-[55vh] flex-col gap-4 overflow-y-auto pr-1">
                        #[key(*id)]
                        for (id, name, areas) in &sections {
                            <fieldset class="flex flex-col gap-2 rounded-lg border border-border p-3">
                                <legend class="px-1 text-sm font-semibold">(name)</legend>
                                #[key(input_name.clone())]
                                for (input_name, label, levels, current) in areas {
                                    <label class="grid grid-cols-1 items-center gap-1 sm:grid-cols-[11rem_minmax(0,1fr)] sm:gap-3">
                                        <span class="text-sm">(*label)</span>
                                        select(
                                            attrs: attributes! { name=(input_name) aria-label=(format!("{label} in {name}")) },
                                            #[key(level.key())]
                                            for (level, text) in levels.iter() {
                                                <option value=(level.key()) selected=((level == current).then_some(""))>(*text)</option>
                                            }
                                        )
                                    </label>
                                }
                            </fieldset>
                        }
                        if sections.is_empty() && !is_super_admin {
                            <p class="text-sm text-muted-foreground">"There is no organization yet."</p>
                        }
                        if !mail_sections.is_empty() {
                            <h3 class="pt-1 text-sm font-semibold">"Mailboxes"</h3>
                        }
                        #[key(*domain_id)]
                        for (domain_id, domain_name, organization, all, mailboxes) in &mail_sections {
                            <fieldset class="flex flex-col gap-2 rounded-lg border border-border p-3">
                                <legend class="px-1 text-sm">
                                    <span class="font-mono font-semibold">(domain_name)</span>
                                    if !organization.is_empty() {
                                        <span class="text-muted-foreground">" · " (organization)</span>
                                    }
                                </legend>
                                <label class="grid grid-cols-1 items-center gap-1 sm:grid-cols-[14rem_minmax(0,1fr)] sm:gap-3">
                                    <span class="text-sm font-medium">"All mailboxes"</span>
                                    select(
                                        attrs: attributes! { name=(format!("domain.{domain_id}")) aria-label=(format!("All mailboxes of {domain_name}")) },
                                        #[key(level.key())]
                                        for level in MailboxAccess::ALL {
                                            <option value=(level.key()) selected=((level == *all).then_some(""))>(level.label())</option>
                                        }
                                    )
                                </label>
                                #[key(*mailbox_id)]
                                for (mailbox_id, address, own) in mailboxes {
                                    <label class="grid grid-cols-1 items-center gap-1 sm:grid-cols-[14rem_minmax(0,1fr)] sm:gap-3">
                                        <span class="font-mono text-xs break-all">(address)</span>
                                        select(
                                            attrs: attributes! { name=(format!("mailbox.{mailbox_id}")) aria-label=(address) },
                                            <option value="default" selected=(own.is_none().then_some(""))>"As all mailboxes"</option>
                                            #[key(level.key())]
                                            for level in MailboxAccess::ALL {
                                                <option value=(level.key()) selected=((Some(level) == *own).then_some(""))>(level.label())</option>
                                            }
                                        )
                                    </label>
                                }
                            </fieldset>
                        }
                    </div>
                    dialog_footer(
                        button(
                            variant: ButtonVariant::Ghost,
                            attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                            "Cancel"
                        )
                        button(attrs: attributes! { type="submit" }, "Save permissions")
                    )
                </form>
            )
        )
    })
}

/// A dialog that confirms giving `user` a new temporary password.
#[component]
async fn reset_dialog(cx: &Cx, open: &Signal<bool>, user: &User) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let description_id = element_id(cx);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! {
                aria-labelledby=(&title_id)
                aria-describedby=(&description_id)
            },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "New temporary password")
                    dialog_description(
                        attrs: attributes! { id=(&description_id) },
                        <strong class="font-medium text-foreground">(&user.first_name) " " (&user.last_name)</strong>
                        "'s current password stops working, and they are signed out everywhere. They choose a new one when they sign in with the temporary password."
                    )
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(href!(reset))>
                        <input type="hidden" name="id" value=(user.id.to_string())>
                        button(attrs: attributes! { type="submit" }, "Make a new password")
                    </form>
                )
            )
        )
    })
}

/// A dialog that confirms deleting `user`.
#[component]
async fn delete_dialog(cx: &Cx, open: &Signal<bool>, user: &User) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let description_id = element_id(cx);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! {
                aria-labelledby=(&title_id)
                aria-describedby=(&description_id)
            },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "Delete user")
                    dialog_description(
                        attrs: attributes! { id=(&description_id) },
                        <strong class="font-medium text-foreground">(&user.first_name) " " (&user.last_name)</strong>
                        " can no longer sign in, and is signed out everywhere. A deleted user cannot be brought back."
                    )
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(href!(delete))>
                        <input type="hidden" name="id" value=(user.id.to_string())>
                        button(
                            variant: ButtonVariant::Destructive,
                            attrs: attributes! { type="submit" },
                            "Delete"
                        )
                    </form>
                )
            )
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_when_a_temporary_password_expires() {
        assert_eq!(expires_in(7 * 86_400), "expires in 7 days");
        assert_eq!(expires_in(7 * 86_400 - 5), "expires in 7 days");
        assert_eq!(expires_in(86_400 + 3_600), "expires in 1 day");
        assert_eq!(expires_in(5 * 3_600 + 60), "expires in 5 hours");
        assert_eq!(expires_in(60), "expires in 1 hour");
    }
}
