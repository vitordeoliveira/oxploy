//! What members may do in the organizations they belong to.
//!
//! The super admin owns every organization and may do everything in each. A member is
//! given, for each organization, an [`Access`] to each [`Area`] of it, on the Users
//! page, and the panel checks it on every page and every action. Each action asks for
//! one level of one area: seeing a service asks [`Access::View`] of
//! [`Area::Projects`], deploying it [`Access::Operate`], and changing its settings
//! [`Access::Manage`]. A level allows everything the ones under it do. The pages about
//! the whole server stay the super admin's.

use toasty::Db;

use super::organization::Organization;
use super::project::now;
use super::user::{Role, User};

/// How much of an area a member may do, each level allowing what the ones before it do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, toasty::Embed)]
pub enum Access {
    /// Nothing of it shows.
    Nothing,
    /// It shows, as it is.
    View,
    /// Running what is there: deploying, restarting and stopping services, backing up
    /// their databases, sending test emails and choosing who gets a mailbox's copies.
    Operate,
    /// Making, changing and deleting.
    Manage,
}

impl Access {
    /// The name the Users page's form sends it by.
    pub fn key(self) -> &'static str {
        match self {
            Self::Nothing => "nothing",
            Self::View => "view",
            Self::Operate => "operate",
            Self::Manage => "manage",
        }
    }

    /// The level named `key`, as [`key`](Self::key) gives it.
    pub fn from_key(key: &str) -> Option<Access> {
        [Self::Nothing, Self::View, Self::Operate, Self::Manage]
            .into_iter()
            .find(|access| access.key() == key)
    }
}

/// A part of an organization, which a member is given an [`Access`] to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    /// Its projects and their services, with their deployments, logs, domains and
    /// storage.
    Projects,
    /// The environment variables of its services, which hold their secrets.
    Environment,
    /// Its email domains and their mailboxes.
    Email,
    /// The GitHub accounts it deploys from.
    Git,
    /// The tokens that reach its apps' MCP tools.
    Mcp,
    /// Its name and logo.
    Organization,
}

impl Area {
    pub const ALL: [Area; 6] = [
        Area::Projects,
        Area::Environment,
        Area::Email,
        Area::Git,
        Area::Mcp,
        Area::Organization,
    ];

    /// What the Users page calls it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Projects => "Projects and services",
            Self::Environment => "Environment variables",
            Self::Email => "Email",
            Self::Git => "Git",
            Self::Mcp => "MCP",
            Self::Organization => "Organization",
        }
    }

    /// The name the Users page's form sends it by.
    pub fn key(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Environment => "environment",
            Self::Email => "email",
            Self::Git => "git",
            Self::Mcp => "mcp",
            Self::Organization => "organization",
        }
    }

    /// The levels it can be given, each with what it allows, the first being none.
    pub fn levels(self) -> &'static [(Access, &'static str)] {
        match self {
            Self::Projects => &[
                (Access::Nothing, "None"),
                (Access::View, "View: status, logs, deployments and settings"),
                (Access::Operate, "Operate: also deploy, restart, stop and back up"),
                (Access::Manage, "Manage: also create, change and delete"),
            ],
            Self::Environment => &[(Access::Nothing, "None"), (Access::Manage, "See and edit")],
            Self::Email => &[
                (Access::Nothing, "None"),
                (Access::View, "View: domains, mailboxes and messages"),
                (Access::Operate, "Operate: also test emails and mailbox members"),
                (Access::Manage, "Manage: also domains, mailboxes and catch-alls"),
            ],
            Self::Git => &[
                (Access::Nothing, "None"),
                (Access::View, "View: the connected accounts"),
                (Access::Manage, "Manage: also connect and remove them"),
            ],
            Self::Mcp => &[
                (Access::Nothing, "None"),
                (Access::View, "View: the tokens and their tools"),
                (Access::Manage, "Manage: also make and revoke tokens, and pick their tools"),
            ],
            Self::Organization => &[(Access::Nothing, "None"), (Access::Manage, "Change its name and logo")],
        }
    }
}

/// What someone may do in one organization: an [`Access`] to each [`Area`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grants {
    pub projects: Access,
    pub environment: Access,
    pub email: Access,
    pub git: Access,
    pub mcp: Access,
    pub organization: Access,
}

impl Grants {
    /// Everything, as the super admin may.
    pub const ALL: Grants = Grants::each(Access::Manage);

    /// Nothing at all.
    pub const NONE: Grants = Grants::each(Access::Nothing);

