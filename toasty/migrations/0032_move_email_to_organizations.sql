DROP INDEX "index_mailboxes_by_service_id";
-- #[toasty::breakpoint]
ALTER TABLE "mailboxes" RENAME COLUMN "service_id" TO "organization_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_mailboxes_by_organization_id" ON "mailboxes" ("organization_id");
-- #[toasty::breakpoint]
DROP INDEX "index_email_domains_by_service_id";
-- #[toasty::breakpoint]
ALTER TABLE "email_domains" RENAME COLUMN "service_id" TO "organization_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_email_domains_by_organization_id" ON "email_domains" ("organization_id");
-- #[toasty::breakpoint]
-- The domains and mailboxes of Email services go to the organizations of their projects.
-- The renamed columns still hold the services' IDs until then. Rows whose service is
-- gone, which none should be, are deleted rather than given to a wrong organization.
DELETE FROM "mailbox_members" WHERE "mailbox_id" IN (SELECT "id" FROM "mailboxes" WHERE "organization_id" NOT IN (SELECT "services"."id" FROM "services" JOIN "projects" ON "projects"."id" = "services"."project_id"));
-- #[toasty::breakpoint]
DELETE FROM "mailboxes" WHERE "organization_id" NOT IN (SELECT "services"."id" FROM "services" JOIN "projects" ON "projects"."id" = "services"."project_id");
-- #[toasty::breakpoint]
DELETE FROM "email_domains" WHERE "organization_id" NOT IN (SELECT "services"."id" FROM "services" JOIN "projects" ON "projects"."id" = "services"."project_id");
-- #[toasty::breakpoint]
UPDATE "mailboxes" SET "organization_id" = (SELECT "projects"."organization_id" FROM "services" JOIN "projects" ON "projects"."id" = "services"."project_id" WHERE "services"."id" = "mailboxes"."organization_id");
-- #[toasty::breakpoint]
UPDATE "email_domains" SET "organization_id" = (SELECT "projects"."organization_id" FROM "services" JOIN "projects" ON "projects"."id" = "services"."project_id" WHERE "services"."id" = "email_domains"."organization_id");
-- #[toasty::breakpoint]
-- The Email services themselves have nothing left.
DELETE FROM "services" WHERE "kind" = 'email';
