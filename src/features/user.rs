//! The people who can sign in to the panel, stored in the database.
//!
//! The super admin creates the server's first user during setup, and adds the others.
//! Someone added gets a temporary password, which the super admin hands over and which
//! works for [`TEMPORARY_PASSWORD_DAYS`]. They choose their own password when they first
//! sign in, before they reach anything else.
//!
//! Someone whose email is a mailbox of this server reads what it receives in the panel,
//! their inbox, unless the super admin turned that off.

use std::sync::LazyLock;

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use toasty::Db;
use tokio::sync::Mutex;
use topcoat::{Result, context::Cx};

use super::email::Mailbox;
use super::permission::Membership;
use super::project::now;
use super::session::UserSession;
use crate::db::db;

/// A person who can sign in to the panel.
#[derive(Debug, toasty::Model)]
pub struct User {
    #[key]
    #[auto]
    pub id: u64,

    pub first_name: String,

    pub last_name: String,

    /// Stored trimmed and lowercased, so it matches however the user types it.
    #[unique]
    pub email: String,

    /// The Argon2 hash of the password, as a PHC string.
    pub password_hash: String,

    pub role: Role,

    /// The organization to open after signing in. See
    /// [`Organization::default_for`](super::organization::Organization::default_for).
    pub default_organization_id: Option<u64>,

    /// When the user was added, in seconds since the Unix epoch. `None` for a super
    /// admin created before oxploy kept it.
    pub created_at: Option<i64>,

    /// While the password is a temporary one, when it stops working, in seconds since
    /// the Unix epoch. `None` once the user chose their own.
    pub temporary_password_expires_at: Option<i64>,

    /// Whether they read their inbox in the panel: what the mailbox at their email
    /// receives, when this server has one. `None`, as for someone added before it could
    /// be turned off, is yes.
    pub inbox: Option<bool>,
}

/// What a [`User`] is allowed to do.
#[derive(Debug, PartialEq, Eq, toasty::Embed)]
pub enum Role {
    /// Owns the server. The first user created during setup.
    SuperAdmin,
    /// Someone the super admin added, who reaches nothing of the panel yet.
    Member,
}

/// The fewest characters a password may have.
pub const MIN_PASSWORD_LEN: usize = 8;

/// How many days a temporary password works.
pub const TEMPORARY_PASSWORD_DAYS: i64 = 7;

/// The characters of a temporary password: lowercase, so it is easy to type on a
/// phone, and without the ones that look alike, such as 1 and l.
const TEMPORARY_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";

/// How many characters a temporary password has, in groups of four.
const TEMPORARY_LEN: usize = 16;

/// The details of a user to create.
pub struct NewUser<'a> {
    pub first_name: &'a str,
    pub last_name: &'a str,
    pub email: &'a str,
    pub password: &'a str,
}

/// The details of a user the super admin adds, who gets a temporary password.
pub struct NewMember<'a> {
    pub first_name: &'a str,
    pub last_name: &'a str,
    pub email: &'a str,
    /// Whether they read their inbox in the panel.
    pub inbox: bool,
}

/// Why a user was not added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddError {
    FirstName,
    LastName,
    Email,
    /// The part before the `@` cannot start an address at a domain of this server.
    LocalPart,
    /// Another user has the email.
    Taken,
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FirstName => "First name is required",
            Self::LastName => "Last name is required",
            Self::Email => "Enter a valid email",
            Self::LocalPart => "Use letters, digits, and . _ - or +, such as ana.silva",
            Self::Taken => "Another user has this email",
        })
    }
}

/// What came of signing in with an email and a password.
#[derive(Debug)]
pub enum SignIn {
    /// They match this user.
    Accepted(User),
    /// They match a user whose temporary password stopped working.
    Expired,
    /// The email or the password is wrong.
    Refused,
}

/// Serializes setups, so two people finishing it at once cannot both become the super
/// admin.
static SETUP: Mutex<()> = Mutex::const_new(());

