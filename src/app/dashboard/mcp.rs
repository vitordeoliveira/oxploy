//! The MCP page: where AI clients, such as a bot or Claude Code, reach this server and
//! its apps over the Model Context Protocol, at `/mcp`.
//!
//! The super admin makes server tokens here, which read the machine, oxploy itself and
//! every app it runs. Each organization makes tokens of its own, which reach the tools
//! of its apps that were turned on in each app's MCP tab: all of them, or only those of
//! the projects picked whole for the token and the tools picked for it one by one, which
//! a new token starts with.
//!
//! Making a token sends the browser on to this page with an ID, which shows the token
//! once. Reloading the page sends the form no more, so it makes no second token.

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{IconData, icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        href, page, query_params, route,
    },
    runtime::{Event, Signal, procedure, signal},
    view::{Child, View, attributes, component, element_id, view},
};

use super::projects::created_at;
use super::projects::project_id::services::service_id::ServiceTab;
use super::once;
use super::{allows, panel_url, require_access, require_server_owner, require_sign_in};
use crate::features::permission::{Access, Area};
use crate::components::alert_dialog::alert_dialog;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::dialog::{
    dialog, dialog_content, dialog_description, dialog_footer, dialog_header, dialog_title,
};
use crate::components::field::{field, field_description, field_error, field_label};
use crate::components::input::input;
use crate::components::switch::switch;
use crate::db::db;
use crate::features::app_mcp::{self, Effect, McpTool};
use crate::features::mcp::{
    ClaudeScope, IssueError, MAX_NAME_LEN, McpToken, NewToken, Picks, Reach, claude_code_command, client_name,
};
use crate::features::project::Project;
use crate::features::service::Service;
use crate::features::user::Role;

/// Whose tokens a part of the page holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The server's, which only the super admin sees.
    Server,
    /// The organization the browser is working in.
    Organization,
}

impl Kind {
    /// How the forms name it.
    fn code(self) -> &'static str {
        match self {
            Kind::Server => "server",
            Kind::Organization => "organization",
        }
    }

    fn parse(code: &str) -> Option<Kind> {
        [Kind::Server, Kind::Organization]
            .into_iter()
            .find(|kind| kind.code() == code)
    }

    /// The organization the kind's tokens belong to, `None` for the server's, once the
    /// browser is checked to manage them.
    async fn owner(self, cx: &Cx) -> Result<Option<u64>> {
        Ok(match self {
            Kind::Server => {
                require_server_owner(cx).await?;
                None
            }
            Kind::Organization => Some(require_access(cx, Area::Mcp, Access::Manage).await?.id),
        })
    }
}

/// A token just made, which the page shows this once.
struct Issued {
    kind: Kind,
    name: String,
    secret: String,
    /// The name the client knows the token's server by, for the command that adds it.
    client: String,
    /// The variable the organization's apps use it as, if it is available to them.
    variable: Option<String>,
}

/// A name the form turned down, shown again in its dialog with why, and with what it
/// picked.
struct Refused {
    kind: Kind,
    name: String,
    problem: IssueError,
    /// The projects and the tools picked, or `None` for every tool turned on.
    picked: Option<Picks>,
    /// Whether a server token was to manage.
    manages: bool,
    /// Whether an organization's token was to be available to its apps.
    for_apps: bool,
}

/// What a form left for the page to show once, after it sent the browser back.
enum Shown {
    Issued(Issued),
    Refused(Refused),
}

/// The page's address, with what a form left in `shown`.
#[query_params]
struct PageQuery {
    shown: Option<String>,
}

/// The MCP page, with the token a form just made or the name it turned down.
#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let signed_in = require_sign_in(cx).await?;
    let shown = query_params::<PageQuery>(cx)
        .ok()
        .and_then(|query| query.shown.clone())
        .and_then(|id| once::take::<Shown>(signed_in.user.id, &id));

    Ok(view! { mcp_view(shown: shown.as_ref()) })
}

/// Makes a token, and sends the browser on to the page, which shows it once: only its
/// hash is kept. A name it turns down goes back to the dialog with why.
///
/// The form sends `kind` and `name`. A server token also manages when it sends
/// `manages`. An organization's token reaches every tool turned on when it sends `all`,
/// and otherwise only those of the projects it sends as `project`, each by its ID, and
/// the tools it sends as `tool`, each as `<service_id>:<name>`, of those turned on in
/// the organization's apps. It is available to its apps when it sends `for_apps`.
#[route(POST "./issue")]
async fn issue(cx: &Cx, Form(fields): Form<Vec<(String, String)>>) -> Result<SeeOther> {
    let value_of = |key: &str| {
        fields
            .iter()
            .find(|(name, _)| name == key)
            .map_or("", |(_, value)| value.as_str())
    };
    let kind = Kind::parse(value_of("kind")).ok_or_bad_request("No such kind of token")?;
    let name = value_of("name").to_owned();
    let signed_in = require_sign_in(cx).await?;
    let owner = kind.owner(cx).await?;
    let (organization, picked) = match kind {
        Kind::Server => (None, None),
        Kind::Organization => {
            let organization = require_access(cx, Area::Mcp, Access::Manage).await?;
            let picked = if fields.iter().any(|(name, _)| name == "all") {
                None
            } else {
                let theirs = Project::in_organization(cx, organization.id).await?;
                let mut projects = Vec::new();
                let sent = fields
                    .iter()
                    .filter(|(name, _)| name == "project")
                    .filter_map(|(_, value)| value.parse::<u64>().ok());
                for id in sent {
                    if theirs.iter().any(|project| project.id == id) && !projects.contains(&id) {
                        projects.push(id);
                    }
                }
                let offered = app_mcp::serving(cx, organization.id).await?;
                let tools: Vec<_> = fields
                    .iter()
                    .filter(|(name, _)| name == "tool")
                    .filter_map(|(_, value)| tool_choice(value))
                    .filter(|(service_id, name)| {
                        offered
                            .iter()
                            .any(|app| app.service.id == *service_id && app.enabled.contains(name))
                    })
                    .collect();
                Some(Picks { projects, tools })
            };
            (Some(organization.name), picked)
        }
    };
    let sent = |key: &str| fields.iter().any(|(name, _)| name == key);
    let manages = kind == Kind::Server && sent("manages");
    let for_apps = kind == Kind::Organization && sent("for_apps");
    let new = NewToken {
        name: &name,
        picked: picked.as_ref(),
        manages,
        for_apps,
    };
    let shown = match McpToken::issue(cx, owner, &new).await? {
        Ok((token, secret)) => Shown::Issued(Issued {
            kind,
            client: client_name(organization.as_deref(), &token.name),
            variable: token.variable(),
            name: token.name,
            secret,
        }),
        Err(problem) => Shown::Refused(Refused {
            kind,
            name,
            problem,
            picked,
            manages,
            for_apps,
        }),
    };
    let id = once::leave(signed_in.user.id, shown);
    Ok(see_other(format!("{}?shown={id}", href!(page).resolve(cx))))
}

