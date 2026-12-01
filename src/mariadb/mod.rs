//! Read-only MariaDB tools over an on-demand AWS SSM tunnel.
//!
//! Replaces the mariadb/mcp server that ran in docker on the EC2 host behind the
//! ALB: that remote SSE connection broke on every EC2 reboot and only came back
//! after restarting the MCP client. Here the MCP connection is local and always
//! up; each call opens a fresh DB connection through the tunnel, and a dead tunnel
//! is reopened and the (read-only) call retried once.

mod sql;
mod tunnel;

use mysql_async::prelude::{Protocol, Queryable};
use mysql_async::{Conn, OptsBuilder, Params, QueryResult, Value};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{schemars, tool, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};

use self::sql::{cell_to_json, ensure_read_only, json_to_param};
use self::tunnel::{Lease, SsmTunnel};
use crate::config::MariadbConfig;
use crate::error::ToolError;
use crate::result::{err_text, ok_json};
use crate::server::NamsicServer;

const TOOL_ERROR: &str = "MariaDB error: ";
/// MariaDB `ER_ACCESS_DENIED_ERROR`.
const ACCESS_DENIED: u16 = 1045;

const LIST_TABLES_SQL: &str = "SELECT TABLE_NAME AS name, TABLE_TYPE AS type, TABLE_ROWS AS approxRows, TABLE_COMMENT AS comment \
     FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME";
const SCHEMA_EXISTS_SQL: &str =
    "SELECT COUNT(*) AS n FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?";
const COLUMNS_SQL: &str = "SELECT COLUMN_NAME AS name, COLUMN_TYPE AS type, IS_NULLABLE AS nullable, COLUMN_KEY AS `key`, \
     COLUMN_DEFAULT AS `default`, EXTRA AS extra, COLUMN_COMMENT AS comment \
     FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION";
const INDEXES_SQL: &str = "SELECT INDEX_NAME AS name, NON_UNIQUE AS nonUnique, COLUMN_NAME AS col \
     FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX";
const FOREIGN_KEYS_SQL: &str = "SELECT k.CONSTRAINT_NAME AS name, k.COLUMN_NAME AS `column`, \
     CONCAT(k.REFERENCED_TABLE_SCHEMA, '.', k.REFERENCED_TABLE_NAME) AS referencedTable, \
     k.REFERENCED_COLUMN_NAME AS referencedColumn, r.UPDATE_RULE AS onUpdate, r.DELETE_RULE AS onDelete \
     FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
     ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
     WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL \
     ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION";

/// A DB call failure: `Transport` means the tunnel/connection broke (retry on a
/// fresh tunnel), `Tool` is a final answer (SQL error, bad input, timeout).
enum Failure {
    Transport(String),
    Tool(ToolError),
}

impl From<mysql_async::Error> for Failure {
    fn from(e: mysql_async::Error) -> Self {
        match e {
            mysql_async::Error::Io(e) => Self::Transport(e.to_string()),
            mysql_async::Error::Driver(mysql_async::DriverError::ConnectionClosed) => {
                Self::Transport("connection closed".to_owned())
            }
            mysql_async::Error::Server(e) if e.code == ACCESS_DENIED => {
                Self::Tool(ToolError::state(format!(
                    "{} (check MARIADB_USER/MARIADB_PASSWORD in namsic-mcp .env and that the account's host allows the tunnel's source address)",
                    e.message
                )))
            }
            mysql_async::Error::Server(e) => {
                Self::Tool(ToolError::arg(format!("[{}] {}", e.code, e.message)))
            }
            other => Self::Tool(ToolError::state(other.to_string())),
        }
    }
}

impl From<ToolError> for Failure {
    fn from(e: ToolError) -> Self {
        Self::Tool(e)
    }
}

/// One result set, cut at `max_rows`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Json>>,
    row_count: usize,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

impl Table {
    /// Rows as `{column: value}` objects (for the metadata tools' aliased queries).
    fn into_objects(self) -> Vec<Map<String, Json>> {
        let columns = self.columns;
        self.rows
            .into_iter()
            .map(|row| columns.iter().cloned().zip(row).collect())
            .collect()
    }
}

