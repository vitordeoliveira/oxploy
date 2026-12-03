//! The signed-in area: a sidebar beside the page.

pub mod email;
pub mod git;
pub mod inbox;
pub mod mail_server;
pub mod mcp;
pub mod monitoring;
mod once;
mod organizations;
pub mod projects;
mod proxy;
pub mod settings;
mod update;
mod users;

use topcoat::{
    Result,
    asset::asset,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        Slot,
        error::{SeeOther, not_found, redirect, see_other},
        href, layout, page,
        header::HOST,
        request::{headers, uri},
    },
    runtime::{Event, signal},
    view::{View, attributes, component, view},
};

use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::separator::{SeparatorOrientation, separator};
use crate::db::db;
use crate::components::sidebar::{
    SidebarCollapsible, SidebarVariant, sidebar, sidebar_content, sidebar_footer, sidebar_group,
    sidebar_group_label, sidebar_header, sidebar_inset, sidebar_menu, sidebar_menu_button,
    sidebar_menu_item, sidebar_provider, sidebar_rail, sidebar_trigger,
};
use crate::features::email::Mailbox;
use crate::features::mail_server::MailServer;
use crate::features::organization::Organization;
use crate::features::session::{SignedIn, UserSession};
use crate::features::time_zone;
use crate::features::update::{Updater, VERSION};
use crate::features::user::{Role, User};
use organizations::{OrganizationMenu, organization_dialogs, organization_switcher};
use update::{update_button, update_dialog};

/// Returns who is signed in, or sends the browser to sign in. A user who still has a
/// temporary password goes to choose their own first, and one who reaches nothing of
/// the panel, as a member, to the page that says so.
///
/// The layout below guards the pages, but routes skip layouts, so each route calls this
/// too.
pub async fn require_sign_in(cx: &Cx) -> Result<SignedIn> {
    let Some(signed_in) = UserSession::current(cx).await? else {
        return Err(see_other(href!(super::login::page).resolve(cx)).into());
    };
    if signed_in.user.has_temporary_password() {
        return Err(see_other(href!(super::password::page).resolve(cx)).into());
    }
    if !signed_in.user.reaches_panel() {
        return Err(see_other(href!(super::welcome::page).resolve(cx)).into());
    }
    Ok(signed_in)
}

/// Returns who is signed in and reaches the panel at all, with their inbox: the super
/// admin, or a member whose email is a mailbox here and who reads it. Anyone else goes
/// where [`require_sign_in`] sends them. Pages other than the inbox still call
/// [`require_sign_in`], which a member does not pass.
pub async fn require_panel(cx: &Cx) -> Result<(SignedIn, Option<Mailbox>)> {
    let Some(signed_in) = UserSession::current(cx).await? else {
        return Err(see_other(href!(super::login::page).resolve(cx)).into());
    };
    if signed_in.user.has_temporary_password() {
        return Err(see_other(href!(super::password::page).resolve(cx)).into());
    }
    let inbox = signed_in.user.inbox(&db(cx)).await?;
    if !signed_in.user.reaches_panel() && inbox.is_none() {
        return Err(see_other(href!(super::welcome::page).resolve(cx)).into());
    }
    Ok((signed_in, inbox))
}

/// Returns the organization this browser is working in, or sends the browser to sign
/// in.
pub async fn require_organization(cx: &Cx) -> Result<Organization> {
    let mut signed_in = require_sign_in(cx).await?;
    let mut organizations = signed_in.organizations(cx).await?;
    Ok(organizations.all.swap_remove(organizations.active))
}

/// Returns the super admin, or a not found error for anyone else: the pages about the
/// whole server are only for the user who owns it.
pub async fn require_server_owner(cx: &Cx) -> Result<SignedIn> {
    let signed_in = require_sign_in(cx).await?;
    if signed_in.user.role != Role::SuperAdmin {
        return Err(not_found().into());
    }
    Ok(signed_in)
}

/// Sends the browser back to the dashboard page a form was on. Anything else, such as
/// another site, goes to the projects instead.
fn back(cx: &Cx, return_to: &str) -> SeeOther {
    let is_dashboard_page = return_to.starts_with("/dashboard")
        && !return_to.contains("//")
        && !return_to.contains('\\');
    if is_dashboard_page {
        see_other(return_to)
    } else {
        see_other(href!(projects::page).resolve(cx))
    }
}

