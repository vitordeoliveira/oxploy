//! The Environment tab: the service's variables, written like a `.env` file, and every
//! variable the app gets with where it comes from.

use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    runtime::{Event, signal},
    view::{View, attributes, class, component, element_id, view},
};

use super::settings_card;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::field::{field, field_description, field_error, field_label};
use crate::components::textarea::textarea;
use crate::features::app_files::AppFiles;
use crate::features::databases::{self, ManagedDatabase};
use crate::features::environment::{
    self, EMAIL_FROM_VARIABLE, EMAIL_TOKEN_VARIABLE, EMAIL_URL_VARIABLE, MAX_LEN, MCP_TOKEN_VARIABLE, MCP_URL_VARIABLE,
    PORT_VARIABLE, PUBLIC_URL_VARIABLE,
    STORAGE_VARIABLE,
};
use crate::db::db;
use crate::features::docker::HOST_VARIABLE;
use crate::features::oxploy_toml::{self, Declared, FILE_NAME, Found, OxployToml, Status};
use crate::features::project::Project;
use crate::features::runtime::{Blocked, FromOxploy, system_env, variables_with_port};
use crate::features::service::Service;

/// Variables to show in the editor that are not saved: ones the user submitted that
/// could not be saved, or ones filled in from oxploy.toml.
pub struct Draft {
    pub text: String,
    /// What is wrong with them, or `None` for variables filled in from oxploy.toml.
    pub problem: Option<String>,
}

/// The value of the button that fills in the variables oxploy.toml lists, sent with
/// the editor's form as `intent`.
pub const FILL_INTENT: &str = "fill";