impl User {
    /// Returns whether the server has its super admin, which means setup is done.
    pub async fn super_admin_exists(cx: &Cx) -> Result<bool> {
        Ok(Self::super_admin_exists_in(&db(cx)).await?)
    }

    /// Like [`super_admin_exists`](Self::super_admin_exists), for work done outside a
    /// request.
    pub async fn super_admin_exists_in(db: &Db) -> toasty::Result<bool> {
        let super_admin = User::filter(User::fields().role().eq(Role::SuperAdmin))
            .first()
            .exec(&mut db.clone())
            .await?;
        Ok(super_admin.is_some())
    }

    /// Creates the super admin. Returns `false`, creating nothing, if the server
    /// already has one.
    pub async fn create_super_admin(cx: &Cx, new: NewUser<'_>) -> Result<bool> {
        let _setup = SETUP.lock().await;
        if Self::super_admin_exists(cx).await? {
            return Ok(false);
        }

        let password_hash = hash_password(new.password.to_owned()).await?;
        toasty::create!(User {
            first_name: new.first_name.trim(),
            last_name: new.last_name.trim(),
            email: new.email.trim().to_lowercase(),
            password_hash,
            role: Role::SuperAdmin,
            created_at: Some(now()),
        })
        .exec(&mut db(cx))
        .await?;
        Ok(true)
    }

    /// Returns every user, oldest first.
    pub async fn list(cx: &Cx) -> Result<Vec<User>> {
        let users = User::all()
            .order_by(User::fields().id().asc())
            .exec(&mut db(cx))
            .await?;
        Ok(users)
    }

    /// Returns the user with this ID.
    pub async fn find(cx: &Cx, id: u64) -> Result<Option<User>> {
        Ok(User::filter_by_id(id).first().exec(&mut db(cx)).await?)
    }

    /// Adds a member with a new temporary password, and returns them with the password,
    /// which only its hash is kept of. Returns what is wrong instead, adding nobody.
    pub async fn add(cx: &Cx, new: &NewMember<'_>) -> Result<std::result::Result<(User, String), AddError>> {
        let first_name = new.first_name.trim();
        let last_name = new.last_name.trim();
        let email = new.email.trim().to_lowercase();
        if first_name.is_empty() {
            return Ok(Err(AddError::FirstName));
        }
        if last_name.is_empty() {
            return Ok(Err(AddError::LastName));
        }
        if !looks_like_email(&email) {
            return Ok(Err(AddError::Email));
        }
        let mut db = db(cx);
        if User::filter_by_email(&email).first().exec(&mut db).await?.is_some() {
            return Ok(Err(AddError::Taken));
        }

        let password = temporary_password();
        let password_hash = hash_password(password.clone()).await?;
        let created_at = now();
        let user = toasty::create!(User {
            first_name,
            last_name,
            email,
            password_hash,
            role: Role::Member,
            created_at: Some(created_at),
            temporary_password_expires_at: Some(created_at + TEMPORARY_PASSWORD_DAYS * 86_400),
            inbox: Some(new.inbox),
        })
        .exec(&mut db)
        .await?;
        Ok(Ok((user, password)))
    }

    /// Checks an email and a password, as typed in the sign-in form.
    pub async fn authenticate(cx: &Cx, email: &str, password: &str) -> Result<SignIn> {
        let email = email.trim().to_lowercase();
        let user = User::filter_by_email(&email)
            .first()
            .exec(&mut db(cx))
            .await?;
        let hash = user.as_ref().map(|user| user.password_hash.clone());
        let matches = verify_password(hash, password.to_owned()).await?;
        Ok(match user.filter(|_| matches) {
            None => SignIn::Refused,
            Some(user) if user.temporary_password_expired() => SignIn::Expired,
            Some(user) => SignIn::Accepted(user),
        })
    }

    /// Whether the user signed in with a temporary password, and has to choose their
    /// own before reaching anything else.
    pub fn has_temporary_password(&self) -> bool {
        self.temporary_password_expires_at.is_some()
    }

    /// Whether the user's temporary password stopped working.
    pub fn temporary_password_expired(&self) -> bool {
        self.temporary_password_expires_at
            .is_some_and(|expires_at| expires_at <= now())
    }