/// The panel's address as the browser reached it, such as `http://127.0.0.1:3000`,
/// which GitHub sends the browser back to and MCP clients connect to. Behind a proxy
/// that ends HTTPS, the proxy's `X-Forwarded-Proto` keeps it `https`.
pub(crate) fn panel_url(cx: &Cx) -> Option<String> {
    let headers = headers(cx);
    let host = match uri(cx).authority() {
        Some(authority) => authority.as_str(),
        None => headers.get(HOST)?.to_str().ok()?,
    };
    let valid_host = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
    let scheme = match headers.get("x-forwarded-proto").map(|value| value.to_str()) {
        Some(Ok("https")) => "https",
        _ => "http",
    };
    valid_host.then(|| format!("{scheme}://{host}"))
}

/// `/dashboard` has no page of its own yet, so it opens the projects, or the inbox of a
/// member, who reaches nothing else.
#[page]
pub async fn page(cx: &Cx) -> Result<()> {
    let (signed_in, _) = require_panel(cx).await?;
    let to = if signed_in.user.reaches_panel() {
        href!(projects::page).resolve(cx)
    } else {
        href!(inbox::page).resolve(cx)
    };
    Err(redirect(to).into())
}

/// Marks the current page's menu button with a rust bar along its left edge.
const CURRENT_PAGE: &str = "relative before:absolute before:inset-y-2 before:left-0 before:w-0.75 before:rounded-full before:bg-sidebar-primary before:opacity-0 data-[active=true]:before:opacity-100 data-[active=true]:[&>svg]:text-sidebar-primary";