enum Op<'a> {
    Databases,
    Tables(&'a str),
    Schema(&'a str, &'a str),
    Sql(&'a str, Vec<Value>),
}

pub struct MariadbTools {
    config: MariadbConfig,
    tunnel: SsmTunnel,
}

impl MariadbTools {
    pub fn new(config: MariadbConfig) -> Self {
        Self {
            tunnel: SsmTunnel::new(config.clone()),
            config,
        }
    }

    pub async fn shutdown(&self) {
        self.tunnel.shutdown().await;
    }

    pub async fn list_databases(&self) -> Result<Json, ToolError> {
        tracing::info!("MCP tool invoked: mariadb_list_databases");
        self.run(None, &Op::Databases).await
    }

    pub async fn list_tables(&self, database: &str) -> Result<Json, ToolError> {
        tracing::info!("MCP tool invoked: mariadb_list_tables database={database}");
        let database = required("database", database)?;
        self.run(None, &Op::Tables(database)).await
    }

    pub async fn table_schema(&self, database: &str, table: &str) -> Result<Json, ToolError> {
        tracing::info!(
            "MCP tool invoked: mariadb_get_table_schema database={database} table={table}"
        );
        let database = required("database", database)?;
        let table = required("table", table)?;
        self.run(None, &Op::Schema(database, table)).await
    }

    pub async fn execute_sql(
        &self,
        sql: &str,
        database: Option<&str>,
        parameters: &[Json],
    ) -> Result<Json, ToolError> {
        tracing::info!(
            "MCP tool invoked: mariadb_execute_sql database={database:?} params={} sql={}",
            parameters.len(),
            sql.chars().take(200).collect::<String>()
        );
        ensure_read_only(sql)?;
        let params = parameters
            .iter()
            .map(json_to_param)
            .collect::<Result<Vec<_>, _>>()?;
        let database = database.map(str::trim).filter(|d| !d.is_empty());
        self.run(database, &Op::Sql(sql, params)).await
    }

    /// Runs `op` on a fresh connection; a broken tunnel is reopened and the call
    /// retried once (every op is read-only, so a retry is safe).
    async fn run(&self, database: Option<&str>, op: &Op<'_>) -> Result<Json, ToolError> {
        let (Some(user), Some(password)) = (&self.config.user, &self.config.password) else {
            return Err(ToolError::state(
                "MARIADB_USER and MARIADB_PASSWORD are not set (namsic-mcp .env).",
            ));
        };
        let mut last_error = String::new();
        for attempt in 1..=2 {
            let lease = self.tunnel.acquire().await?;
            match self.run_once(&lease, user, password, database, op).await {
                Ok(value) => return Ok(value),
                Err(Failure::Tool(e)) => return Err(e),
                Err(Failure::Transport(msg)) => {
                    tracing::warn!("MariaDB call failed over tunnel (attempt {attempt}): {msg}");
                    let generation = lease.generation;
                    drop(lease);
                    self.tunnel.reset(generation).await;
                    last_error = msg;
                }
            }
        }
        Err(ToolError::state(format!(
            "Could not reach MariaDB through the SSM tunnel ({} -> {}:{}): {last_error}",
            self.config.target_instance, self.config.remote_host, self.config.remote_port
        )))
    }

    async fn run_once(
        &self,
        lease: &Lease,
        user: &str,
        password: &str,
        database: Option<&str>,
        op: &Op<'_>,
    ) -> Result<Json, Failure> {
        let opts = OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(lease.port)
            .prefer_socket(false)
            .user(Some(user))
            .pass(Some(password))
            .db_name(database)
            .stmt_cache_size(0)
            .init(vec![format!(
                "SET SESSION max_statement_time = {}",
                self.config.query_timeout.as_secs()
            )]);
        let mut conn = tokio::time::timeout(self.config.connect_timeout, Conn::new(opts))
            .await
            .map_err(|_| {
                Failure::Transport(format!(
                    "connect timed out after {}s",
                    self.config.connect_timeout.as_secs()
                ))
            })??;

        // Dropping `conn` disconnects in the background (draining any cut-off result).
        let client_timeout = self.config.query_timeout + self.config.connect_timeout;
        tokio::time::timeout(client_timeout, self.execute(&mut conn, op))
            .await
            .map_err(|_| {
                Failure::Tool(ToolError::state(format!(
                    "Query timed out after {}s.",
                    client_timeout.as_secs()
                )))
            })?
    }

    async fn execute(&self, conn: &mut Conn, op: &Op<'_>) -> Result<Json, Failure> {
        match op {
            Op::Databases => {
                let table = self.fetch(conn, "SHOW DATABASES", Vec::new()).await?;
                let names: Vec<Json> = table.rows.into_iter().flatten().collect();
                Ok(Json::Array(names))
            }
            Op::Tables(database) => {
                let table = self
                    .fetch(conn, LIST_TABLES_SQL, vec![(*database).into()])
                    .await?;
                if table.rows.is_empty() {
                    self.ensure_database(conn, database).await?;
                }
                Ok(json!(table.into_objects()))
            }
            Op::Schema(database, name) => {
                let params = || vec![Value::from(*database), Value::from(*name)];
                let columns = self.fetch(conn, COLUMNS_SQL, params()).await?;
                if columns.rows.is_empty() {
                    self.ensure_database(conn, database).await?;
                    return Err(Failure::Tool(ToolError::arg(format!(
                        "Table not found: {database}.{name}"
                    ))));
                }
                let indexes = self.fetch(conn, INDEXES_SQL, params()).await?;
                let foreign_keys = self.fetch(conn, FOREIGN_KEYS_SQL, params()).await?;
                Ok(json!({
                    "database": database,
                    "table": name,
                    "columns": columns.into_objects(),
                    "indexes": group_indexes(indexes.into_objects()),
                    "foreignKeys": foreign_keys.into_objects(),
                }))
            }
            Op::Sql(sql, params) => {
                conn.query_drop("START TRANSACTION READ ONLY").await?;
                let table = self.fetch(conn, sql, params.clone()).await?;
                serde_json::to_value(table)
                    .map_err(|e| Failure::Tool(ToolError::state(e.to_string())))
            }
        }
    }

    async fn ensure_database(&self, conn: &mut Conn, database: &str) -> Result<(), Failure> {
        let found = self
            .fetch(conn, SCHEMA_EXISTS_SQL, vec![database.into()])
            .await?;
        let count = found
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(Json::as_i64);
        if count == Some(0) {
            return Err(Failure::Tool(ToolError::arg(format!(
                "Unknown database (or not visible to this account): {database}"
            ))));
        }
        Ok(())
    }

    /// Text protocol without parameters, prepared statement with them.
    async fn fetch(
        &self,
        conn: &mut Conn,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Table, Failure> {
        if params.is_empty() {
            let result = conn.query_iter(sql).await?;
            self.collect(result).await
        } else {
            let result = conn.exec_iter(sql, Params::Positional(params)).await?;
            self.collect(result).await
        }
    }

    async fn collect<P: Protocol>(
        &self,
        mut result: QueryResult<'_, '_, P>,
    ) -> Result<Table, Failure> {
        let columns: Vec<String> = result
            .columns_ref()
            .iter()
            .map(|c| c.name_str().into_owned())
            .collect();
        let mut rows = Vec::new();
        let mut truncated = false;
        while let Some(row) = result.next().await? {
            if rows.len() == self.config.max_rows {
                truncated = true;
                break;
            }
            let cells = row
                .columns_ref()
                .iter()
                .enumerate()
                .map(|(i, column)| {
                    row.as_ref(i).map_or(Json::Null, |value| {
                        cell_to_json(value, column, self.config.max_cell_chars)
                    })
                })
                .collect();
            rows.push(cells);
        }
        if !truncated {
            result.drop_result().await?;
        }
        Ok(Table {
            columns,
            row_count: rows.len(),
            rows,
            truncated,
            note: truncated.then(|| {
                format!(
                    "Stopped after {} rows; add WHERE/LIMIT to narrow the result.",
                    self.config.max_rows
                )
            }),
        })
    }
}

/// STATISTICS rows (one per index column) → `{name, unique, columns}` per index.
fn group_indexes(rows: Vec<Map<String, Json>>) -> Vec<Json> {
    let mut indexes: Vec<(String, bool, Vec<Json>)> = Vec::new();
    for row in rows {
        let name = row.get("name").and_then(Json::as_str).unwrap_or_default();
        let unique = row.get("nonUnique").and_then(Json::as_i64) == Some(0);
        let column = row.get("col").cloned().unwrap_or(Json::Null);
        match indexes.last_mut() {
            Some((last, _, columns)) if last == name => columns.push(column),
            _ => indexes.push((name.to_owned(), unique, vec![column])),
        }
    }
    indexes
        .into_iter()
        .map(|(name, unique, columns)| json!({"name": name, "unique": unique, "columns": columns}))
        .collect()
}

fn required<'a>(name: &str, value: &'a str) -> Result<&'a str, ToolError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ToolError::arg(format!("{name} is required.")));
    }
    Ok(value)
}