/// What a new token's dialog starts with: no project and no tool.
static NOTHING_PICKED: Picks = Picks {
    projects: Vec::new(),
    tools: Vec::new(),
};

/// A tool as the forms send it, `<service_id>:<name>`, split into the two.
fn tool_choice(value: &str) -> Option<(u64, String)> {
    let (service_id, name) = value.split_once(':')?;
    Some((service_id.parse().ok()?, name.to_owned())).filter(|(_, name)| !name.is_empty())
}

/// The form that revokes a token.
#[derive(Deserialize)]
struct RevokeForm {
    kind: String,
    id: u64,
}

/// Revokes a token: clients that send it are turned away from then on.
#[route(POST "./revoke")]
async fn revoke(cx: &Cx, Form(form): Form<RevokeForm>) -> Result<SeeOther> {
    let kind = Kind::parse(&form.kind).ok_or_bad_request("No such kind of token")?;
    let owner = kind.owner(cx).await?;
    McpToken::find_of(cx, owner, form.id)
        .await?
        .ok_or_not_found()?
        .revoke(cx)
        .await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// The form that makes one of the organization's tokens available to its apps.
#[derive(Deserialize)]
struct ShareForm {
    id: u64,
}

/// Makes one of the organization's tokens available to its apps, with a new token
/// that oxploy keeps, as it kept only the old one's hash.
#[route(POST "./share")]
async fn share(cx: &Cx, Form(form): Form<ShareForm>) -> Result<SeeOther> {
    let organization = require_access(cx, Area::Mcp, Access::Manage).await?;
    let mut token = McpToken::find_of(cx, Some(organization.id), form.id)
        .await?
        .ok_or_not_found()?;
    if let Err(problem) = token.share_with_apps(cx).await? {
        return Err(bad_request(problem_text(problem, &organization.name, &token.name)).into());
    }
    Ok(see_other(href!(page).resolve(cx)))
}

/// Why a token named `name` of `owner`, the server or an organization, could not be
/// made or made available to apps.
fn problem_text(problem: IssueError, owner: &str, name: &str) -> String {
    match problem {
        IssueError::BadName => format!("Give it a name with letters or digits, of up to {MAX_NAME_LEN} characters."),
        IssueError::Taken => format!(
            "{owner} already has a token named like {}. Pick another name, so each one's client gets a name of its own.",
            name.trim(),
        ),
        IssueError::Reserved => format!(
            "Its apps would use it as {}, a variable oxploy sets itself. Pick another name.",
            crate::features::mcp::variable_name(name)
        ),
        IssueError::Server => "A server token is never available to apps.".to_owned(),
    }
}

/// Has an organization's token reach every tool turned on, or only the ones picked for
/// it, from the switch in its tools dialog, and returns whether it reaches every one
/// now. It answers requests of its own, so it checks that the token is of the
/// organization the browser works in.
#[procedure]
async fn reach_all(cx: &Cx, token_id: u64, all: bool) -> Result<bool> {
    let organization = require_access(cx, Area::Mcp, Access::Manage).await?;
    let mut token = McpToken::find_of(cx, Some(organization.id), token_id)
        .await?
        .ok_or_not_found()?;
    token.set_picks_tools(cx, !all).await?;
    Ok(all)
}

/// Picks one of an app's tools for an organization's token, or leaves it out, from the
/// switch in its row of the token's tools dialog, and returns how many of the tools
/// turned on the token reaches now while it does not reach all of them. It answers
/// requests of its own, so it checks that the token and the app are both of the
/// organization the browser works in.
#[procedure]
async fn pick_tool(cx: &Cx, token_id: u64, service_id: u64, name: String, on: bool) -> Result<usize> {
    let organization = require_access(cx, Area::Mcp, Access::Manage).await?;
    let token = McpToken::find_of(cx, Some(organization.id), token_id)
        .await?
        .ok_or_not_found()?;
    let service = Service::filter_by_id(service_id)
        .first()
        .exec(&mut db(cx))
        .await?
        .ok_or_not_found()?;
    Project::find_in(cx, organization.id, service.project_id)
        .await?
        .ok_or_not_found()?;
    if !token.pick(cx, service.id, &name, on).await? {
        return Err(bad_request("That is not a tool's name").into());
    }
    reached_count(cx, organization.id, &token).await
}

/// Picks one of the organization's projects whole for one of its tokens, or leaves it
/// out, from the switch in the project's part of the token's tools dialog, and returns
/// how many of the tools turned on the token reaches now while it does not reach all of
/// them. It answers requests of its own, so it checks that the token and the project
/// are both of the organization the browser works in.
#[procedure]
async fn pick_project(cx: &Cx, token_id: u64, project_id: u64, on: bool) -> Result<usize> {
    let organization = require_access(cx, Area::Mcp, Access::Manage).await?;
    let token = McpToken::find_of(cx, Some(organization.id), token_id)
        .await?
        .ok_or_not_found()?;
    let project = Project::find_in(cx, organization.id, project_id)
        .await?
        .ok_or_not_found()?;
    token.pick_project(cx, project.id, on).await?;
    reached_count(cx, organization.id, &token).await
}

/// How many of the tools turned on in the organization's apps `token` reaches with what
/// was picked for it, as its row counts them.
async fn reached_count(cx: &Cx, organization_id: u64, token: &McpToken) -> Result<usize> {
    let reach = Reach::Picked(token.picked(cx).await?);
    Ok(app_mcp::serving(cx, organization_id)
        .await?
        .into_iter()
        .map(|app| reach.reached(app.service.project_id, app.service.id, app.enabled).len())
        .sum())
}

/// A tool turned on in one of the organization's apps, which its tokens are picked from.
struct Offered {
    service_id: u64,
    /// The name of the app's service.
    app: String,
    name: String,
    /// What it does, as the app describes it, when the app's server could be asked.
    about: Option<String>,
    /// What it does to the app's data, when the app's server could be asked.
    effect: Option<Effect>,
}

/// One of the organization's projects, with the tools turned on in its apps, which its
/// tokens pick whole or one by one.
struct OfferingProject {
    id: u64,
    name: String,
    tools: Vec<Offered>,
}

/// The organization's projects, those with tools turned on in their apps first, each
/// with those tools described as their app's server lists them now. An app that is not
/// running, or cannot be reached, still offers its tools, only without what they do.
async fn offered_tools(cx: &Cx, organization_id: u64) -> Result<Vec<OfferingProject>> {
    let mut offered: Vec<_> = Project::in_organization(cx, organization_id)
        .await?
        .into_iter()
        .map(|project| OfferingProject {
            id: project.id,
            name: project.name,
            tools: Vec::new(),
        })
        .collect();
    let apps = app_mcp::serving(cx, organization_id).await?;
    for (app, listing) in app_mcp::list_each(cx, apps).await {
        let listed = match &listing {
            Some(Ok(listing)) => listing.tools.as_slice(),
            _ => &[],
        };
        let mut tools: Vec<_> = app
            .enabled
            .iter()
            .map(|name| {
                let listed = listed.iter().find(|tool| &tool.name == name);
                Offered {
                    service_id: app.service.id,
                    app: app.service.name.clone(),
                    name: name.clone(),
                    about: listed.and_then(|tool| tool.description.clone().or_else(|| tool.title.clone())),
                    effect: listed.map(|tool| tool.effect),
                }
            })
            .collect();
        // In the order the app lists them, then the ones it no longer lists by name.
        tools.sort_by_key(|tool| {
            let at = listed.iter().position(|listed| listed.name == tool.name);
            (at.unwrap_or(usize::MAX), tool.name.clone())
        });
        if let Some(project) = offered.iter_mut().find(|project| project.id == app.service.project_id) {
            project.tools.extend(tools);
        }
    }
    offered.sort_by_key(|project| project.tools.is_empty());
    Ok(offered)
}

/// How many of the tools `offered` a token reaches with `picked`.
fn reached_on(offered: &[OfferingProject], picked: &Picks) -> usize {
    offered
        .iter()
        .flat_map(|project| project.tools.iter().map(move |tool| (project.id, tool)))
        .filter(|(project_id, tool)| picked.has(*project_id, tool.service_id, &tool.name))
        .count()
}

/// Whether `tool` is in `picked`, the tools picked one by one.
fn is_picked(picked: &[(u64, String)], tool: &Offered) -> bool {
    picked
        .iter()
        .any(|(service_id, name)| *service_id == tool.service_id && *name == tool.name)
}

/// What an organization's token reaches, as its row and its tools dialog show and
/// change it.
#[derive(Clone)]
struct Reaching {
    /// Whether it reaches every tool turned on.
    all: Signal<bool>,
    /// How many of the tools turned on it reaches with what was picked for it.
    reached: Signal<usize>,
    /// How many projects are picked whole for it.
    wholes: Signal<usize>,
    /// For each project offered, in order, whether it is picked whole for it.
    whole: Vec<Signal<bool>>,
    /// Whether its tools dialog is open.
    choosing: Signal<bool>,
}

/// The page, with the token a form just made, or the name it just turned down.
#[component]
async fn mcp_view(cx: &Cx, shown: Option<&Shown>) -> Result<impl View> {
    let (issued, refused) = match shown {
        Some(Shown::Issued(issued)) => (Some(issued), None),
        Some(Shown::Refused(refused)) => (None, Some(refused)),
        None => (None, None),
    };
    let signed_in = require_sign_in(cx).await?;
    let owns_server = signed_in.user.role == Role::SuperAdmin;
    let organization = require_access(cx, Area::Mcp, Access::View).await?;
    let endpoint = format!("{}/mcp", panel_url(cx).unwrap_or_default());
    let offered = offered_tools(cx, organization.id).await?;
    let issued_server = issued.filter(|issued| issued.kind == Kind::Server);
    let issued_organization = issued.filter(|issued| issued.kind == Kind::Organization);
    let refused_server = refused.filter(|refused| refused.kind == Kind::Server);
    let refused_organization = refused.filter(|refused| refused.kind == Kind::Organization);

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"MCP"</h1>
                <p class="text-sm text-muted-foreground">
                    "Where AI clients, such as a bot or Claude Code, reach this server and its apps."
                </p>
            </div>
            <section class="flex flex-col gap-2 rounded-xl border border-border bg-card p-5">
                <h2 class="font-semibold">"Endpoint"</h2>
                <div>
                    copy_text(text: &endpoint)
                </div>
                <p class="text-sm text-muted-foreground">
                    "Clients send a token as "
                    <code class="font-mono text-foreground">"Authorization: Bearer <token>"</code>
                    ". What they reach depends on the token: the server, or one organization's apps."
                </p>
            </section>
            if owns_server {
                tokens_section(
                    kind: Kind::Server,
                    title: "Server",
                    text: "Reads the machine, oxploy itself, and the usage, logs and deployments of every app on it. A token made to manage also installs oxploy's updates and manages the organizations' tokens and the tools turned on in their apps. Only you see this, as the server's owner, and it is the same in every organization.",
                    symbol: iconify_icon!("lucide:server"),
                    endpoint: &endpoint,
                    issued: issued_server,
                    refused: refused_server,
                    offered: None
                )
            }
            tokens_section(
                kind: Kind::Organization,
                title: &organization.name,
                text: "Reaches the tools of this organization's apps that are turned on in each app's MCP tab: all of them, or only those of the projects and the tools picked for the token. Other organizations have tokens of their own.",
                symbol: iconify_icon!("lucide:boxes"),
                endpoint: &endpoint,
                issued: issued_organization,
                refused: refused_organization,
                offered: Some(&offered),
                apps_list(organization_id: organization.id)
            )
        </div>
    })
}

