//! The domain's tabs other than Mailboxes, one URL segment each.

use topcoat::{
    Result,
    context::Cx,
    router::{module_param, page, path_param},
    view::{View, view},
};

use super::{DomainTab, domain_view};

module_param!(pub tab: DomainTab, error = not_found);

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let tab = *path_param::<Tab>(cx)?;
    Ok(view! { domain_view(tab: tab) })
}