fn respond(result: Result<Json, ToolError>) -> CallToolResult {
    match result {
        Ok(value) => ok_json(&value),
        Err(e) => err_text(format!("{TOOL_ERROR}{}", e.message())),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListTablesParams {
    /// Database (schema) name
    pub database: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TableSchemaParams {
    /// Database (schema) name
    pub database: String,
    /// Table name
    pub table: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteSqlParams {
    /// One read-only statement: SELECT, SHOW, DESC/DESCRIBE, EXPLAIN or WITH. Use ? placeholders for parameters.
    pub sql: String,
    /// Default database for unqualified table names; omit to qualify names as db.table
    pub database: Option<String>,
    /// Values bound to ? placeholders in order (string, number, boolean or null)
    pub parameters: Option<Vec<Json>>,
}

#[tool_router(router = mariadb_router, vis = "pub(crate)")]
impl NamsicServer {
    #[tool(
        name = "mariadb_list_databases",
        description = "List databases on the common-resource MariaDB visible to the read-only account. Reached through an on-demand AWS SSM tunnel: the first call after ~10 idle minutes takes 5-15s to open it."
    )]
    async fn mariadb_list_databases(&self) -> CallToolResult {
        respond(self.state.mariadb.list_databases().await)
    }

    #[tool(
        name = "mariadb_list_tables",
        description = "List tables/views of a MariaDB database with type, approximate row count and comment."
    )]
    async fn mariadb_list_tables(
        &self,
        Parameters(p): Parameters<ListTablesParams>,
    ) -> CallToolResult {
        respond(self.state.mariadb.list_tables(&p.database).await)
    }

    #[tool(
        name = "mariadb_get_table_schema",
        description = "Describe a MariaDB table: columns (type, nullable, key, default, extra, comment), indexes and foreign keys."
    )]
    async fn mariadb_get_table_schema(
        &self,
        Parameters(p): Parameters<TableSchemaParams>,
    ) -> CallToolResult {
        respond(self.state.mariadb.table_schema(&p.database, &p.table).await)
    }

    #[tool(
        name = "mariadb_execute_sql",
        description = "Run one read-only SQL statement (SELECT/SHOW/DESC/EXPLAIN/WITH) on MariaDB inside a READ ONLY transaction. Returns {columns, rows, rowCount, truncated}; at most 500 rows and 2000 chars per cell, binary values as 0x hex. Server-side time limit 60s."
    )]
    async fn mariadb_execute_sql(
        &self,
        Parameters(p): Parameters<ExecuteSqlParams>,
    ) -> CallToolResult {
        respond(
            self.state
                .mariadb
                .execute_sql(
                    &p.sql,
                    p.database.as_deref(),
                    p.parameters.as_deref().unwrap_or_default(),
                )
                .await,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::{first_text, is_error};

    fn tools_without_credentials() -> MariadbTools {
        MariadbTools::new(MariadbConfig {
            aws_path: "namsic-mcp-no-such-aws-cli".to_owned(),
            ..MariadbConfig::default()
        })
    }

    #[tokio::test]
    async fn reports_missing_credentials_before_opening_a_tunnel() {
        let result = respond(tools_without_credentials().list_databases().await);
        assert!(is_error(&result));
        assert_eq!(
            first_text(&result),
            "MariaDB error: MARIADB_USER and MARIADB_PASSWORD are not set (namsic-mcp .env)."
        );
    }

    #[tokio::test]
    async fn rejects_writes_before_connecting() {
        let tools = tools_without_credentials();
        let err = tools
            .execute_sql("DELETE FROM t", None, &[])
            .await
            .unwrap_err();
        assert!(err.is_arg());
        assert!(err.message().starts_with("Read-only"));
        let err = tools
            .execute_sql("SELECT ?", None, &[json!({"a": 1})])
            .await
            .unwrap_err();
        assert!(err.message().starts_with("parameters must be scalars"));
    }

    #[tokio::test]
    async fn requires_names() {
        let tools = tools_without_credentials();
        assert_eq!(
            tools.list_tables("  ").await.unwrap_err().message(),
            "database is required."
        );
        assert_eq!(
            tools.table_schema("db", "").await.unwrap_err().message(),
            "table is required."
        );
    }

    #[tokio::test]
    async fn reports_tunnel_start_failure_when_credentials_are_set() {
        let tools = MariadbTools::new(MariadbConfig {
            aws_path: "namsic-mcp-no-such-aws-cli".to_owned(),
            user: Some("u".to_owned()),
            password: Some("p".to_owned()),
            ..MariadbConfig::default()
        });
        let result = respond(tools.list_databases().await);
        assert!(is_error(&result));
        assert!(
            first_text(&result)
                .starts_with("MariaDB error: Failed to start 'namsic-mcp-no-such-aws-cli'"),
            "{}",
            first_text(&result)
        );
    }

    #[test]
    fn groups_index_columns() {
        let rows = vec![
            json!({"name": "PRIMARY", "nonUnique": 0, "col": "id"}),
            json!({"name": "idx_ab", "nonUnique": 1, "col": "a"}),
            json!({"name": "idx_ab", "nonUnique": 1, "col": "b"}),
        ]
        .into_iter()
        .map(|v| v.as_object().cloned().unwrap())
        .collect();
        assert_eq!(
            group_indexes(rows),
            vec![
                json!({"name": "PRIMARY", "unique": true, "columns": ["id"]}),
                json!({"name": "idx_ab", "unique": false, "columns": ["a", "b"]}),
            ]
        );
    }

    #[test]
    fn table_rows_become_objects() {
        let table = Table {
            columns: vec!["a".to_owned(), "b".to_owned()],
            rows: vec![vec![json!(1), Json::Null]],
            row_count: 1,
            truncated: false,
            note: None,
        };
        assert_eq!(json!(table.into_objects()), json!([{"a": 1, "b": null}]));
    }
}
