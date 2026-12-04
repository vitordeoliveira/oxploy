ALTER TABLE "mail_servers" ADD COLUMN "blocklist_refuses" BOOLEAN;
-- #[toasty::breakpoint]
ALTER TABLE "mail_servers" ADD COLUMN "blocklist" TEXT;
