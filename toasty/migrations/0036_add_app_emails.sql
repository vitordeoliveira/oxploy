CREATE TABLE "app_emails" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "service_id" INTEGER NOT NULL,
    "mailbox_id" INTEGER NOT NULL,
    "token" TEXT NOT NULL,
    "per_hour" INTEGER NOT NULL,
    "created_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_app_emails_by_service_id" ON "app_emails" ("service_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_app_emails_by_mailbox_id" ON "app_emails" ("mailbox_id");
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_app_emails_by_token" ON "app_emails" ("token");
