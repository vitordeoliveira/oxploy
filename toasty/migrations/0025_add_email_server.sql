CREATE TABLE "email_servers" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "setup_password" TEXT NOT NULL,
    "stopped_at" BIGINT,
    "created_at" BIGINT NOT NULL
);
