CREATE TABLE "memberships" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "user_id" INTEGER NOT NULL,
    "organization_id" INTEGER NOT NULL,
    "projects" TEXT NOT NULL CHECK ("projects" IN ('nothing', 'view', 'operate', 'manage')),
    "environment" TEXT NOT NULL CHECK ("environment" IN ('nothing', 'view', 'operate', 'manage')),
    "email" TEXT NOT NULL CHECK ("email" IN ('nothing', 'view', 'operate', 'manage')),
    "git" TEXT NOT NULL CHECK ("git" IN ('nothing', 'view', 'operate', 'manage')),
    "mcp" TEXT NOT NULL CHECK ("mcp" IN ('nothing', 'view', 'operate', 'manage')),
    "organization" TEXT NOT NULL CHECK ("organization" IN ('nothing', 'view', 'operate', 'manage')),
    "created_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_memberships_by_user_id" ON "memberships" ("user_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_memberships_by_organization_id" ON "memberships" ("organization_id");