#[layout]
async fn layout(cx: &Cx, slot: Slot<'_>) -> Result<impl View> {
    let (mut signed_in, inbox) = require_panel(cx).await?;
    // A member reaches only their inbox, and no organization.
    let reaches = signed_in.user.reaches_panel();
    let (organization, menu) = if reaches {
        let organizations = signed_in.organizations(cx).await?;
        let name = organizations.all[organizations.active].name.clone();
        (name, Some(OrganizationMenu::new(cx, organizations, uri(cx).path().to_owned())))
    } else {
        (String::new(), None)
    };
    let inbox_address = inbox.as_ref().map(|mailbox| mailbox.address.clone()).unwrap_or_default();

    // Whether the sidebar is expanded on desktop, and whether it is shown on mobile.
    let open = signal(cx, || true);
    let mobile_open = signal(cx, || false);
    let projects = href!(projects::page);
    let projects_url = projects.resolve(cx);
    let git_url = href!(git::page).resolve(cx);
    let mcp_url = href!(mcp::page).resolve(cx);
    let email_url = href!(email::page).resolve(cx);
    let inbox_url = href!(inbox::page).resolve(cx);
    let monitoring_url = href!(monitoring::page).resolve(cx);
    let oxploy_url = href!(monitoring::oxploy::page).resolve(cx);
    let settings_url = href!(settings::page).resolve(cx);
    let users_url = href!(users::page).resolve(cx);
    let mail_server_url = href!(mail_server::page).resolve(cx);
    // Pages about the whole server are only for the user who owns it.
    let owns_server = signed_in.user.role == Role::SuperAdmin;
    // The mail server's page and the organization's email open once the mail server is
    // turned on in Settings. Until then their links show, greyed out, so that everyone
    // knows there is email.
    let mail_on = MailServer::get_in(&db(cx)).await?.is_some();
    let email_off_title = if owns_server {
        "Email: turn the mail server on in Settings"
    } else {
        "Email: the mail server is off"
    };
    // The update dialog, open while an update installs, as after starting one.
    let updating = signal(cx, || owns_server && Updater::get(cx).is_installing());
    // How many times a page asked GitHub for the latest release, which renders the
    // update button and dialog again. The settings page's card says it asked with the
    // `update-checked` event, which reaches the page's wrapper below. See [`update`].
    let checks = signal(cx, || 0usize);
    let checked = checks.clone();
    let return_to = uri(cx)
        .path_and_query()
        .map_or_else(|| uri(cx).path().to_owned(), ToString::to_string);
    let version_url = update::version_url(cx);
    let path = uri(cx).path();
    let within = |section: &str| path == section || path.starts_with(&format!("{section}/"));
    let in_monitoring = within(&monitoring_url);
    let in_settings = within(&settings_url);
    let in_users = within(&users_url);
    let in_mail_server = within(&mail_server_url);
    let on_server_page = in_monitoring || in_settings || in_users || in_mail_server;
    let in_projects = within(&projects_url);
    let in_git = within(&git_url);
    let in_mcp = within(&mcp_url);
    let in_email = within(&email_url);
    let in_inbox = within(&inbox_url);
    // The breadcrumb names what the page is about: the whole server, or something of
    // the active organization, down to the open project and service.
    let trail = if in_inbox {
        vec![("Inbox".to_owned(), inbox_url.clone())]
    } else if in_settings {
        vec![("Settings".to_owned(), settings_url.clone())]
    } else if in_users {
        vec![("Users".to_owned(), users_url.clone())]
    } else if in_mail_server {
        vec![("Mail server".to_owned(), mail_server_url.clone())]
    } else if in_monitoring {
        let mut trail = vec![("Monitoring".to_owned(), monitoring_url.clone())];
        if within(&oxploy_url) {
            trail.push(("oxploy".to_owned(), oxploy_url.clone()));
        }
        trail
    } else if in_git {
        vec![("Git".to_owned(), git_url.clone())]
    } else if in_mcp {
        vec![("MCP".to_owned(), mcp_url.clone())]
    } else if in_email {
        let mut trail = vec![("Email".to_owned(), email_url.clone())];
        trail.extend(email::trail(cx).await?);
        trail
    } else {
        let mut trail = vec![("Projects".to_owned(), projects_url.clone())];
        trail.extend(projects::trail(cx).await?);
        trail
    };
    let last = trail.len() - 1;

    Ok(view! {
        sidebar_provider(
            sidebar(
                open: $(open.get()),
                mobile_open: $(mobile_open.get()),
                variant: SidebarVariant::Inset,
                collapsible: SidebarCollapsible::Icon,
                sidebar_header(
                    <div class="flex items-center gap-1">
                        if let Some(menu) = &menu {
                            organization_switcher(menu: menu)
                        } else {
                            <div class="flex min-w-0 flex-1 items-center gap-2 p-2">
                                <span class="flex size-8 shrink-0 items-center justify-center rounded-md bg-sidebar-primary text-sidebar-primary-foreground">
                                    icon(data: iconify_icon!("lucide:inbox"), size: 16)
                                </span>
                                <span class="truncate text-sm font-semibold md:group-data-[collapsible=icon]/sidebar:hidden">"oxploy"</span>
                            </div>
                        }
                        <div class="md:hidden">
                            button(
                                variant: ButtonVariant::Ghost,
                                size: ButtonSize::Icon,
                                attrs: attributes! {
                                    type="button"
                                    aria-label="Close sidebar"
                                    @click=$(|_e: Event| mobile_open.set(false))
                                },
                                icon(data: iconify_icon!("lucide:x"))
                            )
                        </div>
                    </div>
                )
                sidebar_content(
                    if inbox.is_some() {
                        sidebar_group(
                            sidebar_menu(
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&inbox_url),
                                        active: in_inbox,
                                        tooltip: Some("Inbox"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:inbox"))
                                        <span>"Inbox"</span>
                                    )
                                )
                            )
                        )
                    }
                    if reaches {
                        sidebar_group(
                            sidebar_group_label("Workspace")
                            sidebar_menu(
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&projects_url),
                                        active: in_projects,
                                        tooltip: Some("Projects"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:layers"))
                                        <span>"Projects"</span>
                                    )
                                )
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&git_url),
                                        active: in_git,
                                        tooltip: Some("Git"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:git-merge"))
                                        <span>"Git"</span>
                                    )
                                )
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&mcp_url),
                                        active: in_mcp,
                                        tooltip: Some("MCP"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:plug"))
                                        <span>"MCP"</span>
                                    )
                                )
                                if mail_on {
                                    sidebar_menu_item(
                                        sidebar_menu_button(
                                            href: Some(&email_url),
                                            active: in_email,
                                            tooltip: Some("Email"),
                                            attrs: attributes! { class=(CURRENT_PAGE) },
                                            icon(data: iconify_icon!("lucide:at-sign"))
                                            <span>"Email"</span>
                                        )
                                    )
                                } else {
                                    // A disabled button takes no pointer, so the item under it
                                    // shows why.
                                    sidebar_menu_item(
                                        attrs: attributes! { title=(email_off_title) },
                                        sidebar_menu_button(
                                            attrs: attributes! { disabled="" },
                                            icon(data: iconify_icon!("lucide:at-sign"))
                                            <span>"Email"</span>
                                        )
                                    )
                                }
                            )
                        )
                    }
                    if owns_server {
                        sidebar_group(
                            sidebar_group_label("Server")
                            sidebar_menu(
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&monitoring_url),
                                        active: in_monitoring,
                                        tooltip: Some("Monitoring"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:activity"))
                                        <span>"Monitoring"</span>
                                    )
                                )
                                if mail_on {
                                    sidebar_menu_item(
                                        sidebar_menu_button(
                                            href: Some(&mail_server_url),
                                            active: in_mail_server,
                                            tooltip: Some("Mail server"),
                                            attrs: attributes! { class=(CURRENT_PAGE) },
                                            icon(data: iconify_icon!("lucide:mail"))
                                            <span>"Mail server"</span>
                                        )
                                    )
                                } else {
                                    // A disabled button takes no pointer, so the item under it
                                    // shows why.
                                    sidebar_menu_item(
                                        attrs: attributes! { title="Mail server: turn it on in Settings" },
                                        sidebar_menu_button(
                                            attrs: attributes! { disabled="" },
                                            icon(data: iconify_icon!("lucide:mail"))
                                            <span>"Mail server"</span>
                                        )
                                    )
                                }
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&users_url),
                                        active: in_users,
                                        tooltip: Some("Users"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:users"))
                                        <span>"Users"</span>
                                    )
                                )
                                sidebar_menu_item(
                                    sidebar_menu_button(
                                        href: Some(&settings_url),
                                        active: in_settings,
                                        tooltip: Some("Settings"),
                                        attrs: attributes! { class=(CURRENT_PAGE) },
                                        icon(data: iconify_icon!("lucide:settings"))
                                        <span>"Settings"</span>
                                    )
                                )
                            )
                        )
                    }
                )
                sidebar_footer(
                    if owns_server {
                        update_button(open: updating.clone(), checks: checks.clone())
                    }
                    account(user: &signed_in.user, version_url: &version_url)
                )
                sidebar_rail(open: $(open.get()), attrs: attributes! { @click=$(|_e: Event| open.toggle()) })
            )
            sidebar_inset(
                <header class="flex h-14 shrink-0 items-center gap-3 border-b border-border px-4">
                    <div class="hidden md:contents">
                        sidebar_trigger(
                            open: $(open.get()),
                            attrs: attributes! { class="-ml-1" @click=$(|_e: Event| open.toggle()) }
                        )
                    </div>
                    <div class="contents md:hidden">
                        sidebar_trigger(
                            open: $(mobile_open.get()),
                            attrs: attributes! { class="-ml-1" @click=$(|_e: Event| mobile_open.toggle()) }
                        )
                    </div>
                    // A full-height divider between the sidebar toggle and the breadcrumb.
                    separator(orientation: SeparatorOrientation::Vertical)
                    <nav aria-label="Breadcrumb" class="min-w-0 flex-1">
                        <ol class="flex min-w-0 items-center gap-1.5 text-sm">
                            if on_server_page {
                                <li class="flex items-center gap-1.5 text-muted-foreground max-sm:hidden">
                                    icon(data: iconify_icon!("lucide:server"), size: 14)
                                    "Server"
                                </li>
                            } else if in_inbox {
                                <li class="truncate font-mono text-muted-foreground max-sm:hidden">(&inbox_address)</li>
                            } else {
                                <li class="truncate text-muted-foreground max-sm:hidden">(&organization)</li>
                            }
                            // Phones show only the current page.
                            #[key(index)]
                            for (index, (label, url)) in trail.iter().enumerate() {
                                <li aria-hidden="true" class="text-muted-foreground/50 max-sm:hidden">"/"</li>
                                <li class=(if index == last { "min-w-0" } else { "min-w-0 max-sm:hidden" })>
                                    if index == last {
                                        <a class="block truncate font-medium" href=(url) aria-current="page">(label)</a>
                                    } else {
                                        <a class="block truncate text-muted-foreground hover:text-foreground" href=(url)>(label)</a>
                                    }
                                </li>
                            }
                        </ol>
                    </nav>
                    server_time()
                </header>
                <div
                    class="flex w-full flex-1 flex-col p-6"
                    @update-checked=$(|_e: Event| checked.increment())
                >
                    (slot)
                </div>
            )
        )
        if let Some(menu) = &menu {
            organization_dialogs(menu: menu)
        }
        if owns_server {
            update_dialog(open: updating.clone(), checks: checks.clone(), return_to: return_to)
            <script type="module" src=(asset!("assets/update.js"))></script>
        }
    })
}