    const fn each(access: Access) -> Grants {
        Grants {
            projects: access,
            environment: access,
            email: access,
            git: access,
            mcp: access,
            organization: access,
        }
    }

    /// What they may do in `area`.
    pub fn of(&self, area: Area) -> Access {
        match area {
            Area::Projects => self.projects,
            Area::Environment => self.environment,
            Area::Email => self.email,
            Area::Git => self.git,
            Area::Mcp => self.mcp,
            Area::Organization => self.organization,
        }
    }

    /// Gives them `access` to `area`, or the nearest level under it that the area has.
    pub fn set(&mut self, area: Area, access: Access) {
        let access = area
            .levels()
            .iter()
            .map(|(level, _)| *level)
            .filter(|level| *level <= access)
            .max()
            .unwrap_or(Access::Nothing);
        match area {
            Area::Projects => self.projects = access,
            Area::Environment => self.environment = access,
            Area::Email => self.email = access,
            Area::Git => self.git = access,
            Area::Mcp => self.mcp = access,
            Area::Organization => self.organization = access,
        }
    }

    /// Whether they may do `access` in `area`.
    pub fn allows(&self, area: Area, access: Access) -> bool {
        self.of(area) >= access
    }

    /// Whether they may do anything at all in the organization.
    pub fn any(&self) -> bool {
        *self != Grants::NONE
    }

    /// What `user` may do in `organization`: everything for the super admin and for
    /// its owner, and what their membership says for a member.
    pub async fn of_user(db: &Db, user: &User, organization: &Organization) -> toasty::Result<Grants> {
        if user.role == Role::SuperAdmin || organization.owner_id == user.id {
            return Ok(Grants::ALL);
        }
        let membership = Membership::find(db, user.id, organization.id).await?;
        Ok(membership.map_or(Grants::NONE, |membership| membership.grants()))
    }
}

/// A member's place in an organization: what they may do in each of its areas. There
/// is none while they may do nothing there.
#[derive(Debug, toasty::Model)]
pub struct Membership {
    #[key]
    #[auto]
    pub id: u64,

    #[index]
    pub user_id: u64,

    #[index]
    pub organization_id: u64,

    pub projects: Access,
    pub environment: Access,
    pub email: Access,
    pub git: Access,
    pub mcp: Access,
    pub organization: Access,

    /// When it was given, in seconds since the Unix epoch.
    pub created_at: i64,
}

impl Membership {
    /// What it allows.
    pub fn grants(&self) -> Grants {
        Grants {
            projects: self.projects,
            environment: self.environment,
            email: self.email,
            git: self.git,
            mcp: self.mcp,
            organization: self.organization,
        }
    }

    /// The membership of the user of `user_id` in the organization of
    /// `organization_id`.
    pub async fn find(db: &Db, user_id: u64, organization_id: u64) -> toasty::Result<Option<Membership>> {
        let memberships = Membership::filter_by_user_id(user_id)
            .exec(&mut db.clone())
            .await?;
        Ok(memberships
            .into_iter()
            .find(|membership| membership.organization_id == organization_id))
    }

    /// Every membership of the user of `user_id`.
    pub async fn of_user(db: &Db, user_id: u64) -> toasty::Result<Vec<Membership>> {
        Membership::filter_by_user_id(user_id)
            .exec(&mut db.clone())
            .await
    }

    /// Gives the user of `user_id` `grants` in the organization of `organization_id`,
    /// in place of what they had there. Nothing at all takes them out of it.
    pub async fn set(db: &Db, user_id: u64, organization_id: u64, grants: Grants) -> toasty::Result<()> {
        let mut conn = db.clone();
        let existing = Membership::find(db, user_id, organization_id).await?;
        match (existing, grants.any()) {
            (Some(membership), false) => {
                Membership::filter_by_id(membership.id)
                    .delete()
                    .exec(&mut conn)
                    .await?;
            }
            (Some(mut membership), true) => {
                membership
                    .update()
                    .projects(grants.projects)
                    .environment(grants.environment)
                    .email(grants.email)
                    .git(grants.git)
                    .mcp(grants.mcp)
                    .organization(grants.organization)
                    .exec(&mut conn)
                    .await?;
            }
            (None, true) => {
                toasty::create!(Membership {
                    user_id,
                    organization_id,
                    projects: grants.projects,
                    environment: grants.environment,
                    email: grants.email,
                    git: grants.git,
                    mcp: grants.mcp,
                    organization: grants.organization,
                    created_at: now(),
                })
                .exec(&mut conn)
                .await?;
            }
            (None, false) => {}
        }
        Ok(())
    }

