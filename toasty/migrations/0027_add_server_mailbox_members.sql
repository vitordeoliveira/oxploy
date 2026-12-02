CREATE TABLE "server_mailbox_members" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "mailbox" TEXT NOT NULL,
    "address" TEXT NOT NULL,
    "created_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_server_mailbox_members_by_mailbox" ON "server_mailbox_members" ("mailbox");
