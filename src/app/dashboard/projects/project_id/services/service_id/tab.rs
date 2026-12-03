//! The service's tabs other than General, one URL segment each.

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    router::{
        StatusCode,
        content::Form,
        error::{not_found, see_other},
        module_param, page, path_param,
    },
    view::{View, view},
};

use super::variables::{Draft, FILL_INTENT};
use crate::features::databases::{self, ManagedDatabase};
use crate::features::oxploy_toml::{self, Found};
use super::{ServiceTab, current_service, service_view};
use crate::app::dashboard::require_access;
use crate::features::permission::{Access, Area};

module_param!(pub tab: ServiceTab, error = not_found);

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let tab = *path_param::<Tab>(cx)?;
    Ok(view! { service_view(tab: tab) })
}

/// The form on the Environment tab.
#[derive(Deserialize)]
struct VariablesForm {
    #[serde(default)]
    variables: String,
    /// [`FILL_INTENT`] to add the variables oxploy.toml lists to the editor, without
    /// saving; anything else saves.
    #[serde(default)]
    intent: String,
}

/// Saves the Environment tab's variables, or shows them again with what is wrong. Or,
/// from the button of oxploy.toml, shows them again with the variables it lists that
/// they do not write yet, to fill in, without saving.
#[page(POST)]
async fn save(cx: &Cx, Form(form): Form<VariablesForm>) -> Result<impl View> {
    let tab = *path_param::<Tab>(cx)?;
    if tab != ServiceTab::Environment {
        return Err(not_found().into());
    }
    // The variables hold the app's secrets, which are an area of their own.
    require_access(cx, Area::Environment, Access::Manage).await?;
    let (project, mut service) = current_service(cx, Access::View).await?;
    let (status, draft) = if form.intent == FILL_INTENT {
        let text = form.variables.replace("\r\n", "\n");
        let text = match oxploy_toml::of_branch(cx, &service, project.organization_id).await? {
            Found::Read(listed) => {
                let managed = ManagedDatabase::of_service(cx, service.id).await?;
                listed.fill(&text, &databases::set_elsewhere(&managed))
            }
            Found::Nothing | Found::Unreadable(_) => text,
        };
        (StatusCode::OK, Draft { text, problem: None })
    } else {
        let problem = match service.set_environment(cx, &form.variables).await? {
            Ok(()) => return Err(see_other(tab.url(cx, &project, &service)).into()),
            Err(problem) => problem.to_string(),
        };
        let draft = Draft {
            text: form.variables,
            problem: Some(problem),
        };
        (StatusCode::UNPROCESSABLE_ENTITY, draft)
    };

    Ok(view! {
        (status)
        service_view(tab: tab, draft: Some(&draft))
    })
}
