//! Organizations, which group a user's projects, stored in the database.

use topcoat::{Result, context::Cx};

use super::email::EmailDomain;
use super::github::GithubApp;
use super::mcp::McpToken;
use super::permission::Membership;
use super::project::Project;
use super::user::User;
use crate::db::db;

/// A group of projects owned by one user.
#[derive(Debug, toasty::Model)]
pub struct Organization {
    #[key]
    #[auto]
    pub id: u64,

    pub name: String,

    /// An `http` or `https` image URL shown beside the name.
    pub logo_url: Option<String>,

    #[index]
    pub owner_id: u64,
}

/// The name of the organization created for a user who has none.
const FIRST_ORGANIZATION_NAME: &str = "My Organization";

/// The most characters an organization name may have.
pub const MAX_NAME_LEN: usize = 64;

/// The most characters a logo URL may have.
pub const MAX_LOGO_URL_LEN: usize = 2048;

/// An organization's editable details, as the user typed them.
pub struct OrganizationDetails<'a> {
    pub name: &'a str,
    pub logo_url: &'a str,
}

impl OrganizationDetails<'_> {
    /// Returns the trimmed name and logo URL, or `None` if either is invalid. An empty
    /// logo URL means no logo.
    fn normalize(&self) -> Option<(String, Option<String>)> {
        let name = self.name.trim();
        let logo_url = self.logo_url.trim();
        let valid_name = !name.is_empty() && name.chars().count() <= MAX_NAME_LEN;
        let valid_logo_url = logo_url.is_empty()
            || (logo_url.len() <= MAX_LOGO_URL_LEN
                && (logo_url.starts_with("https://") || logo_url.starts_with("http://")));
        (valid_name && valid_logo_url).then(|| {
            let logo_url = (!logo_url.is_empty()).then(|| logo_url.to_owned());
            (name.to_owned(), logo_url)
        })
    }
}

impl Organization {
    /// Returns the organizations `owner` owns, oldest first.
    pub async fn owned_by(cx: &Cx, owner: &User) -> Result<Vec<Organization>> {
        let organizations = Organization::filter_by_owner_id(owner.id)
            .order_by(Organization::fields().id().asc())
            .exec(&mut db(cx))
            .await?;
        Ok(organizations)
    }

    /// Returns the organizations `user` works in, oldest first: the ones they own, as
    /// the super admin does, or the ones they are a member of.
    pub async fn reachable_by(cx: &Cx, user: &User) -> Result<Vec<Organization>> {
        if user.is_super_admin() {
            return Self::owned_by(cx, user).await;
        }
        let mut organizations = Vec::new();
        for membership in Membership::of_user(&db(cx), user.id).await? {
            if !membership.grants().any() {
                continue;
            }
            if let Some(organization) = Organization::filter_by_id(membership.organization_id)
                .first()
                .exec(&mut db(cx))
                .await?
            {
                organizations.push(organization);
            }
        }
        organizations.sort_by_key(|organization| organization.id);
        Ok(organizations)
    }

    /// Returns the organization with this ID if `user` works in it.
    pub async fn find_reachable(cx: &Cx, user: &User, id: u64) -> Result<Option<Organization>> {
        let organizations = Self::reachable_by(cx, user).await?;
        Ok(organizations.into_iter().find(|organization| organization.id == id))
    }

    /// Every organization on the server, oldest first.
    pub async fn every(db: &toasty::Db) -> toasty::Result<Vec<Organization>> {
        Organization::all()
            .order_by(Organization::fields().id().asc())
            .exec(&mut db.clone())
            .await
    }

    /// Returns the organization with this ID if `owner` owns it.
    pub async fn find_owned(cx: &Cx, owner: &User, id: u64) -> Result<Option<Organization>> {
        let organization = Organization::filter_by_id(id)
            .first()
            .exec(&mut db(cx))
            .await?;
        Ok(organization.filter(|organization| organization.owner_id == owner.id))
    }

    /// Returns the organization `user` opens after signing in, or `None` for a member
    /// given nothing to do in any. The super admin, when they have no organization, gets
    /// one, which becomes their default.
    pub async fn default_for(cx: &Cx, user: &mut User) -> Result<Option<Organization>> {
        let mut organizations = Self::reachable_by(cx, user).await?;
        if !user.is_super_admin() && organizations.is_empty() {
            return Ok(None);
        }
        if organizations.is_empty() {
            let details = OrganizationDetails {
                name: FIRST_ORGANIZATION_NAME,
                logo_url: "",
            };
            let organization = Self::add(cx, user, &details)
                .await?
                .expect("the name is valid");
            user.set_default_organization(cx, organization.id).await?;
            return Ok(Some(organization));
        }

        let default = organizations
            .iter()
            .position(|organization| Some(organization.id) == user.default_organization_id)
            .unwrap_or(0);
        Ok(Some(organizations.swap_remove(default)))
    }

    /// Creates an organization owned by `owner`. Returns `None`, creating nothing, if
    /// the details are invalid.
    pub async fn add(
        cx: &Cx,
        owner: &User,
        details: &OrganizationDetails<'_>,
    ) -> Result<Option<Organization>> {
        let Some((name, logo_url)) = details.normalize() else {
            return Ok(None);
        };
        let organization = toasty::create!(Organization {
            name,
            logo_url,
            owner_id: owner.id,
        })
        .exec(&mut db(cx))
        .await?;
        Ok(Some(organization))
    }

    /// Replaces the name and logo. Returns `false`, changing nothing, if the details are
    /// invalid.
    pub async fn edit(&mut self, cx: &Cx, details: &OrganizationDetails<'_>) -> Result<bool> {
        let Some((name, logo_url)) = details.normalize() else {
            return Ok(false);
        };
        self.update()
            .name(name)
            .logo_url(logo_url)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Deletes the organization with its projects, GitHub Apps and email domains. Returns `false`, deleting nothing, if
    /// it is the owner's last one, since a user always has at least one.
    ///
    /// When it was the owner's default, their oldest remaining organization takes over.
    pub async fn remove(self, cx: &Cx, owner: &mut User) -> Result<bool> {
        let remaining: Vec<_> = Self::owned_by(cx, owner)
            .await?
            .into_iter()
            .filter(|organization| organization.id != self.id)
            .collect();
        let Some(oldest) = remaining.first() else {
            return Ok(false);
        };

        if owner.default_organization_id == Some(self.id) {
            owner.set_default_organization(cx, oldest.id).await?;
        }
        Project::remove_all_in(cx, self.id).await?;
        GithubApp::remove_all_in(cx, self.id).await?;
        EmailDomain::remove_all(&db(cx), self.id).await?;
        Membership::remove_all_in(&db(cx), self.id).await?;
        McpToken::remove_all_in(cx, self.id).await?;
        Organization::filter_by_id(self.id)
            .delete()
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }
}