/// One kind of tokens: the token just made, what `child` adds, and the tokens to revoke.
/// An organization's tokens come with the tools `offered` in its apps, which each one
/// reaches all of or some of.
#[component]
async fn tokens_section(
    cx: &Cx,
    kind: Kind,
    title: &str,
    text: &str,
    symbol: IconData,
    endpoint: &str,
    issued: Option<&Issued>,
    refused: Option<&Refused>,
    offered: Option<&[OfferingProject]>,
    #[default] child: Child<'_>,
) -> Result<impl View> {
    let (owner, manages) = match kind {
        Kind::Server => (None, true),
        Kind::Organization => (
            Some(require_access(cx, Area::Mcp, Access::View).await?.id),
            allows(cx, Area::Mcp, Access::Manage).await?,
        ),
    };
    let tokens = McpToken::of(cx, owner).await?;
    let mut picked = Vec::new();
    for token in &tokens {
        picked.push(match offered {
            Some(_) => token.picked(cx).await?,
            None => Picks::default(),
        });
    }
    let total = offered.map_or(0, |projects| projects.iter().map(|project| project.tools.len()).sum());
    // A name turned down opens the dialog again, to be changed.
    let issuing = signal(cx, || refused.is_some());
    let open_issuing = issuing.clone();
    let revoking: Vec<_> = tokens
        .iter()
        .map(|token| signal(&cx.keyed(token.id), || false))
        .collect();
    // An organization's token that is not available to its apps can be made so.
    let sharing: Vec<_> = tokens
        .iter()
        .map(|token| {
            let shareable = kind == Kind::Organization && token.variable().is_none();
            shareable.then(|| signal(&cx.keyed(token.id), || false))
        })
        .collect();
    let reaching: Vec<_> = tokens
        .iter()
        .zip(&picked)
        .map(|(token, picked)| {
            let offered = offered?;
            let whole = offered
                .iter()
                .map(|project| {
                    let key = format!("{}:{}", token.id, project.id);
                    signal(&cx.keyed(key), || picked.projects.contains(&project.id))
                })
                .collect();
            Some(Reaching {
                all: signal(&cx.keyed(token.id), || !token.picks_tools()),
                reached: signal(&cx.keyed(token.id), || reached_on(offered, picked)),
                wholes: signal(&cx.keyed(token.id), || {
                    offered
                        .iter()
                        .filter(|project| picked.projects.contains(&project.id))
                        .count()
                }),
                whole,
                choosing: signal(&cx.keyed(token.id), || false),
            })
        })
        .collect();

    Ok(view! {
        <section class="flex flex-col rounded-xl border border-border bg-card">
            <header class="flex flex-wrap items-center gap-3 border-b border-border p-5">
                <span class="flex size-9 shrink-0 items-center justify-center rounded-lg bg-foreground/5">
                    icon(data: symbol, size: 18)
                </span>
                <div class="flex min-w-56 flex-1 flex-col">
                    <h2 class="font-semibold">(title)</h2>
                    <p class="text-sm text-muted-foreground">(text)</p>
                </div>
                if manages {
                    button(
                        attrs: attributes! { type="button" @click=$(|_e: Event| open_issuing.set(true)) },
                        icon(data: iconify_icon!("lucide:plus"))
                        "New token"
                    )
                }
            </header>
            if let Some(issued) = issued {
                issued_token(issued: issued, endpoint: endpoint)
            }
            (child)
            if tokens.is_empty() {
                <p class="p-5 text-sm text-muted-foreground">
                    "No tokens yet. Make one for each client, so you can revoke one without the others."
                </p>
            } else {
                <ul class="divide-y divide-border">
                    #[key(token.id)]
                    for (index, token) in tokens.iter().enumerate() {
                        token_row(
                            token: token,
                            revoking: &revoking[index],
                            reaching: reaching[index].as_ref(),
                            projects: offered.unwrap_or_default(),
                            total: total,
                            sharing: sharing[index].as_ref(),
                            manages: manages
                        )
                    }
                </ul>
            }
        </section>
        issue_dialog(open: &issuing, kind: kind, title: title, refused: refused, offered: offered)
        #[key(token.id)]
        for (index, token) in tokens.iter().enumerate() {
            revoke_dialog(open: &revoking[index], kind: kind, token: token)
            if let Some(sharing) = &sharing[index] {
                share_dialog(open: sharing, token: token)
            }
            if let (Some(reaching), Some(offered)) = (&reaching[index], offered) {
                tools_dialog(token: token, reaching: reaching, offered: offered, picked: &picked[index])
            }
        }
    })
}