/// The service's variables in an editor that posts them to `here`, below what the
/// repository's oxploy.toml says the app needs. Without saved variables, the editor
/// starts filled in from it. Values stay blurred until the editor has focus or the user
/// shows them, so they do not leak on a shared screen.
#[component]
pub async fn environment_tab(
    cx: &Cx,
    project: &Project,
    service: &Service,
    here: &str,
    draft: Option<&Draft>,
) -> Result<impl View> {
    let saved = service.environment.as_deref().unwrap_or("");
    let managed = ManagedDatabase::of_service(cx, service.id).await?;
    let count = environment::parse(saved, &databases::set_elsewhere(&managed))
        .map_or(0, |variables| variables.len());
    let count = match count {
        1 => "1 variable".to_owned(),
        count => format!("{count} variables"),
    };
    let found = match oxploy_toml::of_branch(cx, service, project.organization_id).await? {
        Found::Read(listed) if listed.variables.is_empty() => Found::Nothing,
        found => found,
    };
    let filled = match (&found, draft) {
        (Found::Read(listed), None) if saved.is_empty() => {
            Some(listed.fill("", &databases::set_elsewhere(&managed)))
        }
        _ => None,
    };
    let unsaved = draft.is_some() || filled.is_some();
    let problem = draft.and_then(|draft| draft.problem.clone());
    let text = match (draft, filled) {
        (Some(draft), _) => draft.text.clone(),
        (None, Some(filled)) => filled,
        (None, None) => saved.to_owned(),
    };
    // The port the app listens on, inside its container for one that runs in Docker.
    let port = service
        .app_port()
        .map_or_else(|| format!("${{{PORT_VARIABLE}}}"), |port| port.to_string());
    let oxploy = FromOxploy::of(&db(cx), service).await?;
    let resolved = variables_with_port(service, &AppFiles::of(&service.app_name), &port, &managed, &oxploy);
    // Variables that come back to be fixed show their values.
    let fixing = problem.is_some();
    let revealed = signal(cx, move || fixing);
    let reveal = revealed.clone();
    let id = element_id(cx);
    let hint_id = element_id(cx);
    let form_id = element_id(cx);

    Ok(view! {
        <div class="flex flex-col gap-6">
        match &found {
            Found::Nothing => {}
            Found::Read(listed) => {
                listed_card(
                    service: service,
                    listed: listed,
                    gets: &resolved,
                    managed: &managed,
                    text: &text,
                    form_id: &form_id,
                )
            }
            Found::Unreadable(problem) => {
                settings_card(
                    title: FILE_NAME,
                    text: "What the repository says the app needs.",
                    <p class="text-sm text-destructive [overflow-wrap:anywhere]">
                        (format!("{FILE_NAME} could not be read: {problem}"))
                    </p>
                )
            }
        }
        settings_card(
            title: "Environment variables",
            text: "Passed to cargo while it builds and to the binary when it runs. The app reads the ones it needs.",
            <form id=(&form_id) method="post" action=(here) class="flex flex-col gap-4">
                field(
                    <div class="flex items-center justify-between gap-2">
                        field_label(attrs: attributes! { for=(&id) }, "Variables")
                        button(
                            variant: ButtonVariant::Ghost,
                            size: ButtonSize::Sm,
                            attrs: attributes! {
                                type="button"
                                @click=$(|_e: Event| reveal.toggle())
                            },
                            icon(data: iconify_icon!("lucide:eye"))
                            $(if revealed.get() { "Hide values" } else { "Show values" })
                        )
                    </div>
                    <div
                        :class=$(if revealed.get() {
                            "contents"
                        } else {
                            "contents [&_textarea:not(:focus)]:blur-[3px]"
                        })
                    >
                        textarea(
                            attrs: attributes! {
                                id=(&id)
                                name="variables"
                                class="min-h-64 font-mono leading-relaxed"
                                placeholder="DATABASE_URL=postgres://user:password@db:5432/shop\nRUST_LOG=info"
                                maxlength=(MAX_LEN.to_string())
                                spellcheck="false"
                                autocomplete="off"
                                autocapitalize="off"
                                wrap="off"
                                aria-describedby=(&hint_id)
                                aria-invalid=(problem.is_some().then_some("true"))
                            },
                            (&text)
                        )
                    </div>
                    if let Some(problem) = &problem {
                        field_error(attrs: attributes! { id=(&hint_id) }, (problem))
                    } else if unsaved {
                        field_description(
                            attrs: attributes! { id=(&hint_id) class="font-medium text-foreground" },
                            (format!("Filled in from {FILE_NAME}, and not saved yet: fill in the values, then save."))
                        )
                    } else {
                        field_description(
                            // The example is one long word, which would widen a phone's page.
                            attrs: attributes! { id=(&hint_id) class="[overflow-wrap:anywhere]" },
                            "One KEY=value per line, like a .env file; lines starting with # are comments. Values can use what oxploy and the Storage tab set, listed below, or a variable from an earlier line, as in DATABASE_URL=sqlite:${OXPLOY_STORAGE_DIR}/data.db."
                        )
                    }
                )
                <div class="flex items-center justify-between gap-4">
                    <span class="text-sm text-muted-foreground">(count) " saved"</span>
                    button(attrs: attributes! { type="submit" }, "Save variables")
                </div>
            </form>
        )
        available_card(service: service, managed: &managed, oxploy: &oxploy, resolved: &resolved)
        </div>
    })
}

/// The variables the repository's oxploy.toml lists, each with whether the app gets
/// it from the saved variables, in `gets`, and a button that adds the ones the editor's
/// `text` does not write yet to the editor, the form `form_id`, without saving.
#[component]
async fn listed_card(
    service: &Service,
    listed: &OxployToml,
    gets: &[(String, String)],
    managed: &[ManagedDatabase],
    text: &str,
    form_id: &str,
) -> Result<impl View> {
    let elsewhere = databases::set_elsewhere(managed);
    let elsewhere = elsewhere.as_slice();
    let gets = oxploy_toml::app_gets(service, gets);
    let rows: Vec<(&Declared, Status)> = listed
        .variables
        .iter()
        .map(|declared| (declared, declared.status(&gets, elsewhere)))
        .collect();
    let missing = rows
        .iter()
        .filter(|(declared, status)| declared.required && *status == Status::Unset)
        .count();
    let summary = match missing {
        0 => "Every variable it needs has a value saved.".to_owned(),
        1 => "1 variable it needs has no value saved yet.".to_owned(),
        missing => format!("{missing} variables it needs have no value saved yet."),
    };
    let to_add = listed.not_written(text, elsewhere).len();
    let add = match to_add {
        1 => "Add 1 variable below".to_owned(),
        to_add => format!("Add {to_add} variables below"),
    };
    let on = service.branch.as_deref().map(|branch| format!(", on {branch}")).unwrap_or_default();
    let about = format!(
        "The variables the app's {FILE_NAME} lists{on}. A deployment stops while one it needs has no value."
    );

    Ok(view! {
        settings_card(
            title: FILE_NAME,
            text: &about,
            <ul class="divide-y divide-border rounded-lg border border-border">
                #[key(declared.key.clone())]
                for (declared, status) in &rows {
                    <li class="flex items-start justify-between gap-4 px-4 py-2.5 text-sm">
                        <div class="flex min-w-0 flex-col gap-0.5">
                            <code class="font-mono font-medium break-all">(&declared.key)</code>
                            if let Some(description) = &declared.description {
                                <span class="text-xs text-muted-foreground">(description)</span>
                            }
                            if let Status::SetBy(by) = status {
                                <span class="text-xs text-muted-foreground">(format!("Set by {by}."))</span>
                            }
                        </div>
                        listed_status(required: declared.required, set: *status != Status::Unset)
                    </li>
                }
            </ul>
            <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
                <span class="text-sm text-muted-foreground">(summary)</span>
                if to_add > 0 {
                    button(
                        variant: ButtonVariant::Outline,
                        size: ButtonSize::Sm,
                        attrs: attributes! {
                            type="submit"
                            form=(form_id)
                            name="intent"
                            value=(FILL_INTENT)
                            title="Adds their lines to the variables below, without saving them"
                        },
                        icon(data: iconify_icon!("lucide:plus"))
                        (add)
                    )
                }
            </div>
        )
    })
}

