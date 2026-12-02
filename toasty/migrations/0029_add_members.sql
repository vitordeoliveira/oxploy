PRAGMA foreign_keys = OFF;
-- #[toasty::breakpoint]
CREATE TABLE "_toasty_new_users" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "first_name" TEXT NOT NULL,
    "last_name" TEXT NOT NULL,
    "email" TEXT NOT NULL,
    "password_hash" TEXT NOT NULL,
    "role" TEXT NOT NULL CHECK ("role" IN ('super_admin', 'member')),
    "default_organization_id" INTEGER,
    "created_at" BIGINT,
    "temporary_password_expires_at" BIGINT
);
-- #[toasty::breakpoint]
INSERT INTO "_toasty_new_users" ("id", "first_name", "last_name", "email", "password_hash", "role", "default_organization_id") SELECT "id", "first_name", "last_name", "email", "password_hash", "role", "default_organization_id" FROM "users";
-- #[toasty::breakpoint]
DROP TABLE "users";
-- #[toasty::breakpoint]
ALTER TABLE "_toasty_new_users" RENAME TO "users";
-- #[toasty::breakpoint]
-- Dropping the old table dropped its index too.
CREATE UNIQUE INDEX "index_users_by_email" ON "users" ("email");
-- #[toasty::breakpoint]
PRAGMA foreign_keys = ON;
