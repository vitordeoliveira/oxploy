CREATE TABLE "mailbox_grants" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "user_id" INTEGER NOT NULL,
    "domain_id" INTEGER NOT NULL,
    "mailbox_id" INTEGER,
    "access" TEXT NOT NULL CHECK ("access" IN ('nothing', 'read', 'send')),
    "created_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_mailbox_grants_by_user_id" ON "mailbox_grants" ("user_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_mailbox_grants_by_domain_id" ON "mailbox_grants" ("domain_id");