/// Whether the app gets a variable oxploy.toml lists, as a pill.
#[component]
async fn listed_status(required: bool, set: bool) -> Result<impl View> {
    let (label, dot, text) = match (set, required) {
        (true, _) => ("Set", "bg-emerald-500", "text-muted-foreground"),
        (false, true) => ("Missing", "bg-destructive", "text-destructive"),
        (false, false) => ("Optional", "bg-muted-foreground/60", "text-muted-foreground"),
    };

    Ok(view! {
        <span class=(class!("inline-flex shrink-0 items-center gap-1.5 rounded-full border border-border px-2 py-0.5 text-xs whitespace-nowrap", text))>
            <span class=(class!("size-1.5 rounded-full", dot))></span>
            (label)
        </span>
    })
}

/// One variable the app gets.
struct Row {
    name: String,
    /// Its value, or `None` while it has none yet.
    value: Option<String>,
    /// Where it points, or why it has no value.
    note: Option<String>,
    /// Whether the value may be a secret, which stays blurred until shown.
    secret: bool,
    /// Text to copy into the variables above, such as a line that uses it.
    copies: Vec<String>,
}

/// Variables that come from one place.
struct Group {
    title: &'static str,
    text: &'static str,
    rows: Vec<Row>,
}

/// Every variable the app gets when it runs, grouped by where it comes from, with the
/// values it gets, in `resolved`: `${NAME}` filled in, as from the saved variables.
#[component]
async fn available_card(
    cx: &Cx,
    service: &Service,
    managed: &[ManagedDatabase],
    oxploy: &FromOxploy,
    resolved: &[(String, String)],
) -> Result<impl View> {
    let files = AppFiles::of(&service.app_name);
    let in_docker = service.runs_in_docker();
    let databases: Vec<(&str, &str)> = managed
        .iter()
        .filter_map(|database| Some((database.variable.as_deref()?, database.file.as_str())))
        .collect();
    let row = |name: &str, value: &str, note: Option<String>, secret: bool| Row {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        note,
        secret,
        copies: Vec::new(),
    };

    let yours: Vec<Row> = resolved
        .iter()
        .filter(|(name, _)| {
            ![MCP_TOKEN_VARIABLE, MCP_URL_VARIABLE, PUBLIC_URL_VARIABLE, EMAIL_URL_VARIABLE, EMAIL_TOKEN_VARIABLE, EMAIL_FROM_VARIABLE]
                .contains(&name.as_str())
                && !databases.iter().any(|(set, _)| set == name)
        })
        .map(|(name, value)| row(name, value, None, true))
        .collect();
    let mut by_oxploy = vec![
        Row {
            name: PORT_VARIABLE.to_owned(),
            value: service.app_port().map(|port| port.to_string()),
            note: Some(match (service.port, in_docker) {
                (Some(_), false) => "The port the app listens on at 127.0.0.1, which Caddy sends its traffic to.".to_owned(),
                (Some(published), true) => format!(
                    "The port the app listens on in its container, which oxploy publishes at 127.0.0.1:{published}, where Caddy sends its traffic."
                ),
                (None, _) => "Chosen at the first deploy.".to_owned(),
            }),
            secret: false,
            copies: Vec::new(),
        },
        row(
            STORAGE_VARIABLE,
            &files.storage().display().to_string(),
            Some("The folder for the app's data, which deploys and restarts keep.".to_owned()),
            false,
        ),
        row(
            MCP_URL_VARIABLE,
            &oxploy.mcp_url,
            Some(match in_docker {
                false => "Where this server's MCP answers, for an app that is an MCP client of its organization.".to_owned(),
                true => "Where this server's MCP answers, on 127.0.0.1, which a container does not reach yet.".to_owned(),
            }),
            false,
        ),
        Row {
            name: PUBLIC_URL_VARIABLE.to_owned(),
            value: oxploy.public_url.clone(),
            note: Some(match oxploy.public_url {
                Some(_) => "The address of the default domain, from the Domains tab. A change reaches the app when it restarts or deploys again.",
                None => "The address of the default domain, from the Domains tab, once the app has one. Until then the app does not get it, and a line that uses it gets it empty.",
            }.to_owned()),
            secret: false,
            copies: vec![format!("PUBLIC_URL=${{{PUBLIC_URL_VARIABLE}}}")],
        },
    ];
    if let Some((url, token, from)) = &oxploy.email {
        by_oxploy.push(row(
            EMAIL_URL_VARIABLE,
            url,
            Some("Where the app posts the email it sends, on 127.0.0.1, from the Email card of the Advanced tab.".to_owned()),
            false,
        ));
        by_oxploy.push(row(
            EMAIL_TOKEN_VARIABLE,
            token,
            Some("What the app sends as Authorization: Bearer <token> with each message.".to_owned()),
            true,
        ));
        by_oxploy.push(row(
            EMAIL_FROM_VARIABLE,
            from,
            Some("The mailbox the app sends as, and where answers come back.".to_owned()),
            false,
        ));
    }
    if in_docker {
        by_oxploy.insert(
            1,
            row(
                HOST_VARIABLE,
                "0.0.0.0",
                Some("Every address of the container, so the published port reaches the app. A line above can change it.".to_owned()),
                false,
            ),
        );
    }
    // The organization's tokens the app may use, which it gets only if its variables do.
    let tokens: Vec<Row> = oxploy
        .tokens
        .iter()
        .map(|(name, _)| Row {
            name: name.clone(),
            value: None,
            note: Some(
                "An MCP token of this organization, from the MCP page. The app gets it only from a line above that uses it, such as:"
                    .to_owned(),
            ),
            secret: true,
            copies: vec![format!("${{{name}}}"), format!("MCP_TOKEN=${{{name}}}")],
        })
        .collect();
    // Where the project's other apps answer, which the app gets only if its variables
    // use it.
    let apps: Vec<Row> = oxploy
        .apps
        .iter()
        .map(|app| Row {
            name: app.name.clone(),
            value: None,
            note: app.blocked.map(|blocked| match blocked {
                Blocked::Clashes => "Its variables take names that oxploy or an MCP token of this organization already use, so a line cannot use them.",
                Blocked::NativeFromContainer => "It runs natively, on 127.0.0.1, which this app's container does not reach yet.",
            }.to_owned()),
            secret: false,
            copies: match app.blocked {
                Some(_) => Vec::new(),
                None => app.variables.iter().map(|(name, _)| format!("${{{name}}}")).collect(),
            },
        })
        .collect();
    if let Some(token) = service.mcp_token_in_use() {
        by_oxploy.push(row(
            MCP_TOKEN_VARIABLE,
            token,
            Some("The token oxploy calls the app's MCP server with, from the MCP tab.".to_owned()),
            true,
        ));
    }
    let from_storage: Vec<Row> = resolved
        .iter()
        .filter_map(|(name, value)| {
            let (_, file) = databases.iter().find(|(set, _)| set == name)?;
            Some(row(name, value, Some(format!("The database {file}, in the Storage tab.")), false))
        })
        .collect();
    // A container gets none of them: its image sets its own.
    let from_server: Vec<Row> = match in_docker {
        false => system_env().map(|(name, value)| row(name, &value, None, false)).collect(),
        true => Vec::new(),
    };

    let mut groups = vec![
        Group {
            title: "Yours",
            text: "The variables above, with ${NAME} filled in.",
            rows: yours,
        },
        Group {
            title: "Set by oxploy",
            text: "",
            rows: by_oxploy,
        },
    ];
    if !from_storage.is_empty() {
        groups.push(Group {
            title: "From the Storage tab",
            text: "",
            rows: from_storage,
        });
    }
    if !apps.is_empty() {
        groups.push(Group {
            title: "Other apps in this project",
            text: "Their URL, host and port, which a line above can use. The app gets only the ones a line uses.",
            rows: apps,
        });
    }
    if !tokens.is_empty() {
        groups.push(Group {
            title: "MCP tokens it can use",
            text: "This organization's tokens made available to its apps, which a line above can use.",
            rows: tokens,
        });
    }
    if !in_docker {
        groups.push(Group {
            title: "From the server",
            text: "What programs need, from the environment oxploy runs in.",
            rows: from_server,
        });
    }
    let builds = match in_docker {
        false => "Builds get the same, except PORT and OXPLOY_STORAGE_DIR, which reach only the app and the script after the build. Builds also get CARGO_TARGET_DIR, the app's cargo cache, and a build script gets OXPLOY_OUTPUT_DIR, where it leaves the binary.",
        true => "The container gets only these, not the server's own, such as PATH, which its image sets. docker build gets none of them; the script after the build gets the same, in a container of the new image.",
    };
    let revealed = signal(cx, || false);
    let reveal = revealed.clone();

    Ok(view! {
        settings_card(
            title: "What the app gets",
            text: "Every variable the app gets when it runs, and where each comes from.",
            <div class="flex items-center justify-between gap-2">
                <p class="text-sm text-muted-foreground">"Values that may be secret stay blurred."</p>
                button(
                    variant: ButtonVariant::Ghost,
                    size: ButtonSize::Sm,
                    attrs: attributes! { type="button" @click=$(|_e: Event| reveal.toggle()) },
                    icon(data: iconify_icon!("lucide:eye"))
                    $(if revealed.get() { "Hide values" } else { "Show values" })
                )
            </div>
            <div
                :class=$(if revealed.get() {
                    "flex flex-col gap-5"
                } else {
                    "flex flex-col gap-5 [&_[data-secret]]:blur-[3px]"
                })
            >
                #[key(group.title)]
                for group in &groups {
                    <div class="flex flex-col gap-2">
                        <div class="flex flex-col">
                            <h3 class="text-sm font-medium">(group.title)</h3>
                            if !group.text.is_empty() {
                                <p class="text-xs text-muted-foreground">(group.text)</p>
                            }
                        </div>
                        if group.rows.is_empty() {
                            <p class="text-sm text-muted-foreground">"None yet."</p>
                        } else {
                            <ul class="divide-y divide-border rounded-lg border border-border">
                                // Two apps of a project can share a name, but not their
                                // variables.
                                #[key(row.copies.first().unwrap_or(&row.name).clone())]
                                for row in &group.rows {
                                    <li class="grid grid-cols-1 gap-x-4 gap-y-0.5 px-4 py-2.5 text-sm sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)]">
                                        <code class="font-mono font-medium break-all">(&row.name)</code>
                                        <div class="flex min-w-0 flex-col gap-0.5">
                                            match row.value.as_deref() {
                                                Some("") => {
                                                    <span class="text-muted-foreground italic">"Empty"</span>
                                                }
                                                Some(value) => {
                                                    <code
                                                        class="font-mono break-all text-muted-foreground"
                                                        data-secret=(row.secret.then_some(""))
                                                    >
                                                        (value)
                                                    </code>
                                                }
                                                None => {}
                                            }
                                            if let Some(note) = &row.note {
                                                <span class="text-xs text-muted-foreground">(note)</span>
                                            }
                                            if !row.copies.is_empty() {
                                                <div class="flex flex-wrap gap-1.5 pt-1">
                                                    #[key(text.clone())]
                                                    for text in &row.copies {
                                                        copy_text(text: text)
                                                    }
                                                </div>
                                            }
                                        </div>
                                    </li>
                                }
                            </ul>
                        }
                    </div>
                }
            </div>
            field_description(
                (builds)
            )
        )
    })
}