/// The organization's apps that serve MCP, with how many of their tools are on, each
/// linked to its MCP tab.
#[component]
async fn apps_list(cx: &Cx, organization_id: u64) -> Result<impl View> {
    let mut apps = Vec::new();
    for project in Project::in_organization(cx, organization_id).await? {
        for service in Service::in_project(cx, project.id).await? {
            if !service.serves_mcp() {
                continue;
            }
            let on = McpTool::enabled_of(cx, service.id).await?.len();
            let url = ServiceTab::Mcp.url(cx, &project, &service);
            apps.push((project.name.clone(), service, on, url));
        }
    }

    Ok(view! {
        <div class="flex flex-col gap-2 border-b border-border p-5">
            <h3 class="text-sm font-medium">"Apps"</h3>
            if apps.is_empty() {
                <p class="text-sm text-muted-foreground">
                    "No app of this organization serves MCP yet. Turn it on in an app's MCP tab, then turn on the tools it passes on."
                </p>
            } else {
                <ul class="flex flex-col gap-1.5">
                    #[key(service.id)]
                    for (project, service, on, url) in &apps {
                        <li class="flex flex-wrap items-baseline gap-x-2 text-sm">
                            <a href=(url) class="font-medium underline-offset-4 hover:underline">
                                (project) " / " (&service.name)
                            </a>
                            <span class="font-mono text-xs text-muted-foreground">(&service.app_name)</span>
                            <span class="text-muted-foreground">
                                "· "
                                (match on {
                                    0 => "no tools on".to_owned(),
                                    1 => "1 tool on".to_owned(),
                                    on => format!("{on} tools on"),
                                })
                            </span>
                        </li>
                    }
                </ul>
            }
        </div>
    })
}