    /// Whether the user owns the server, and so every organization and the pages about
    /// the whole server.
    pub fn is_super_admin(&self) -> bool {
        self.role == Role::SuperAdmin
    }

    /// Whether the user reaches an organization's pages: the super admin always, and a
    /// member once given something to do in one. Anyone else reaches at most their
    /// inbox.
    pub async fn reaches_workspace(&self, db: &Db) -> toasty::Result<bool> {
        if self.is_super_admin() {
            return Ok(true);
        }
        let memberships = Membership::of_user(db, self.id).await?;
        Ok(memberships.iter().any(|membership| membership.grants().any()))
    }

    /// Whether they read their inbox in the panel, once their email is a mailbox here.
    pub fn reads_inbox(&self) -> bool {
        self.inbox != Some(false)
    }

    /// The mailbox at their email, whose email they read in the panel, or `None` when
    /// this server has none or they do not read it.
    pub async fn inbox(&self, db: &Db) -> toasty::Result<Option<Mailbox>> {
        if !self.reads_inbox() {
            return Ok(None);
        }
        Mailbox::filter_by_address(&self.email)
            .first()
            .exec(&mut db.clone())
            .await
    }

    /// Lets them read their inbox in the panel, or keeps them out of it.
    pub async fn set_inbox(&mut self, cx: &Cx, on: bool) -> Result<()> {
        self.update().inbox(Some(on)).exec(&mut db(cx)).await?;
        Ok(())
    }

    /// Replaces the temporary password with `password`, which the user chose. Returns
    /// `false`, changing nothing, when it is the temporary password itself.
    pub async fn choose_password(&mut self, cx: &Cx, password: &str) -> Result<bool> {
        if verify_password(Some(self.password_hash.clone()), password.to_owned()).await? {
            return Ok(false);
        }
        let password_hash = hash_password(password.to_owned()).await?;
        self.update()
            .password_hash(password_hash)
            .temporary_password_expires_at(None)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Gives a member a new temporary password, for when they forgot theirs or let the
    /// last one expire, and signs them out everywhere. Returns the password, which only
    /// its hash is kept of.
    pub async fn reset_password(&mut self, cx: &Cx) -> Result<String> {
        let password = temporary_password();
        let password_hash = hash_password(password.clone()).await?;
        let mut db = db(cx);
        self.update()
            .password_hash(password_hash)
            .temporary_password_expires_at(Some(now() + TEMPORARY_PASSWORD_DAYS * 86_400))
            .exec(&mut db)
            .await?;
        UserSession::end_all_of(&mut db, self.id).await?;
        Ok(password)
    }

    /// Deletes a member and signs them out everywhere. Returns `false`, deleting
    /// nothing, for the super admin.
    pub async fn remove(self, cx: &Cx) -> Result<bool> {
        if self.role == Role::SuperAdmin {
            return Ok(false);
        }
        let mut db = db(cx);
        UserSession::end_all_of(&mut db, self.id).await?;
        Membership::remove_all_of_user(&db, self.id).await?;
        User::filter_by_id(self.id).delete().exec(&mut db).await?;
        Ok(true)
    }

    /// Makes `organization_id` the organization this user opens after signing in.
    pub async fn set_default_organization(&mut self, cx: &Cx, organization_id: u64) -> Result<()> {
        self.update()
            .default_organization_id(Some(organization_id))
            .exec(&mut db(cx))
            .await?;
        Ok(())
    }
}

/// Catches typos such as a missing `@` or domain. It does not prove the address exists.
pub fn looks_like_email(email: &str) -> bool {
    email.split_once('@').is_some_and(|(user, domain)| {
        !user.is_empty()
            && !domain.contains('@')
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && !email.contains(char::is_whitespace)
    })
}

/// A new temporary password, such as `k7qm-2xrp-h9tc-4bnw`.
fn temporary_password() -> String {
    let mut bytes = [0; TEMPORARY_LEN];
    getrandom::fill(&mut bytes).expect("the system provides random bytes");
    let characters: Vec<char> = bytes
        .iter()
        .map(|byte| char::from(TEMPORARY_ALPHABET[usize::from(*byte) % TEMPORARY_ALPHABET.len()]))
        .collect();
    characters
        .chunks(4)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// Hashes `password` with a random salt. Argon2 is slow on purpose, so it runs on a
/// blocking thread instead of an async worker.
async fn hash_password(password: String) -> Result<String> {
    let hash = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
    })
    .await??;
    Ok(hash)
}

