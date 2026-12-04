ALTER TABLE "mail_servers" ADD COLUMN "suppression_per_organization" BOOLEAN;
-- #[toasty::breakpoint]
CREATE TABLE "suppressions" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "address" TEXT NOT NULL,
    "organization_id" INTEGER,
    "reason" TEXT NOT NULL,
    "created_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_suppressions_by_address" ON "suppressions" ("address");