/// The token just made, with the commands that connect Claude Code to it: in the
/// project it runs in, or in every project of its user.
#[component]
async fn issued_token(issued: &Issued, endpoint: &str) -> Result<impl View> {
    let commands = [
        (
            "Only in the project you run it in",
            claude_code_command(&issued.client, endpoint, &issued.secret, ClaudeScope::Local),
        ),
        (
            "In every project of your user",
            claude_code_command(&issued.client, endpoint, &issued.secret, ClaudeScope::User),
        ),
    ];
    let uses = issued
        .variable
        .as_ref()
        .map(|variable| [format!("${{{variable}}}"), format!("MCP_TOKEN=${{{variable}}}")]);

    Ok(view! {
        <div class="flex flex-col gap-3 border-b border-border bg-primary/5 p-5">
            <div class="flex items-start gap-2">
                icon(data: iconify_icon!("lucide:key-round"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-primary" })
                <p class="text-sm">
                    "Copy the token for " <strong class="font-medium">(&issued.name)</strong>
                    " now. oxploy keeps only its hash, so it cannot show it again."
                </p>
            </div>
            copy_text(text: &issued.secret, block: true)
            if let Some([reference, line]) = &uses {
                <div class="flex flex-col gap-1.5">
                    <p class="text-sm">
                        "This organization's apps take it in their Environment tab, from a line that uses it, such as:"
                    </p>
                    <div class="flex flex-wrap gap-1.5">
                        copy_text(text: reference)
                        copy_text(text: line)
                    </div>
                </div>
            }
            <p class="text-sm text-muted-foreground">
                "To connect Claude Code, run one of these in your own terminal, not in a Claude conversation, which would keep the token in its history:"
            </p>
            #[key(index)]
            for (index, (label, command)) in commands.iter().enumerate() {
                <div class="flex flex-col gap-1.5">
                    <p class="text-xs font-medium">(label)</p>
                    copy_text(text: command, block: true)
                </div>
            }
        </div>
    })
}

/// One token: its name, when it was made and last used, and a button to revoke it. An
/// organization's token also shows which of the `total` tools turned on it reaches, with
/// a button that opens its tools dialog.
#[component]
async fn token_row(
    token: &McpToken,
    revoking: &Signal<bool>,
    reaching: Option<&Reaching>,
    projects: &[OfferingProject],
    total: usize,
    sharing: Option<&Signal<bool>>,
    manages: bool,
) -> Result<impl View> {
    let revoking = revoking.clone();
    let label = format!("Revoke {}", token.name);
    let choosing = reaching.map(|reaching| reaching.choosing.clone());
    let reference = token.variable().map(|variable| format!("${{{variable}}}"));
    let sharing = sharing.filter(|_| manages && reference.is_none()).cloned();
    let choosing = choosing.filter(|_| manages);

    Ok(view! {
        <li class="flex items-center gap-3 px-5 py-4">
            <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                <span class="truncate font-medium">(&token.name)</span>
                <span class="text-xs text-muted-foreground">
                    "Created " created_at(seconds: token.created_at) " · "
                    if let Some(used) = token.last_used_at {
                        "Last used " created_at(seconds: used)
                    } else {
                        "Never used"
                    }
                </span>
                if let Some(reaching) = reaching {
                    reach_summary(reaching: reaching, projects: projects, total: total)
                } else if token.manages() {
                    <span class="flex items-center gap-1 text-xs font-medium text-primary">
                        icon(data: iconify_icon!("lucide:shield-check"), size: 12, attrs: attributes! { class="shrink-0" })
                        "Reads and manages"
                    </span>
                } else {
                    <span class="text-xs text-muted-foreground">"Reads only"</span>
                }
                if let Some(reference) = &reference {
                    <span class="flex flex-wrap items-center gap-1 text-xs text-muted-foreground">
                        icon(data: iconify_icon!("lucide:variable"), size: 12, attrs: attributes! { class="shrink-0" })
                        "Apps take it as"
                        copy_text(text: reference)
                    </span>
                }
            </div>
            if let Some(sharing) = sharing {
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Sm,
                    attrs: attributes! {
                        type="button"
                        title="Make it available to this organization's apps"
                        aria-label=(format!("Make {} available to apps", token.name))
                        @click=$(|_e: Event| sharing.set(true))
                    },
                    icon(data: iconify_icon!("lucide:variable"))
                    "For apps"
                )
            }
            if let Some(choosing) = choosing {
                button(
                    variant: ButtonVariant::Outline,
                    size: ButtonSize::Sm,
                    attrs: attributes! {
                        type="button"
                        aria-label=(format!("Tools of {}", token.name))
                        @click=$(|_e: Event| choosing.set(true))
                    },
                    icon(data: iconify_icon!("lucide:wrench"))
                    "Tools"
                )
            }
            if manages {
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Icon,
                    attrs: attributes! {
                        type="button"
                        class="hover:text-destructive"
                        title="Revoke"
                        aria-label=(&label)
                        @click=$(|_e: Event| revoking.set(true))
                    },
                    icon(data: iconify_icon!("lucide:trash-2"))
                )
            }
        </li>
    })
}

/// Which of the `total` tools turned on an organization's token reaches, and which of
/// the organization's `projects` it reaches whole, which its tools dialog changes without
/// a reload, with a warning when it reaches nothing.
#[component]
async fn reach_summary(reaching: &Reaching, projects: &[OfferingProject], total: usize) -> Result<impl View> {
    let all = reaching.all.clone();
    let reached = reaching.reached.clone();
    let wholes = reaching.wholes.clone();
    let every = match total {
        1 => "Reaches the 1 tool turned on".to_owned(),
        total => format!("Reaches all {total} tools turned on"),
    };
    let of_total = match total {
        1 => " of 1 tool turned on".to_owned(),
        total => format!(" of {total} tools turned on"),
    };

    Ok(view! {
        <span class="text-xs text-muted-foreground" :hidden=$(if all.get() { total == 0 } else { true })>(every)</span>
        <span
            class="text-xs text-muted-foreground"
            :hidden=$(if all.get() { true } else if reached.get() > 0 { false } else { wholes.get() == 0 })
        >
            "Reaches " $(reached.get()) (of_total)
        </span>
        <span
            class="flex items-center gap-1 text-xs font-medium text-amber-700 dark:text-amber-400"
            :hidden=$(if all.get() { total > 0 } else if reached.get() > 0 { true } else { wholes.get() > 0 })
        >
            icon(data: iconify_icon!("lucide:triangle-alert"), size: 12, attrs: attributes! { class="shrink-0" })
            "Reaches no tool"
        </span>
        <span
            class="flex flex-wrap items-center gap-1 text-xs text-muted-foreground"
            :hidden=$(if all.get() { true } else { wholes.get() == 0 })
        >
            icon(data: iconify_icon!("lucide:folder"), size: 12, attrs: attributes! { class="shrink-0" })
            "Whole projects:"
            #[key(project.id)]
            for (index, project) in projects.iter().enumerate() {
                whole_project_chip(name: &project.name, whole: &reaching.whole[index])
            }
        </span>
    })
}

/// The name of a project in a token's row, shown while the project is picked whole for
/// the token.
#[component]
async fn whole_project_chip(name: &str, whole: &Signal<bool>) -> Result<impl View> {
    let whole = whole.clone();

    Ok(view! {
        <span class="rounded bg-foreground/5 px-1.5 py-0.5 font-medium text-foreground" :hidden=$(!whole.get())>
            (name)
        </span>
    })
}