/// Checks `password` against `hash`. Without a hash, it checks against a throwaway one
/// and fails, so an unknown email takes as long to reject as a wrong password.
async fn verify_password(hash: Option<String>, password: String) -> Result<bool> {
    static UNKNOWN_USER: LazyLock<String> = LazyLock::new(|| {
        Argon2::default()
            .hash_password(b"no user has this password")
            .expect("hashing a constant password succeeds")
            .to_string()
    });

    let matches = tokio::task::spawn_blocking(move || {
        let known = hash.is_some();
        let hash = hash.unwrap_or_else(|| UNKNOWN_USER.clone());
        let matches = PasswordHash::new(&hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        });
        known && matches
    })
    .await?;
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;
    use crate::features::organization::Organization;

    fn member<'a>(first_name: &'a str, last_name: &'a str, email: &'a str) -> NewMember<'a> {
        NewMember {
            first_name,
            last_name,
            email,
            inbox: true,
        }
    }

    async fn sign_in(cx: &Cx, email: &str, password: &str) -> SignIn {
        User::authenticate(cx, email, password).await.unwrap()
    }

    async fn sessions_of(db: &Db, user_id: u64) -> usize {
        UserSession::filter_by_user_id(user_id)
            .exec(&mut db.clone())
            .await
            .unwrap()
            .len()
    }

    async fn open_session(db: &Db, user_id: u64, token: u8) {
        toasty::create!(UserSession {
            token_hash: vec![token],
            user_id,
            expires_at: i64::MAX,
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_member_reads_the_mailbox_at_their_email_unless_turned_off() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let db = &test.db;
        let (mut ana, _) = User::add(&cx, &member("Ana", "Silva", "ana@example.com")).await.unwrap().unwrap();
        assert!(ana.reads_inbox());
        assert!(ana.inbox(db).await.unwrap().is_none(), "no mailbox at ana@example.com yet");

        let domain = crate::features::email::EmailDomain::add(db, 1, "example.com")
            .await
            .unwrap()
            .unwrap();
        Mailbox::add(db, 1, domain.id, "ana").await.unwrap().unwrap();
        assert_eq!(ana.inbox(db).await.unwrap().unwrap().address, "ana@example.com");

        ana.set_inbox(&cx, false).await.unwrap();
        let ana = User::find(&cx, ana.id).await.unwrap().unwrap();
        assert!(!ana.reads_inbox() && ana.inbox(db).await.unwrap().is_none());

        let bia = NewMember {
            inbox: false,
            ..member("Bia", "Souza", "bia@example.com")
        };
        let (bia, _) = User::add(&cx, &bia).await.unwrap().unwrap();
        assert!(!bia.reads_inbox());
    }

    #[tokio::test]
    async fn adds_members_who_choose_their_own_password() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();

        for (new, problem) in [
            (member(" ", "Silva", "ana@example.com"), AddError::FirstName),
            (member("Ana", "", "ana@example.com"), AddError::LastName),
            (member("Ana", "Silva", "ana.example.com"), AddError::Email),
        ] {
            assert_eq!(User::add(&cx, &new).await.unwrap().unwrap_err(), problem);
        }
        let (user, password) = User::add(&cx, &member(" Ana ", "Silva", " Ana@Example.com "))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((user.first_name.as_str(), user.email.as_str()), ("Ana", "ana@example.com"));
        assert_eq!(user.role, Role::Member);
        assert!(user.has_temporary_password() && !user.is_super_admin());
        assert_eq!(password.len(), 19);
        assert!(password.split('-').all(|group| group.len() == 4
            && group.bytes().all(|byte| TEMPORARY_ALPHABET.contains(&byte))));
        let taken = User::add(&cx, &member("Ana", "Costa", "ANA@example.com")).await.unwrap();
        assert_eq!(taken.unwrap_err(), AddError::Taken);

        assert!(matches!(sign_in(&cx, "ana@example.com", "wrong password").await, SignIn::Refused));
        let SignIn::Accepted(mut user) = sign_in(&cx, "ANA@example.com", &password).await else {
            panic!("the temporary password signs in");
        };
        // The temporary password is not a password of their own.
        assert!(!user.choose_password(&cx, &password).await.unwrap());
        assert!(user.has_temporary_password());
        assert!(user.choose_password(&cx, "my own password").await.unwrap());
        assert!(!user.has_temporary_password());
        assert!(matches!(sign_in(&cx, "ana@example.com", &password).await, SignIn::Refused));
        let SignIn::Accepted(user) = sign_in(&cx, "ana@example.com", "my own password").await else {
            panic!("their own password signs in");
        };
        assert!(!user.has_temporary_password());
    }

    #[tokio::test]
    async fn refuses_an_expired_temporary_password_until_reset() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let (mut user, password) = User::add(&cx, &member("Ana", "Silva", "ana@example.com"))
            .await
            .unwrap()
            .unwrap();
        user.update()
            .temporary_password_expires_at(Some(now() - 1))
            .exec(&mut test.db.clone())
            .await
            .unwrap();
        assert!(user.temporary_password_expired());
        assert!(matches!(sign_in(&cx, "ana@example.com", &password).await, SignIn::Expired));
        // A wrong password says nothing about the expiry.
        assert!(matches!(sign_in(&cx, "ana@example.com", "wrong password").await, SignIn::Refused));

        open_session(&test.db, user.id, 1).await;
        open_session(&test.db, user.id, 2).await;
        let new_password = user.reset_password(&cx).await.unwrap();
        assert_ne!(new_password, password);
        assert_eq!(sessions_of(&test.db, user.id).await, 0);
        assert!(user.has_temporary_password() && !user.temporary_password_expired());
        assert!(matches!(sign_in(&cx, "ana@example.com", &password).await, SignIn::Refused));
        assert!(matches!(sign_in(&cx, "ana@example.com", &new_password).await, SignIn::Accepted(_)));
    }

    #[tokio::test]
    async fn removes_members_but_not_the_super_admin() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let admin = NewUser {
            first_name: "Vitor",
            last_name: "Oliveira",
            email: "vitor@example.com",
            password: "a password",
        };
        assert!(User::create_super_admin(&cx, admin).await.unwrap());
        let (ana, _) = User::add(&cx, &member("Ana", "Silva", "ana@example.com"))
            .await
            .unwrap()
            .unwrap();
        let users = User::list(&cx).await.unwrap();
        assert_eq!(users.iter().map(|user| user.first_name.as_str()).collect::<Vec<_>>(), ["Vitor", "Ana"]);
        let mut super_admin = users.into_iter().next().unwrap();
        assert!(super_admin.created_at.is_some() && !super_admin.has_temporary_password());

        // Only the super admin gets an organization of their own.
        let mut member = User::find(&cx, ana.id).await.unwrap().unwrap();
        assert!(Organization::default_for(&cx, &mut member).await.unwrap().is_none());
        assert!(Organization::owned_by(&cx, &member).await.unwrap().is_empty());
        assert!(Organization::default_for(&cx, &mut super_admin).await.unwrap().is_some());

        open_session(&test.db, ana.id, 1).await;
        open_session(&test.db, super_admin.id, 2).await;
        assert!(!super_admin.remove(&cx).await.unwrap());
        assert!(ana.remove(&cx).await.unwrap());
        assert_eq!(User::list(&cx).await.unwrap().len(), 1);
        assert_eq!(sessions_of(&test.db, member.id).await, 0);
        assert!(matches!(sign_in(&cx, "ana@example.com", "anything").await, SignIn::Refused));
    }
}