/// The signed-in user and a button to sign out, over the version the panel runs.
#[component]
async fn account(user: &User, version_url: &str) -> Result<impl View> {
    let initials: String = [&user.first_name, &user.last_name]
        .iter()
        .filter_map(|name| name.chars().next())
        .flat_map(char::to_uppercase)
        .collect();

    Ok(view! {
        <div class="flex items-center gap-2 rounded-md p-1">
            <span class="flex size-8 shrink-0 items-center justify-center rounded-md bg-sidebar-primary/15 text-xs font-semibold text-sidebar-primary">
                (initials)
            </span>
            <div class="flex min-w-0 flex-1 flex-col md:group-data-[collapsible=icon]/sidebar:hidden">
                <span class="truncate text-sm font-medium">
                    (&user.first_name) " " (&user.last_name)
                </span>
                <span class="truncate text-xs text-muted-foreground">(&user.email)</span>
            </div>
            <form
                method="post"
                action=(href!(crate::app::logout::logout))
                class="md:group-data-[collapsible=icon]/sidebar:hidden"
            >
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Icon,
                    attrs: attributes! { type="submit" aria-label="Sign out" title="Sign out" },
                    icon(data: iconify_icon!("lucide:log-out"))
                )
            </form>
        </div>
        // `update.js` compares the version that rendered the page with the one at
        // `version_url`, to reload the page after an update.
        <p
            class="px-2 text-[11px] text-muted-foreground md:group-data-[collapsible=icon]/sidebar:hidden"
            data-panel-version=(VERSION)
            data-version-url=(version_url)
        >
            "oxploy v" (VERSION)
        </p>
    })
}