/// A dialog that picks which of the projects and the tools `offered` in the
/// organization's apps `token` reaches, saving each switch as it changes. `picked` is
/// what was picked for it.
#[component]
async fn tools_dialog(
    cx: &Cx,
    token: &McpToken,
    reaching: &Reaching,
    offered: &[OfferingProject],
    picked: &Picks,
) -> Result<impl View> {
    let open = reaching.choosing.clone();
    let close = open.clone();
    let all = reaching.all.clone();
    let reached = reaching.reached.clone();
    let wholes = reaching.wholes.clone();
    let title_id = element_id(cx);
    let all_id = element_id(cx);
    let token_id = token.id;
    let nothing_offered = offered.iter().all(|project| project.tools.is_empty());

    Ok(view! {
        dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "Tools of " (&token.name))
                    dialog_description(
                        "Which of the tools turned on in this organization's apps it reaches: whole projects, or tools one by one. Each switch saves at once, and clients already connected see a change once they reconnect."
                    )
                )
                <div class="flex items-start justify-between gap-4 rounded-lg border border-border p-3">
                    <div class="flex flex-col gap-0.5">
                        <label for=(&all_id) class="text-sm font-medium">"Every tool turned on"</label>
                        <p class="text-xs text-muted-foreground">
                            "Also each tool turned on later in an app's MCP tab. Turn it off to pick projects or tools."
                        </p>
                    </div>
                    switch(
                        attrs: attributes! {
                            id=(&all_id)
                            class="mt-0.5"
                            :checked=$(all.get())
                            @change=$(async |_e: Event| {
                                let saved = reach_all(token_id, !all.get()).await;
                                all.set(saved);
                            })
                        }
                    )
                </div>
                <div class="flex flex-col gap-3" :hidden=$(all.get())>
                    <p
                        class="flex items-center gap-1.5 text-sm text-amber-700 dark:text-amber-400"
                        :hidden=$(if nothing_offered { true } else if reached.get() > 0 { true } else { wholes.get() > 0 })
                    >
                        icon(data: iconify_icon!("lucide:triangle-alert"), size: 14, attrs: attributes! { class="shrink-0" })
                        "It reaches no tool. Pick the projects or the tools its client needs."
                    </p>
                    tool_picker(offered: offered, picked: picked, saving: Some((token_id, reaching)))
                </div>
                dialog_footer(
                    button(
                        attrs: attributes! { type="button" @click=$(|_e: Event| close.set(false)) },
                        "Done"
                    )
                )
            )
        )
    })
}

/// The organization's projects `offered`, each with a switch that picks it whole and the
/// tools turned on in its apps, grouped by what they do to their app's data, each with a
/// switch that picks it by itself. The switches are on for what is in `picked`.
///
/// With `saving`, a token's ID and what it reaches, each switch saves at once and keeps
/// what it reaches. Without it, the switches are fields of the form they are in, named
/// `project` and `tool`, as [`issue`] reads them.
#[component]
async fn tool_picker(
    offered: &[OfferingProject],
    picked: &Picks,
    saving: Option<(u64, &Reaching)>,
) -> Result<impl View> {
    Ok(view! {
        if offered.is_empty() {
            <p class="text-sm text-muted-foreground">
                "This organization has no projects yet."
            </p>
        } else {
            <div class="flex max-h-96 flex-col gap-3 overflow-y-auto">
                #[key(project.id)]
                for (index, project) in offered.iter().enumerate() {
                    project_choice(project: project, index: index, picked: picked, saving: saving)
                }
            </div>
        }
    })
}

/// One project to pick, the `index`th offered: its name, the switch that picks it whole,
/// and, while it is not picked whole, its tools to pick one by one. See [`tool_picker`].
#[component]
async fn project_choice(
    cx: &Cx,
    project: &OfferingProject,
    index: usize,
    picked: &Picks,
    saving: Option<(u64, &Reaching)>,
) -> Result<impl View> {
    let switch_id = element_id(cx);
    let whole = match saving {
        Some((_, reaching)) => reaching.whole[index].clone(),
        None => signal(cx, || picked.projects.contains(&project.id)),
    };
    let count = match project.tools.len() {
        0 => "No tool turned on in its apps yet".to_owned(),
        1 => "1 tool turned on".to_owned(),
        count => format!("{count} tools turned on"),
    };

    Ok(view! {
        <div class="flex flex-col gap-3 rounded-lg border border-border p-3">
            <div class="flex items-start justify-between gap-4">
                <div class="flex min-w-0 flex-col gap-0.5">
                    <h3 class="flex items-center gap-1.5 text-sm font-semibold">
                        icon(data: iconify_icon!("lucide:folder"), size: 14, attrs: attributes! { class="shrink-0" })
                        <span class="truncate">(&project.name)</span>
                    </h3>
                    <p class="text-xs text-muted-foreground">(count)</p>
                </div>
                <div class="flex shrink-0 items-center gap-2">
                    <label for=(&switch_id) class="cursor-pointer text-xs font-medium">"Whole project"</label>
                    project_switch(id: &switch_id, project_id: project.id, whole: &whole, saving: saving)
                </div>
            </div>
            <p class="text-xs text-muted-foreground" :hidden=$(!whole.get())>
                "It reaches every tool turned on in the project's apps, including the ones turned on later and those of apps added to it."
            </p>
            if !project.tools.is_empty() {
                <div class="flex flex-col gap-3" :hidden=$(whole.get())>
                    project_tools(tools: &project.tools, picked: picked, saving: saving)
                </div>
            }
        </div>
    })
}

/// The switch that picks a project whole: one that saves at once with `saving`, and
/// otherwise a field of the form it is in, named `project`.
#[component]
async fn project_switch(
    id: &str,
    project_id: u64,
    whole: &Signal<bool>,
    saving: Option<(u64, &Reaching)>,
) -> Result<impl View> {
    let whole = whole.clone();

    Ok(view! {
        if let Some((token_id, reaching)) = saving {
            saved_project_switch(id: id, token_id: token_id, project_id: project_id, whole: &whole, reaching: reaching)
        } else {
            switch(
                attrs: attributes! {
                    id=(id)
                    name="project"
                    value=(project_id.to_string())
                    :checked=$(whole.get())
                    @change=$(|_e: Event| whole.set(!whole.get()))
                }
            )
        }
    })
}

/// A project's `tools` to pick one by one, grouped by what they do to their app's data.
/// See [`tool_picker`].
#[component]
async fn project_tools(tools: &[Offered], picked: &Picks, saving: Option<(u64, &Reaching)>) -> Result<impl View> {
    let groups: Vec<_> = EFFECT_GROUPS
        .into_iter()
        .map(|effect| {
            let tools: Vec<_> = tools.iter().filter(|tool| tool.effect == effect).collect();
            (effect, tools)
        })
        .filter(|(_, tools)| !tools.is_empty())
        .collect();

    Ok(view! {
        #[key(group_key(*effect))]
        for (effect, tools) in &groups {
            <div class="flex flex-col gap-1.5">
                effect_heading(effect: *effect, count: tools.len(), brief: true)
                <ul class="flex flex-col divide-y divide-border rounded-lg border border-border">
                    #[key(format!("{}:{}", tool.service_id, tool.name))]
                    for tool in tools {
                        tool_choice_row(tool: tool, on: is_picked(&picked.tools, tool), saving: saving)
                    }
                </ul>
            </div>
        }
    })
}