    /// Deletes every membership of the user of `user_id`, as when they are deleted.
    pub async fn remove_all_of_user(db: &Db, user_id: u64) -> toasty::Result<()> {
        Membership::filter_by_user_id(user_id)
            .delete()
            .exec(&mut db.clone())
            .await
    }

    /// Deletes every membership in the organization of `organization_id`, as when it is
    /// deleted.
    pub async fn remove_all_in(db: &Db, organization_id: u64) -> toasty::Result<()> {
        Membership::filter_by_organization_id(organization_id)
            .delete()
            .exec(&mut db.clone())
            .await
    }
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;
    use crate::features::organization::OrganizationDetails;
    use crate::features::user::{NewMember, NewUser};

    #[tokio::test]
    async fn a_member_reaches_only_the_organizations_they_are_given() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let admin = NewUser {
            first_name: "Vitor",
            last_name: "Oliveira",
            email: "admin@example.com",
            password: "a long password",
        };
        assert!(User::create_super_admin(&cx, admin).await.unwrap());
        let mut admin = User::filter_by_email("admin@example.com")
            .first()
            .exec(&mut db.clone())
            .await
            .unwrap()
            .unwrap();
        let first = Organization::default_for(&cx, &mut admin).await.unwrap().unwrap();
        let details = OrganizationDetails { name: "Second", logo_url: "" };
        let second = Organization::add(&cx, &admin, &details).await.unwrap().unwrap();
        let ana = NewMember {
            first_name: "Ana",
            last_name: "Silva",
            email: "ana@example.com",
            inbox: true,
        };
        let (ana, _) = User::add(&cx, &ana).await.unwrap().unwrap();
        assert!(!ana.reaches_workspace(db).await.unwrap());
        assert!(Organization::reachable_by(&cx, &ana).await.unwrap().is_empty());

        let mut grants = Grants::NONE;
        grants.set(Area::Email, Access::Operate);
        Membership::set(db, ana.id, second.id, grants).await.unwrap();
        assert!(ana.reaches_workspace(db).await.unwrap());
        let reachable = Organization::reachable_by(&cx, &ana).await.unwrap();
        assert_eq!(reachable.iter().map(|organization| organization.id).collect::<Vec<_>>(), [second.id]);
        assert_eq!(Grants::of_user(db, &ana, &second).await.unwrap(), grants);
        assert_eq!(Grants::of_user(db, &ana, &first).await.unwrap(), Grants::NONE);
        assert_eq!(Grants::of_user(db, &admin, &first).await.unwrap(), Grants::ALL);
        let mut ana = ana;
        assert_eq!(Organization::default_for(&cx, &mut ana).await.unwrap().unwrap().id, second.id);

        // Changed in place, and nothing at all takes her out.
        grants.set(Area::Projects, Access::View);
        Membership::set(db, ana.id, second.id, grants).await.unwrap();
        assert_eq!(Membership::of_user(db, ana.id).await.unwrap().len(), 1);
        Membership::set(db, ana.id, second.id, Grants::NONE).await.unwrap();
        assert!(Membership::of_user(db, ana.id).await.unwrap().is_empty());
        assert!(!ana.reaches_workspace(db).await.unwrap());

        // Deleting the organization, or her, takes her memberships with it.
        Membership::set(db, ana.id, second.id, grants).await.unwrap();
        Membership::set(db, ana.id, first.id, grants).await.unwrap();
        assert!(second.remove(&cx, &mut admin).await.unwrap());
        assert_eq!(Membership::of_user(db, ana.id).await.unwrap().len(), 1);
        let ana_id = ana.id;
        assert!(ana.remove(&cx).await.unwrap());
        assert!(Membership::of_user(db, ana_id).await.unwrap().is_empty());
    }

    #[test]
    fn a_level_allows_the_ones_under_it() {
        let mut grants = Grants::NONE;
        assert!(!grants.any());
        grants.set(Area::Projects, Access::Operate);
        assert!(grants.allows(Area::Projects, Access::View));
        assert!(grants.allows(Area::Projects, Access::Operate));
        assert!(!grants.allows(Area::Projects, Access::Manage));
        assert!(!grants.allows(Area::Email, Access::View));
        assert!(grants.any());

        // An area without the level gets the nearest one under it.
        grants.set(Area::Git, Access::Operate);
        assert_eq!(grants.of(Area::Git), Access::View);
        grants.set(Area::Environment, Access::View);
        assert_eq!(grants.of(Area::Environment), Access::Nothing);
        assert_eq!(Access::from_key("operate"), Some(Access::Operate));
        assert_eq!(Access::from_key("all"), None);
    }
}