/// The server's clock, in the panel's time zone. The server renders the time once, and
/// `server-time.js` keeps it ticking in the browser.
#[component]
async fn server_time() -> Result<impl View> {
    let now = time_zone::now();
    let zone = now.time_zone().iana_name().unwrap_or("UTC").to_owned();
    let offset = now.offset().seconds();

    Ok(view! {
        <div
            class="flex shrink-0 items-center gap-2 rounded-md border border-border bg-muted/60 px-2.5 py-1 text-xs whitespace-nowrap"
            title="Server time"
        >
            icon(
                data: iconify_icon!("lucide:clock"),
                size: 14,
                attrs: attributes! { class="text-muted-foreground" }
            )
            <span class="sr-only">"Server time"</span>
            <time
                class="font-mono font-medium tabular-nums"
                data-server-time=(now.timestamp().as_millisecond().to_string())
                data-utc-offset=(offset.to_string())
            >
                (now.strftime("%H:%M:%S").to_string())
            </time>
            <span class="hidden text-muted-foreground sm:inline">(zone)</span>
            <span class="hidden rounded bg-primary/10 px-1.5 py-0.5 font-mono text-[11px] text-primary sm:inline">
                (utc_offset(offset))
            </span>
        </div>
        <script type="module" src=(asset!("assets/server-time.js"))></script>
    })
}

/// Formats an offset from UTC in seconds as `UTC+00:00`.
fn utc_offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}