/// The switch that picks a project whole for a token, saving at once and keeping what
/// the token reaches.
#[component]
async fn saved_project_switch(
    id: &str,
    token_id: u64,
    project_id: u64,
    whole: &Signal<bool>,
    reaching: &Reaching,
) -> Result<impl View> {
    let whole = whole.clone();
    let wholes = reaching.wholes.clone();
    let reached = reaching.reached.clone();

    Ok(view! {
        switch(
            attrs: attributes! {
                id=(id)
                :checked=$(whole.get())
                @change=$(async |_e: Event| {
                    let count = pick_project(token_id, project_id, !whole.get()).await;
                    if whole.get() {
                        wholes.decrement()
                    } else {
                        wholes.increment()
                    }
                    whole.set(!whole.get());
                    reached.set(count);
                })
            }
        )
    })
}

/// One tool to pick: its name, the app it comes from, what it does, and its switch. See
/// [`tool_picker`].
#[component]
async fn tool_choice_row(
    cx: &Cx,
    tool: &Offered,
    on: bool,
    saving: Option<(u64, &Reaching)>,
) -> Result<impl View> {
    let switch_id = element_id(cx);
    let value = format!("{}:{}", tool.service_id, tool.name);

    Ok(view! {
        <li class="flex items-center gap-3 px-3 py-2">
            <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                <div class="flex flex-wrap items-baseline gap-x-2">
                    <label for=(&switch_id) class="cursor-pointer font-mono text-sm break-all">(&tool.name)</label>
                    <span class="text-xs text-muted-foreground">(&tool.app)</span>
                </div>
                if let Some(about) = &tool.about {
                    <p class="line-clamp-1 text-xs text-muted-foreground">(about)</p>
                }
            </div>
            if let Some((token_id, reaching)) = saving {
                saved_switch(id: &switch_id, token_id: token_id, tool: tool, on: on, reaching: reaching)
            } else {
                switch(attrs: attributes! { id=(&switch_id) name="tool" value=(&value) checked=(on.then_some("")) })
            }
        </li>
    })
}

/// The switch that picks `tool` for a token by itself, saving at once and keeping what
/// the token reaches.
#[component]
async fn saved_switch(
    cx: &Cx,
    id: &str,
    token_id: u64,
    tool: &Offered,
    on: bool,
    reaching: &Reaching,
) -> Result<impl View> {
    let picked = signal(&cx.keyed(format!("{}:{}", tool.service_id, tool.name)), || on);
    let reached = reaching.reached.clone();
    let service_id = tool.service_id;
    let name = tool.name.clone();

    Ok(view! {
        switch(
            attrs: attributes! {
                id=(id)
                :checked=$(picked.get())
                @change=$(async |_e: Event| {
                    let count = pick_tool(token_id, service_id, name, !picked.get()).await;
                    picked.set(!picked.get());
                    reached.set(count);
                })
            }
        )
    })
}

/// The groups the lists of tools are in, in order, by what the tools do to their app's
/// data, as each app declares it. `None` holds the tools whose app could not be asked.
pub const EFFECT_GROUPS: [Option<Effect>; 4] = [
    Some(Effect::ReadOnly),
    Some(Effect::Writes),
    Some(Effect::Destructive),
    None,
];

/// What tells a group of [`EFFECT_GROUPS`] apart in a list.
pub fn group_key(effect: Option<Effect>) -> String {
    match effect {
        Some(Effect::ReadOnly) => "read-only",
        Some(Effect::Writes) => "writes",
        Some(Effect::Destructive) => "destructive",
        None => "unknown",
    }
    .to_owned()
}

/// The heading of a group of [`EFFECT_GROUPS`], with how many tools it has. The groups
/// are what each app declares, which oxploy cannot check. A `brief` one, repeated in a
/// list, says what the group means only when pointed at.
#[component]
pub async fn effect_heading(effect: Option<Effect>, count: usize, #[default] brief: bool) -> Result<impl View> {
    let (symbol, title, about, tone) = match effect {
        Some(Effect::ReadOnly) => (
            iconify_icon!("lucide:eye"),
            "Read-only",
            "The app declares they only read its data.",
            "text-foreground",
        ),
        Some(Effect::Writes) => (
            iconify_icon!("lucide:pencil"),
            "Writes",
            "The app declares they change its data without destroying any.",
            "text-foreground",
        ),
        Some(Effect::Destructive) => (
            iconify_icon!("lucide:triangle-alert"),
            "Destructive",
            "The app declares they may delete or overwrite its data, or declares nothing, which counts as that.",
            "text-destructive",
        ),
        None => (
            iconify_icon!("lucide:circle-help"),
            "Not known now",
            "Their app is not running, so oxploy cannot ask what they do.",
            "text-muted-foreground",
        ),
    };

    Ok(view! {
        <div class="flex flex-col gap-0.5">
            <h4
                class=(format!("flex items-center gap-1.5 text-sm font-medium {tone}"))
                title=(brief.then_some(about))
            >
                icon(data: symbol, size: 14, attrs: attributes! { class="shrink-0" })
                (title)
                <span class="text-xs font-normal text-muted-foreground">(count.to_string())</span>
            </h4>
            if !brief {
                <p class="text-xs text-muted-foreground">(about)</p>
            }
        </div>
    })
}

