CREATE TABLE "mcp_token_projects" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "token_id" INTEGER NOT NULL,
    "project_id" INTEGER NOT NULL,
    "picked_at" BIGINT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_mcp_token_projects_by_token_id" ON "mcp_token_projects" ("token_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_mcp_token_projects_by_project_id" ON "mcp_token_projects" ("project_id");