/// A dialog that names a new token of `kind`, for `title`: the server, or the
/// organization's name. An organization's token reaches every tool turned on, or only
/// those of the projects and the tools picked of those `offered`, nothing at first. A
/// name just turned down comes back in it, with why and what was picked.
#[component]
async fn issue_dialog(
    cx: &Cx,
    open: &Signal<bool>,
    kind: Kind,
    title: &str,
    refused: Option<&Refused>,
    offered: Option<&[OfferingProject]>,
) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let name_id = element_id(cx);
    let hint_id = element_id(cx);
    let all_id = element_id(cx);
    let picked = refused
        .and_then(|refused| refused.picked.as_ref())
        .unwrap_or(&NOTHING_PICKED);
    let all = signal(cx, || refused.is_some_and(|refused| refused.picked.is_none()));
    let manages_id = element_id(cx);
    let manages = refused.is_some_and(|refused| refused.manages);
    let for_apps_id = element_id(cx);
    let for_apps = refused.is_some_and(|refused| refused.for_apps);
    let problem = refused.map(|refused| {
        let owner = match kind {
            Kind::Server => "The server",
            Kind::Organization => title,
        };
        problem_text(refused.problem, owner, &refused.name)
    });
    let (heading, about) = match kind {
        Kind::Server => (
            "New server token".to_owned(),
            "A token for one client, such as Claude Code. It reads the server and every app on it, and is shown only once.",
        ),
        Kind::Organization => (
            format!("New token for {title}"),
            "A token for one client, such as a bot. It reaches the projects and the tools you pick, of those turned on in this organization's apps, and is shown only once.",
        ),
    };

    Ok(view! {
        dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, (heading))
                    dialog_description((about))
                )
                <form method="post" action=(href!(issue)) class="flex flex-col gap-4">
                    <input type="hidden" name="kind" value=(kind.code())>
                    field(
                        field_label(attrs: attributes! { for=(&name_id) }, "Name")
                        input(
                            attrs: attributes! {
                                id=(&name_id)
                                name="name"
                                value=(refused.map_or("", |refused| refused.name.as_str()))
                                placeholder="Telegram bot"
                                maxlength=(MAX_NAME_LEN.to_string())
                                required=""
                                autocomplete="off"
                                aria-describedby=(&hint_id)
                                aria-invalid=(problem.is_some().then_some("true"))
                            }
                        )
                        if let Some(problem) = &problem {
                            field_error(attrs: attributes! { id=(&hint_id) }, (problem))
                        } else {
                            field_description(
                                attrs: attributes! { id=(&hint_id) },
                                "What uses it, so you know which one to revoke. Its client gets a name made from it."
                            )
                        }
                    )
                    if kind == Kind::Server {
                        <div class="flex items-start justify-between gap-4 rounded-lg border border-border p-3">
                            <div class="flex flex-col gap-0.5">
                                <label for=(&manages_id) class="text-sm font-medium">"Can manage"</label>
                                <p class="text-xs text-muted-foreground">
                                    "It also installs oxploy's updates and manages the organizations' tokens and the tools turned on in their apps, over MCP. Clients such as Claude Code ask you before each change, unless told not to. Server tokens are only made here."
                                </p>
                            </div>
                            switch(attrs: attributes! { id=(&manages_id) name="manages" class="mt-0.5" checked=(manages.then_some("")) })
                        </div>
                    }
                    if offered.is_some() {
                        <div class="flex items-start justify-between gap-4 rounded-lg border border-border p-3">
                            <div class="flex flex-col gap-0.5">
                                <label for=(&for_apps_id) class="text-sm font-medium">"Available to this organization's apps"</label>
                                <p class="text-xs text-muted-foreground">
                                    "For a client that runs here as an app, such as a bot: oxploy keeps the token, and an app takes it as a variable named after it, such as ${OXPLOY_MCP_TELEGRAM_BOT}. Off, oxploy keeps only its hash and shows it once."
                                </p>
                            </div>
                            switch(attrs: attributes! { id=(&for_apps_id) name="for_apps" class="mt-0.5" checked=(for_apps.then_some("")) })
                        </div>
                    }
                    if let Some(offered) = offered {
                        <div class="flex flex-col gap-3">
                            <div class="flex items-start justify-between gap-4 rounded-lg border border-border p-3">
                                <div class="flex flex-col gap-0.5">
                                    <label for=(&all_id) class="text-sm font-medium">"Every tool turned on"</label>
                                    <p class="text-xs text-muted-foreground">
                                        "Also each tool turned on later in an app's MCP tab. Leave it off to pick projects or tools."
                                    </p>
                                </div>
                                switch(
                                    attrs: attributes! {
                                        id=(&all_id)
                                        name="all"
                                        class="mt-0.5"
                                        :checked=$(all.get())
                                        @change=$(|_e: Event| all.set(!all.get()))
                                    }
                                )
                            </div>
                            <div class="flex flex-col gap-2" :hidden=$(all.get())>
                                <p class="text-sm font-medium">"What it reaches"</p>
                                tool_picker(offered: offered, picked: picked, saving: None)
                            </div>
                        </div>
                    }
                    dialog_footer(
                        button(
                            variant: ButtonVariant::Ghost,
                            attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                            "Cancel"
                        )
                        button(attrs: attributes! { type="submit" }, "Create token")
                    )
                </form>
            )
        )
    })
}

/// A dialog that confirms making `token` available to the organization's apps, which
/// gives it a new token.
#[component]
async fn share_dialog(cx: &Cx, open: &Signal<bool>, token: &McpToken) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let description_id = element_id(cx);
    let variable = crate::features::mcp::variable_name(&token.name);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! {
                aria-labelledby=(&title_id)
                aria-describedby=(&description_id)
            },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "Make it available to apps")
                    dialog_description(
                        attrs: attributes! { id=(&description_id) },
                        "oxploy kept only the hash of "
                        <strong class="font-medium text-foreground">(&token.name)</strong>
                        ", so it makes a new token, which it keeps, and clients that send the current one are turned away. This organization's apps take the new one as "
                        <code class="font-mono text-foreground">"${" (&variable) "}"</code>
                        ", after a restart."
                    )
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(href!(share))>
                        <input type="hidden" name="id" value=(token.id.to_string())>
                        button(attrs: attributes! { type="submit" }, "Make a new token for apps")
                    </form>
                )
            )
        )
    })
}

/// A dialog that confirms revoking `token`.
#[component]
async fn revoke_dialog(cx: &Cx, open: &Signal<bool>, kind: Kind, token: &McpToken) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);
    let description_id = element_id(cx);
    let reach = match kind {
        Kind::Server => " will no longer reach the server.",
        Kind::Organization => " will no longer reach this organization's apps.",
    };

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! {
                aria-labelledby=(&title_id)
                aria-describedby=(&description_id)
            },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "Revoke token")
                    dialog_description(
                        attrs: attributes! { id=(&description_id) },
                        "Clients that use "
                        <strong class="font-medium text-foreground">(&token.name)</strong>
                        (reach)
                        " A revoked token cannot be brought back."
                    )
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(href!(revoke))>
                        <input type="hidden" name="kind" value=(kind.code())>
                        <input type="hidden" name="id" value=(token.id.to_string())>
                        button(
                            variant: ButtonVariant::Destructive,
                            attrs: attributes! { type="submit" },
                            "Revoke"
                        )
                    </form>
                )
            )
        )
    })
}
