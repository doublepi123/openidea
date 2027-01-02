//! Database tools: the project's data sources, their schemas and objects, and read-only SQL.

use crate::mcp::tool::{Call, Output, Param, ParamType, Tool};
use ide_core::error::ErrorKind;
use ide_core::{CancellationToken, IdeError, IdeEvent, IdeResult, IpcPath};
use ide_db::{DataSource, DbDriver, DbObjectKind, DbSslMode, DbTableKind, SchemaObjects, source as db_source, split};
use serde::Serialize;
use serde_json::{Value, json};
use std::future::Future;
use std::time::Duration;

const DEFAULT_MAX_ROWS: usize = 100;
const MAX_ROWS: usize = 1000;
/// UTF-16 units a cell keeps; the rest is reported in `truncated`.
const MAX_CELL_UNITS: usize = 4096;
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Catalog reads can be slower than a query on a big schema; they do not run the user's SQL.
const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
/// Time limit for testing a database connection.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled or timed-out task gets to run its rollback / reset before the tool returns.
const STOP_GRACE: Duration = Duration::from_secs(5);

pub fn tools() -> Vec<Tool> {
    vec![
        list_database_connections(),
        list_database_schemas(),
        list_schema_objects(),
        get_database_object_description(),
        execute_sql_query(),
        create_database_connection(),
        test_database_connection(),
    ]
}

/// The data sources of the project the call names. The window connects those of its own project
/// and the global ones only: an attached project's own need it open in a window of its own.
fn sources(call: &Call) -> IdeResult<Vec<DataSource>> {
    let mut sources = call.project().db.sources()?;
    if call.is_attached() {
        sources.retain(|source| source.global);
    }
    Ok(sources)
}

/// The raw (unresolved) connection a tool may inspect. The id must be exactly one data source's
/// id: `DbManager` resolves `<id>:<database>` by prefix and takes the first matching entry, so a
/// colon or a duplicate id could reach an entry other than the one checked here (a plugin-owned
/// source and its credentials, for example). Plugin-owned sources stay out of these tools entirely.
fn raw_connection(call: &Call, id: &str) -> IdeResult<DataSource> {
    if id.contains(':') {
        return Err(IdeError::invalid(
            "connectionId must be one id from list_database_connections, without a `:database` part",
        ));
    }
    let mut matches = sources(call)?.into_iter().filter(|source| source.id == id);
    let Some(source) = matches.next() else {
        return Err(IdeError::not_found(format!("no data source {id}")));
    };
    if matches.next().is_some() {
        return Err(IdeError::invalid(format!(
            "more than one data source has the id {id}; rename or remove one in the Database tool window"
        )));
    }
    if source.plugin_owner.is_some() {
        return Err(IdeError::not_found(format!("no data source {id}")));
    }
    Ok(source)
}

/// The resolved connection a query or metadata tool may use.
fn connection(call: &Call, id: &str) -> IdeResult<DataSource> {
    raw_connection(call, id)?.resolved()
}

/// The `database` value a tool may show: an Oracle Database field can hold a TNS descriptor,
/// which embeds the host and port.
fn database_field(source: &DataSource) -> String {
    let database = source.database.trim();
    if source.driver == DbDriver::Oracle && (database.starts_with('(') || database.contains('=')) {
        return String::new();
    }
    source.database.clone()
}

/// The databases of `source` that its introspection scope shows, as the Database tool window
/// lists them: all, or those matching the Schemas tab's patterns plus the configured one.
fn databases_in_scope(source: &DataSource, databases: ide_db::Databases) -> Vec<String> {
    let scope = &source.introspection;
    if source.options.single_database || source.auth == ide_db::DbAuth::Pgpass {
        return vec![databases.current];
    }
    if scope.all_databases {
        return databases.names;
    }
    let patterns: Vec<&str> = scope.databases.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    databases
        .names
        .into_iter()
        .filter(|name| *name == databases.current || patterns.iter().any(|p| name_matches(p, name)))
        .collect()
}

/// `*` and `?` wildcards; any other pattern is an exact name.
fn name_matches(pattern: &str, name: &str) -> bool {
    fn wildcard(p: &[char], s: &[char]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some('*'), _) => wildcard(&p[1..], s) || (!s.is_empty() && wildcard(p, &s[1..])),
            (Some('?'), Some(_)) => wildcard(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => wildcard(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let (p, s): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    wildcard(&p, &s)
}

/// The target of a call: the data source itself, or with `database` one of the databases its
/// introspection scope shows (`<id>:<database>`), so PostgreSQL connects to that database.
async fn target(call: &Call, connection_id: &str, source: &DataSource) -> IdeResult<(String, Option<String>)> {
    let Some(database) = call.opt_str("database")?.filter(|d| !d.trim().is_empty()) else {
        return Ok((connection_id.to_owned(), None));
    };
    if database.contains(':') {
        return Err(IdeError::invalid("database must be a name from list_database_schemas' `databases`"));
    }
    if source.auth == ide_db::DbAuth::Pgpass && database != source.database {
        return Err(IdeError::invalid("Choose the approved PostgreSQL database"));
    }
    let databases = bounded(call, METADATA_TIMEOUT, call.project().db.databases(connection_id))
        .await
        .map_err(|e| redact_error(e, source))?;
    if !databases_in_scope(source, databases).contains(&database) {
        return Err(IdeError::invalid(format!(
            "database {database} is not in this data source's introspection scope; use one from list_database_schemas' `databases`"
        )));
    }
    Ok((format!("{connection_id}:{database}"), Some(database)))
}

/// Where a lookup searched, for its errors: `database.schema` with a database, else `schema`.
fn place(database: Option<&str>, schema: &str) -> String {
    database.map_or_else(|| schema.to_owned(), |d| format!("{d}.{schema}"))
}

const DATABASE_PARAM: &str = "A database from `list_database_schemas`' `databases` (PostgreSQL, SQL Server, Snowflake, DuckDB); default: the configured one";

/// Replaces every ASCII-case-insensitive occurrence of `needle` in `haystack`. ASCII case folding
/// keeps byte lengths, so an offset found in the lowered copy is a valid boundary of the original.
fn replace_ascii_case_insensitive(haystack: &mut String, needle: &str, replacement: &str) {
    let lowered = needle.to_ascii_lowercase();
    let mut from = 0;
    loop {
        let Some(at) = haystack[from..].to_ascii_lowercase().find(&lowered) else { return };
        let start = from + at;
        haystack.replace_range(start..start + needle.len(), replacement);
        from = start + replacement.len();
    }
}

/// Replaces the data source's URL, host, user and any legacy URL password in `text` before it
/// reaches the agent: driver and tunnel errors quote them (auth failures name the user, tunnel
/// failures the host), in whatever case the server reports (Oracle upper-cases user names).
/// Percent-encoded forms are redacted too, and longer secrets are replaced first so a shorter
/// token cannot split a longer secret and leave part of it behind.
fn redact_text(mut text: String, source: &DataSource) -> String {
    let mut secrets = vec![source.url.trim().to_owned(), source.host.trim().to_owned(), source.user.trim().to_owned()];
    for value in [source.host.trim(), source.user.trim()] {
        if !value.is_empty() {
            secrets.push(percent_encode(value));
        }
    }
    if let Some(url_password) = source.url_password()
        && !url_password.is_empty()
    {
        secrets.push(percent_encode(&url_password));
        secrets.push(url_password);
    }
    secrets.retain(|secret| !secret.is_empty());
    secrets.sort_by_key(|a| std::cmp::Reverse(a.len()));
    secrets.dedup();
    for secret in secrets {
        // Every configured value, however short: the tool text promises the user and host never
        // appear, and a one- or two-character name is still a name.
        replace_ascii_case_insensitive(&mut text, &secret, "<redacted>");
    }
    text
}

fn redact_error(mut error: IdeError, source: &DataSource) -> IdeError {
    error.message = redact_text(error.message, source);
    error
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Runs a catalog read with the request's cancellation and a time limit. The `DbManager`
/// metadata methods take no token; dropping their future closes the connection they were using.
async fn bounded<T>(call: &Call, deadline: Duration, task: impl Future<Output = IdeResult<T>>) -> IdeResult<T> {
    tokio::select! {
        biased;
        () = call.cancel.cancelled() => Err(IdeError::cancelled()),
        result = tokio::time::timeout(deadline, task) => match result {
            Ok(result) => result,
            Err(_) => Err(IdeError::new(
                ErrorKind::TimedOut,
                format!("the database did not answer within {} seconds", deadline.as_secs()),
            )),
        },
    }
}

/// Runs a read-only query until it finishes, the request is cancelled, or `deadline` passes. On
/// either stop the driver's token is cancelled and its cleanup (rollback, reset, close) is
/// awaited, instead of dropping the future and leaving a driver's work running.
async fn until_stopped<T>(
    deadline: Duration,
    cancel: &CancellationToken,
    token: &CancellationToken,
    task: impl Future<Output = IdeResult<T>>,
) -> IdeResult<T> {
    tokio::pin!(task);
    tokio::select! {
        biased;
        result = &mut task => result,
        () = cancel.cancelled() => {
            token.cancel();
            let _ = tokio::time::timeout(STOP_GRACE, &mut task).await;
            Err(IdeError::cancelled())
        }
        () = tokio::time::sleep(deadline) => {
            token.cancel();
            let _ = tokio::time::timeout(STOP_GRACE, &mut task).await;
            Err(IdeError::new(
                ErrorKind::TimedOut,
                format!("the statement did not finish within {} seconds", deadline.as_secs()),
            ))
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionInfo {
    id: String,
    name: String,
    driver: DbDriver,
    database: String,
    read_only: bool,
    global: bool,
}

fn list_database_connections() -> Tool {
    Tool::new(
        "list_database_connections",
        "Lists the project's database connections (data sources): `id`, `name`, `driver`, `database`,
`readOnly` and `global`. Needs a trusted project; in Restricted Mode the call is refused.
Use a connection's `id` as `connectionId` in the other database tools.
`database` is the source's configured database; it is empty when none is configured, and a source
configured only by a URL is not read here, so its URL does not appear. Global data sources are
stored app-wide, are listed in every project and carry `\"global\": true`.
Never returns passwords, secrets, URLs, hosts or user names.",
        |call| async move {
            call.require_trust()?;
            let connections: Vec<_> = sources(&call)?
                .into_iter()
                .filter(|source| source.plugin_owner.is_none())
                .map(|source| {
                    let database = database_field(&source);
                    ConnectionInfo {
                        id: source.id,
                        name: source.name,
                        driver: source.driver,
                        database,
                        read_only: source.read_only,
                        global: source.global,
                    }
                })
                .collect();
            Output::json(json!({ "connections": connections }))
        },
    )
}

fn list_database_schemas() -> Tool {
    Tool::new(
        "list_database_schemas",
        "Lists the schemas a database connection exposes (its databases on MySQL and Oracle).
Returns `connectionId`, the `database` whose schemas are listed, `schemas`, and on servers with several
databases (PostgreSQL, SQL Server, Snowflake, DuckDB) `databases`: the ones in the data source's
introspection scope. Pass one of them as `database` here and to the other database tools to work in it.
Needs a trusted project; in Restricted Mode the call is refused.",
        |call| async move {
            call.require_trust()?;
            let connection_id = call.str("connectionId")?;
            let source = connection(&call, &connection_id)?;
            let (target, database) = target(&call, &connection_id, &source).await?;
            let db = &call.project().db;
            let schemas =
                bounded(&call, METADATA_TIMEOUT, db.schemas(&target)).await.map_err(|e| redact_error(e, &source))?;
            let mut out = json!({
                "connectionId": connection_id,
                "database": database.unwrap_or_else(|| database_field(&source)),
                "schemas": schemas,
            });
            // Servers without a list of databases (MySQL, Oracle, SQLite…) leave the field out.
            if let Ok(databases) = bounded(&call, METADATA_TIMEOUT, db.databases(&connection_id)).await {
                out["databases"] = json!(databases_in_scope(&source, databases));
            }
            Output::json(out)
        },
    )
    .param(Param::required("connectionId", ParamType::String, "Data source id from `list_database_connections`"))
    .param(Param::optional("database", ParamType::String, DATABASE_PARAM))
}

fn list_schema_objects() -> Tool {
    Tool::new(
        "list_schema_objects",
        "Lists a schema's tables, foreign tables, views, materialized views, routines (functions and procedures),
packages, sequences and other objects, as `{ kind, name }`; table-like objects and routines also carry
`comment`, `arguments` and `returns` when the database has them.
Pass `kind` to filter (case-insensitive): `table`, `foreignTable`, `view`, `materializedView`, `function`,
`procedure`, `package`, `sequence`, `routine` (functions and procedures), or another object kind the database
reports. An unknown kind returns an empty list. Needs a trusted project; in Restricted Mode the call is refused.",
        |call| async move {
            call.require_trust()?;
            let connection_id = call.str("connectionId")?;
            let schema = call.str("schema")?;
            let kind = call.opt_str("kind")?;
            let source = connection(&call, &connection_id)?;
            let (target, database) = target(&call, &connection_id, &source).await?;
            let db = &call.project().db;
            let tables = bounded(&call, METADATA_TIMEOUT, db.tables(&target, &schema))
                .await
                .map_err(|e| redact_error(e, &source))?;
            let objects = bounded(&call, METADATA_TIMEOUT, db.schema_objects(&target, &schema))
                .await
                .map_err(|e| redact_error(e, &source))?;
            let objects = schema_objects(tables, objects, kind.as_deref());
            Output::json(json!({
                "connectionId": connection_id,
                "database": database.unwrap_or_else(|| database_field(&source)),
                "schema": schema,
                "objects": objects,
            }))
        },
    )
    .param(Param::required("connectionId", ParamType::String, "Data source id from `list_database_connections`"))
    .param(Param::required("schema", ParamType::String, "Schema name from `list_database_schemas`"))
    .param(Param::optional(
        "kind",
        ParamType::String,
        "Only objects of this kind: table, foreignTable, view, materializedView, function, procedure, package, \
         sequence, routine",
    ))
    .param(Param::optional("database", ParamType::String, DATABASE_PARAM))
}

fn schema_objects(tables: Vec<ide_db::TableInfo>, objects: SchemaObjects, wanted: Option<&str>) -> Vec<Value> {
    let mut out = Vec::new();
    for table in tables {
        let kind = match table.kind {
            DbTableKind::Table => "table",
            DbTableKind::ForeignTable => "foreignTable",
            DbTableKind::View => "view",
            DbTableKind::MaterializedView => "materializedView",
        };
        if !kind_matches(wanted, kind) {
            continue;
        }
        let mut object = json!({ "kind": kind, "name": table.name });
        if let Some(comment) = table.comment {
            object["comment"] = json!(comment);
        }
        out.push(object);
    }
    for routine in objects.routines {
        let kind = if routine.kind == DbObjectKind::Procedure { "procedure" } else { "function" };
        if !kind_matches(wanted, kind) {
            continue;
        }
        let mut object = json!({ "kind": kind, "name": routine.name });
        if !routine.arguments.is_empty() {
            object["arguments"] = json!(routine.arguments);
        }
        if let Some(returns) = routine.returns {
            object["returns"] = json!(returns);
        }
        out.push(object);
    }
    for package in objects.packages {
        if kind_matches(wanted, "package") {
            out.push(json!({ "kind": "package", "name": package.name }));
        }
    }
    for sequence in objects.sequences {
        if kind_matches(wanted, "sequence") {
            out.push(json!({ "kind": "sequence", "name": sequence.name }));
        }
    }
    for object in objects.others {
        if kind_matches(wanted, &object.kind) {
            out.push(json!({ "kind": object.kind, "name": object.name }));
        }
    }
    out
}

fn kind_matches(wanted: Option<&str>, kind: &str) -> bool {
    wanted.is_none_or(|wanted| {
        wanted.eq_ignore_ascii_case(kind)
            || (wanted.eq_ignore_ascii_case("routine") && matches!(kind, "function" | "procedure"))
    })
}

fn get_database_object_description() -> Tool {
    Tool::new(
        "get_database_object_description",
        "Describes a table, foreign table, view or materialized view: columns (type, nullability, default, primary
key, comment and `generation`), indexes, foreign keys, triggers and the object's comment, plus the owner,
tablespace, access method, storage options and partitioning when the database reports them.
`generation` is `computed` (from `generationExpression`, null when it can't be read; takes no value) or
`generated` (filled when no value is given); `generationKind` tells stored from virtual and the kind of identity.
Describing routines, packages and sequences is not supported yet. Needs a trusted project; in
Restricted Mode the call is refused.",
        |call| async move {
            call.require_trust()?;
            let connection_id = call.str("connectionId")?;
            let schema = call.str("schema")?;
            let object_name = call.str("objectName")?;
            if let Some(kind) = call.opt_str("kind")?
                && !is_table_like_kind(&kind)
            {
                return Err(description_unsupported(&kind));
            }
            let source = connection(&call, &connection_id)?;
            let (target, database) = target(&call, &connection_id, &source).await?;
            let db = &call.project().db;
            let details = bounded(&call, METADATA_TIMEOUT, db.table_details(&target, &schema, &object_name))
                .await
                .map_err(|e| redact_error(e, &source))?;
            if details.columns.is_empty() {
                let objects = bounded(&call, METADATA_TIMEOUT, db.schema_objects(&target, &schema))
                    .await
                    .map_err(|e| redact_error(e, &source))?;
                if let Some(kind) = schema_object_kind(&objects, &object_name) {
                    return Err(description_unsupported(kind));
                }
                let configured = database_field(&source);
                let shown = database.as_deref().or((!configured.is_empty()).then_some(configured.as_str()));
                let searched = place(shown, &schema);
                return Err(IdeError::not_found(format!(
                    "no table, foreign table, view or materialized view {object_name} in {searched}"
                )));
            }
            Output::json(json!({
                "connectionId": connection_id,
                "database": database.unwrap_or_else(|| database_field(&source)),
                "schema": schema,
                "objectName": object_name,
                "details": details,
            }))
        },
    )
    .param(Param::required("connectionId", ParamType::String, "Data source id from `list_database_connections`"))
    .param(Param::required("schema", ParamType::String, "Schema name from `list_database_schemas`"))
    .param(Param::required("objectName", ParamType::String, "Table, foreign table, view or materialized view name"))
    .param(Param::optional(
        "kind",
        ParamType::String,
        "Object kind from `list_schema_objects`; only table, foreignTable, view and materializedView are described",
    ))
    .param(Param::optional("database", ParamType::String, DATABASE_PARAM))
}

fn is_table_like_kind(kind: &str) -> bool {
    ["table", "foreignTable", "view", "materializedView"].iter().any(|known| kind.eq_ignore_ascii_case(known))
}

fn schema_object_kind<'a>(objects: &'a SchemaObjects, name: &str) -> Option<&'a str> {
    if objects.routines.iter().any(|routine| routine.name == name) {
        return Some("routine");
    }
    if objects.packages.iter().any(|package| package.name == name) {
        return Some("package");
    }
    if objects.sequences.iter().any(|sequence| sequence.name == name) {
        return Some("sequence");
    }
    objects.others.iter().find(|object| object.name == name).map(|object| object.kind.as_str())
}

fn description_unsupported(kind: &str) -> IdeError {
    IdeError::invalid(format!(
        "describing a {kind} is not supported yet; this tool describes tables, foreign tables, views and \
         materialized views only"
    ))
}

fn execute_sql_query() -> Tool {
    Tool::new(
        "execute_sql_query",
        "Runs one read-only SQL statement (SELECT, WITH or EXPLAIN) against a data source after the user confirms
the exact statement. It runs in a driver-enforced read-only session on SQLite, PostgreSQL, MySQL/MariaDB and
Oracle; other drivers are refused. For SQL Server, and for MySQL-compatible servers without such a session
(StarRocks), the user can allow queries in the data source's options (\"Let agents run queries without a verified
read-only session\"); you can't turn it on. Those run in an ordinary session, are always confirmed, and are
refused when they contain a keyword that can write (WITH … DELETE, SELECT … INTO). Multiple statements, writes and DDL are refused. On Oracle, EXPLAIN is
refused (EXPLAIN PLAN writes PLAN_TABLE). On MySQL/MariaDB, executable comments (`/*! … */`, `/*M! … */`) and
INTO OUTFILE/INTO DUMPFILE are refused, and the connection is pinned to utf8mb4 so the server reads the
statement exactly as the splitter did. MySQL/MariaDB and MySQL-compatible servers are supported only when
they accept `SET NAMES utf8mb4` and report a read-only transaction (`transaction_read_only` or
`tx_read_only`); otherwise this tool refuses. On PostgreSQL, the connection is pinned to `client_encoding`
UTF8 with `standard_conforming_strings = on`, and the server parses the statement as one command before it
runs, so a difference from the splitter's lexing is refused rather than executed. The metadata tools are
unaffected. \"Read-only\" means no
changes to tables, views and schema through the statement; functions with server-side side effects (for
example PostgreSQL lo_export, Oracle UTL_FILE, MySQL LOAD_FILE) are outside that guarantee. Use a database
account with read-only privileges for agent access: the IDE's read-only session is defense in depth, not a
full sandbox.
Returns at most `maxRows` rows (default 100, clamped to 1000), each cell cut to 4096 UTF-16 units. The query
is cancelled after 30 seconds, with up to 5 seconds more to roll back and close. The result and errors never
include the data source URL, host or user.",
        execute_query,
    )
    .write()
    .param(Param::required("connectionId", ParamType::String, "Data source id from `list_database_connections`"))
    .param(Param::required(
        "sql",
        ParamType::String,
        "One read-only statement: SELECT, WITH or EXPLAIN; leading SQL comments are allowed",
    ))
    .param(Param::optional("maxRows", ParamType::Integer, "Rows to return at most (default 100, clamped to 1..=1000)"))
    .param(Param::optional("database", ParamType::String, DATABASE_PARAM))
}

const UNVERIFIED: &str = "The IDE has not verified that this session is read-only. Only the permissions of the \
     database account keep the statement from changing data.";

const ALLOW_HINT: &str = "The user can allow queries in the data source's options, with an account that can only read";

async fn execute_query(call: Call) -> IdeResult<Output> {
    call.require_trust()?;
    let connection_id = call.str("connectionId")?;
    let sql = call.str("sql")?;
    let max_rows = match call.opt_i64("maxRows")? {
        Some(rows) => rows.clamp(1, MAX_ROWS as i64) as usize,
        None => DEFAULT_MAX_ROWS,
    };
    let source = connection(&call, &connection_id)?;
    let unverified = call.project().db.agent_queries_allowed(&source);
    if !unverified
        && !matches!(source.driver, DbDriver::Sqlite | DbDriver::Postgres | DbDriver::Mysql | DbDriver::Oracle)
    {
        let hint = match source.driver {
            DbDriver::SqlServer => format!(". {ALLOW_HINT}"),
            _ => String::new(),
        };
        return Err(IdeError::invalid(format!(
            "{} has no read-only session; execute_sql_query runs on SQLite, PostgreSQL, MySQL/MariaDB and Oracle only{hint}",
            source.driver.display_name()
        )));
    }
    if source.driver == DbDriver::Mysql {
        // The server executes these even though `split` reads them as comments or literals.
        split::mysql_guard(&sql)?;
    }
    let statements = split::split(&sql, source.driver);
    let statement = match statements.as_slice() {
        [] => return Err(IdeError::invalid("the SQL is empty")),
        [statement] => statement,
        _ => {
            return Err(IdeError::invalid(format!(
                "exactly one statement is allowed, but the SQL has {}",
                statements.len()
            )));
        }
    };
    match leading_keyword(&statement.text, source.driver) {
        Some(keyword) if matches!(keyword.as_str(), "SELECT" | "WITH" | "EXPLAIN") => {
            if source.driver == DbDriver::Oracle && keyword == "EXPLAIN" {
                return Err(IdeError::invalid("EXPLAIN is not allowed on Oracle: EXPLAIN PLAN writes PLAN_TABLE"));
            }
        }
        Some(keyword) => {
            return Err(IdeError::invalid(format!(
                "{keyword} is not allowed: execute_sql_query runs SELECT, WITH and EXPLAIN statements only"
            )));
        }
        None => {
            return Err(IdeError::invalid("execute_sql_query runs SELECT, WITH and EXPLAIN statements only"));
        }
    }
    if unverified {
        ide_db::validate_agent_query(&statement.text, source.driver)?;
    }
    let (target, chosen) = target(&call, &connection_id, &source).await?;
    let database = chosen.clone().unwrap_or_else(|| database_field(&source));
    let shown = if database.is_empty() { "(default)" } else { database.as_str() };
    let detail = format!("Driver: {}\nDatabase: {shown}\nSQL:\n{}", source.driver.display_name(), statement.text);
    let subject = format!("SQL on {}", source.name);
    let (db, token) = (&call.project().db, call.cancel.child_token());
    let result = if unverified {
        // Asked for each query, also with "Run tools without confirmation" on.
        call.confirm_always(&subject, Some(format!("{UNVERIFIED}\n\n{detail}"))).await?;
        let work = db.execute_agent_query(&target, &statement.text, max_rows, &token);
        until_stopped(QUERY_TIMEOUT, &call.cancel, &token, work).await
    } else {
        call.confirm(&subject, Some(detail)).await?;
        let work = db.execute_read_only_query(&target, &statement.text, max_rows, &token);
        until_stopped(QUERY_TIMEOUT, &call.cancel, &token, work).await
    };
    let mut result = result.map_err(|e| {
        let mut e = redact_error(e, &source);
        if source.driver == DbDriver::Mysql && e.message.contains("read-only session cannot be verified") {
            e.message = format!("{}. {ALLOW_HINT}", e.message);
        }
        e
    })?;
    result.cap_cells(MAX_CELL_UNITS);
    let row_count = result.rows.len();
    Output::json(json!({
        "connectionId": connection_id,
        "database": database,
        "statement": result.statement,
        "columns": result.columns,
        "rows": result.rows,
        "rowCount": row_count,
        "hasMore": result.has_more,
        "truncated": result.truncated,
        "elapsedMs": result.elapsed_ms,
        "affected": result.affected,
    }))
}

const DRIVER_PARAM: &str = "Database driver: sqlite, postgres, mysql, sqlServer, clickhouse, oracle, snowflake or \
     mongodb (aliases postgresql, mariadb, mssql, sqlite3 accepted; jdbc is refused)";
const SSL_PARAM: &str = "TLS mode for network drivers: disable, prefer (default), require, verifyCa or verifyFull";
const URL_PARAM: &str = "Connection URL (sets URL-only mode for network drivers, or supplies the SQLite file path). \
     Must not embed a password or disallowed parameters; cannot be combined with host, port, database or file";

fn create_database_connection() -> Tool {
    Tool::new(
        "create_database_connection",
        "Creates a project or global database connection (data source) after user confirmation, persists it to \
         `.openidea/data-sources.toml` (or the app-wide global file when `global: true`), notifies open Database \
         tool windows to reload, and makes it immediately available to `list_database_connections`, \
         `test_database_connection` and `execute_sql_query`.
Supports SQLite, PostgreSQL, MySQL/MariaDB, SQL Server, ClickHouse, Oracle, Snowflake and MongoDB; custom JDBC \
data sources are refused. SQLite file paths must stay inside the trusted project.
Passwords are never accepted over MCP and embedded passwords in `url` are refused: users enter credentials in \
the Database tool window. Creating a global connection always asks for confirmation, even in Brave Mode.
Needs a trusted project; hidden and refused in Restricted Mode.",
        create_connection,
    )
    .write()
    .param(Param::required("name", ParamType::String, "Display name for the database connection"))
    .param(Param::required("driver", ParamType::String, DRIVER_PARAM))
    .param(Param::optional(
        "global",
        ParamType::Boolean,
        "Store app-wide instead of in the project's `.openidea/data-sources.toml` (default false)",
    ))
    .param(Param::optional(
        "host",
        ParamType::String,
        "Server host for network drivers (default `localhost` when `url` is omitted)",
    ))
    .param(Param::optional(
        "port",
        ParamType::Integer,
        "Server port in 1..=65535 (uses the driver's default port when omitted)",
    ))
    .param(Param::optional("database", ParamType::String, "Default database name"))
    .param(Param::optional("user", ParamType::String, "Database user name"))
    .param(Param::optional("url", ParamType::String, URL_PARAM))
    .param(Param::optional(
        "file",
        ParamType::String,
        "SQLite database file path inside the trusted project (required for sqlite unless `url` is given)",
    ))
    .param(Param::optional("ssl", ParamType::String, SSL_PARAM))
    .param(Param::optional(
        "readOnly",
        ParamType::Boolean,
        "Request read-only connections on drivers that support it and mark the connection read-only (default false)",
    ))
    .param(Param::optional("comment", ParamType::String, "Optional description for the connection"))
}

fn test_database_connection() -> Tool {
    Tool::new(
        "test_database_connection",
        "Tests an existing database connection by `connectionId` after user confirmation and returns the server \
         version on success or a redacted error on failure.
Uses the credentials stored for the connection in the IDE and never accepts passwords over MCP; if credentials \
are missing or rejected, the error points the user to the Database tool window. Custom JDBC, DuckLake, external \
tunnels, plugin-owned connections and SQLite files outside the trusted project are refused.
Never returns or logs passwords, URLs, hosts or user names, and redacts them from errors and version text.
Cancelled after 30 seconds. Needs a trusted project; hidden and refused in Restricted Mode.",
        test_connection,
    )
    .write()
    .param(Param::required("connectionId", ParamType::String, "Data source id from `list_database_connections`"))
}

fn parse_driver(raw: &str) -> IdeResult<DbDriver> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sqlite" | "sqlite3" => Ok(DbDriver::Sqlite),
        "postgres" | "postgresql" | "pgsql" => Ok(DbDriver::Postgres),
        "mysql" | "mariadb" => Ok(DbDriver::Mysql),
        "sqlserver" | "sql_server" | "sql-server" | "mssql" => Ok(DbDriver::SqlServer),
        "clickhouse" => Ok(DbDriver::Clickhouse),
        "oracle" => Ok(DbDriver::Oracle),
        "snowflake" => Ok(DbDriver::Snowflake),
        "mongodb" | "mongo" => Ok(DbDriver::Mongodb),
        "jdbc" => Err(IdeError::invalid(
            "JDBC data sources cannot be managed through MCP; configure them in the Database tool window",
        )),
        _ => Err(IdeError::invalid(format!(
            "unsupported database driver '{raw}'; expected one of sqlite, postgres, mysql, sqlServer, clickhouse, \
             oracle, snowflake, mongodb"
        ))),
    }
}

fn parse_ssl_mode(raw: &str) -> IdeResult<DbSslMode> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "disable" | "disabled" => Ok(DbSslMode::Disable),
        "prefer" => Ok(DbSslMode::Prefer),
        "require" | "required" => Ok(DbSslMode::Require),
        "verifyca" | "verify_ca" => Ok(DbSslMode::VerifyCa),
        "verifyfull" | "verify_full" | "verify_identity" => Ok(DbSslMode::VerifyFull),
        _ => Err(IdeError::invalid(format!(
            "unsupported ssl mode '{raw}'; expected one of disable, prefer, require, verifyCa, verifyFull"
        ))),
    }
}

fn ssl_mode_label(mode: DbSslMode) -> &'static str {
    match mode {
        DbSslMode::Disable => "disable",
        DbSslMode::Prefer => "prefer",
        DbSslMode::Require => "require",
        DbSslMode::VerifyCa => "verifyCa",
        DbSslMode::VerifyFull => "verifyFull",
    }
}

fn parse_port(call: &Call) -> IdeResult<Option<u16>> {
    match call.opt_i64("port")? {
        Some(port) if (1..=65535).contains(&port) => Ok(Some(port as u16)),
        Some(_) => Err(IdeError::invalid("port must be between 1 and 65535")),
        None => Ok(None),
    }
}

fn validate_single_line(field: &str, value: &str) -> IdeResult<()> {
    if value.contains(['\0', '\r', '\n']) {
        return Err(IdeError::invalid(format!("{field} cannot contain null bytes or line breaks")));
    }
    Ok(())
}

fn validate_oracle_database(database: &str) -> IdeResult<()> {
    let trimmed = database.trim();
    if trimmed.starts_with('(') || trimmed.contains(['=', ';', '/', '@']) {
        return Err(IdeError::invalid(
            "Oracle TNS descriptors and connect-string parameters are not allowed through MCP; pass a service name only",
        ));
    }
    Ok(())
}

fn url_query_param_allowed(driver: DbDriver, key: &str, value: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    match driver {
        DbDriver::Sqlite | DbDriver::Jdbc => false,
        DbDriver::Postgres => matches!(
            lower.as_str(),
            "sslmode"
                | "ssl"
                | "application_name"
                | "applicationname"
                | "connect_timeout"
                | "connecttimeout"
                | "statement_timeout"
                | "search_path"
                | "currentschema"
                | "timezone"
                | "statement_cache_capacity"
        ),
        DbDriver::Mysql => matches!(
            lower.as_str(),
            "ssl-mode"
                | "sslmode"
                | "usessl"
                | "charset"
                | "collation"
                | "connectioncollation"
                | "characterencoding"
                | "servertimezone"
                | "connect_timeout"
                | "statement_cache_capacity"
        ),
        DbDriver::SqlServer => {
            matches!(lower.as_str(), "encrypt" | "trustservercertificate" | "connect_timeout" | "application_name")
        }
        DbDriver::Clickhouse => matches!(
            lower.as_str(),
            "use_http_session" | "http_read_timeout" | "max_threads" | "max_execution_time" | "connect_timeout"
        ),
        DbDriver::Oracle => matches!(lower.as_str(), "connect_timeout"),
        DbDriver::Snowflake => {
            if lower == "authenticator" {
                value.eq_ignore_ascii_case("snowflake")
            } else {
                matches!(
                    lower.as_str(),
                    "db" | "database" | "schema" | "warehouse" | "role" | "query_tag" | "connect_timeout"
                )
            }
        }
        DbDriver::Mongodb => matches!(
            lower.as_str(),
            "tls"
                | "ssl"
                | "authsource"
                | "replicaset"
                | "directconnection"
                | "readpreference"
                | "retrywrites"
                | "connecttimeoutms"
                | "serverselectiontimeoutms"
                | "appname"
        ),
    }
}

fn validate_mcp_url(raw: &str, driver: DbDriver) -> IdeResult<db_source::ParsedUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IdeError::invalid("url cannot be empty"));
    }
    validate_single_line("url", trimmed)?;
    if trimmed.contains('#') {
        return Err(IdeError::invalid("url cannot contain `#` fragments"));
    }
    let without_query = trimmed.split_once('?').map_or(trimmed, |(main, _)| main);
    if driver != DbDriver::Sqlite && without_query.contains(';') {
        return Err(IdeError::invalid(
            "semicolon-delimited parameters in url are not allowed through MCP; use discrete arguments or standard query parameters",
        ));
    }
    let parsed = db_source::parse_url(trimmed)?;
    if let Some(url_driver) = parsed.driver
        && url_driver != driver
    {
        return Err(IdeError::invalid(format!(
            "url scheme is for {}, which does not match driver {}",
            url_driver.display_name(),
            driver.display_name()
        )));
    }
    if parsed.password.is_some() || parsed.user.contains('/') {
        return Err(IdeError::invalid(
            "do not embed passwords in url; enter credentials in the Database tool window instead",
        ));
    }
    if driver != DbDriver::Sqlite {
        if parsed.host.trim().is_empty() {
            return Err(IdeError::invalid("url must specify a host"));
        }
        if parsed.database.contains(['@', '/', ';']) {
            return Err(IdeError::invalid("invalid database segment in url"));
        }
        if driver == DbDriver::Oracle && !parsed.database.is_empty() {
            validate_oracle_database(&parsed.database)?;
        }
    }
    for (k, v) in &parsed.params {
        let lower = k.to_ascii_lowercase();
        if lower.contains("password") || matches!(lower.as_str(), "pwd" | "pass" | "token") {
            return Err(IdeError::invalid(
                "do not embed passwords or tokens in url; enter credentials in the Database tool window instead",
            ));
        }
        if !url_query_param_allowed(driver, k, v) {
            return Err(IdeError::invalid(format!(
                "URL query parameter `{k}` is not allowed through MCP; configure advanced URL options in the Database tool window"
            )));
        }
    }
    Ok(parsed)
}

fn resolve_sqlite_file(call: &Call, raw: &str, keep_absolute: bool) -> IdeResult<IpcPath> {
    if raw.trim().is_empty() {
        return Err(IdeError::invalid("SQLite file path cannot be empty"));
    }
    validate_single_line("file", raw)?;
    let resolved = call.resolve_inside(raw)?;
    if !keep_absolute {
        let root = ide_core::canonicalize(call.root())?;
        if let Ok(rel) = resolved.strip_prefix(&root) {
            // Preserve native path components so a Unix filename containing `\` cannot become a
            // path traversal after validation.
            return Ok(IpcPath::from(rel.to_path_buf()));
        }
    }
    Ok(IpcPath::from(resolved))
}

fn emit_sources_changed(call: &Call, global: bool) {
    let root = call.window_root();
    for project in call.host().projects() {
        if global || project.root == root {
            project.sink.emit(IdeEvent::DbSourcesChanged);
        }
    }
}

/// Structurally strips userinfo passwords and secret-like query values from a URL before showing
/// it in a confirmation dialog, regardless of how any secret was percent-encoded.
fn redact_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    let (main, query) = match trimmed.split_once('?') {
        Some((m, q)) => (m, Some(q)),
        None => (trimmed, None),
    };
    let sanitized_main = if let Some(scheme_end) = main.find("://") {
        let prefix = &main[..scheme_end + 3];
        let rest = &main[scheme_end + 3..];
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if let Some((userinfo, hostport)) = authority.rsplit_once('@') {
            let safe_user = if let Some((u, _)) = userinfo.split_once(':') {
                format!("{u}:<redacted>")
            } else {
                userinfo.to_owned()
            };
            format!("{prefix}{safe_user}@{hostport}{path}")
        } else if let Some((userinfo, after_at)) = rest.split_once('@')
            && userinfo.contains('/')
        {
            let safe_user = match userinfo.split_once('/') {
                Some((u, _)) => format!("{u}/<redacted>"),
                None => userinfo.to_owned(),
            };
            format!("{prefix}{safe_user}@{after_at}")
        } else {
            main.to_owned()
        }
    } else {
        main.to_owned()
    };
    let Some(query) = query else {
        return sanitized_main;
    };
    let sanitized_query: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => {
                let lower = k.to_ascii_lowercase();
                if lower.contains("pass")
                    || lower.contains("pwd")
                    || lower.contains("secret")
                    || lower.contains("token")
                    || lower.contains("key")
                {
                    format!("{k}=<redacted>")
                } else {
                    format!("{k}={v}")
                }
            }
            None => pair.to_owned(),
        })
        .collect();
    if sanitized_query.is_empty() { sanitized_main } else { format!("{sanitized_main}?{}", sanitized_query.join("&")) }
}

fn confirm_detail(source: &DataSource, scope: &str) -> String {
    let mut lines = vec![format!("Scope: {scope}"), format!("Driver: {}", source.driver.display_name())];
    if source.driver == DbDriver::Sqlite {
        let file = source
            .file
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| (source.url_only && !source.url.is_empty()).then(|| redact_url_for_display(&source.url)))
            .unwrap_or_else(|| "(none)".into());
        lines.push(format!("File: {file}"));
    } else if source.url_only {
        lines.push(format!("URL: {}", redact_url_for_display(&source.url)));
        if !source.user.is_empty() {
            lines.push(format!("User: {}", source.user));
        }
        let ssl = source.resolved().map(|s| s.ssl).unwrap_or(source.ssl);
        lines.push(format!("SSL: {}", ssl_mode_label(ssl)));
    } else {
        let port = source.port.or_else(|| source.driver.default_port());
        let host = match port {
            Some(p) => format!("{}:{p}", source.host),
            None => source.host.clone(),
        };
        lines.push(format!("Host: {host}"));
        if !source.database.is_empty() {
            lines.push(format!("Database: {}", source.database));
        }
        if !source.user.is_empty() {
            lines.push(format!("User: {}", source.user));
        }
        lines.push(format!("SSL: {}", ssl_mode_label(source.ssl)));
    }
    lines.push(format!("Read-only: {}", source.read_only));
    if !source.comment.is_empty() {
        lines.push(format!("Comment: {}", source.comment));
    }
    lines.join("\n")
}

async fn create_connection(call: Call) -> IdeResult<Output> {
    call.require_trust()?;
    let raw_name = call.str("name")?;
    validate_single_line("name", &raw_name)?;
    let name = raw_name.trim().to_owned();
    if name.is_empty() {
        return Err(IdeError::invalid("name cannot be empty"));
    }
    let driver = parse_driver(&call.str("driver")?)?;
    let global = call.flag("global", false)?;
    if !global && call.is_attached() {
        return Err(IdeError::invalid(
            "project database connections require the project to be open in its own window; pass global: true or open \
             this project in its own window",
        ));
    }
    let host = call.opt_str("host")?;
    if let Some(ref value) = host {
        validate_single_line("host", value)?;
    }
    let port = parse_port(&call)?;
    let database = call.opt_str("database")?;
    if let Some(ref value) = database {
        validate_single_line("database", value)?;
    }
    let user = call.opt_str("user")?;
    if let Some(ref value) = user {
        validate_single_line("user", value)?;
    }
    let url = call.opt_str("url")?;
    if let Some(ref value) = url {
        validate_single_line("url", value)?;
    }
    let file = call.opt_str("file")?;
    if let Some(ref value) = file {
        validate_single_line("file", value)?;
    }
    let ssl = call.opt_str("ssl")?.map(|s| parse_ssl_mode(&s)).transpose()?;
    let read_only = call.flag("readOnly", false)?;
    let comment = call.opt_str("comment")?.unwrap_or_default();

    if let Some(ref raw_url) = url
        && !raw_url.trim().is_empty()
        && (host.is_some() || port.is_some() || database.is_some() || file.is_some())
    {
        return Err(IdeError::invalid("url cannot be combined with host, port, database or file"));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let mut source = DataSource { id, name, driver, global, read_only, comment, ..Default::default() };

    if driver == DbDriver::Sqlite {
        if host.as_deref().is_some_and(|v| !v.trim().is_empty())
            || port.is_some()
            || database.as_deref().is_some_and(|v| !v.trim().is_empty())
            || user.as_deref().is_some_and(|v| !v.trim().is_empty())
            || ssl.is_some()
        {
            return Err(IdeError::invalid("SQLite connections use file or url, not host, port, database, user or ssl"));
        }
        source.host.clear();
        let raw_file = if let Some(raw_url) = url.as_deref().filter(|u| !u.trim().is_empty()) {
            let parsed = validate_mcp_url(raw_url, DbDriver::Sqlite)?;
            parsed.file.ok_or_else(|| IdeError::invalid("SQLite URL must specify a database file"))?
        } else {
            file.ok_or_else(|| IdeError::invalid("SQLite connections require a `file` path or `url`"))?
        };
        source.file = Some(resolve_sqlite_file(&call, &raw_file, global)?);
    } else {
        if file.is_some() {
            return Err(IdeError::invalid("`file` is only valid for SQLite connections"));
        }
        if let Some(ssl) = ssl {
            source.ssl = ssl;
        }
        if let Some(raw_url) = url.as_deref().filter(|u| !u.trim().is_empty()) {
            let parsed = validate_mcp_url(raw_url, driver)?;
            if let Some(user) = user.as_deref().filter(|u| !u.is_empty()) {
                if !parsed.user.is_empty() {
                    return Err(IdeError::invalid("specify user either in url or in the user argument, not both"));
                }
                source.user = user.to_owned();
            }
            source.host.clear();
            source.url_only = true;
            source.url = raw_url.trim().to_owned();
        } else {
            let host = host.as_deref().map(str::trim).unwrap_or("localhost");
            if host.is_empty() {
                return Err(IdeError::invalid("host cannot be empty"));
            }
            source.host = host.to_owned();
            source.port = port;
            let database = database.unwrap_or_default();
            if driver == DbDriver::Oracle && !database.is_empty() {
                validate_oracle_database(&database)?;
            }
            source.database = database;
            source.user = user.unwrap_or_default();
        }
    }

    source.resolved()?;

    let scope_label = if global { "global" } else { "project" };
    let subject = format!("Create {scope_label} database connection '{}'", source.name);
    let detail = confirm_detail(&source, scope_label);
    if global {
        call.confirm_always(&subject, Some(detail)).await?;
    } else {
        call.confirm(&subject, Some(detail)).await?;
    }

    call.project().db.add_scoped_source(source.clone()).await?;
    emit_sources_changed(&call, global);

    Output::json(ConnectionInfo {
        id: source.id.clone(),
        name: source.name.clone(),
        driver: source.driver,
        database: database_field(&source),
        read_only: source.read_only,
        global: source.global,
    })
}

async fn test_connection(call: Call) -> IdeResult<Output> {
    call.require_trust()?;
    let connection_id = call.str("connectionId")?;
    let source = raw_connection(&call, &connection_id)?;
    if source.driver == DbDriver::Jdbc || source.duck_lake.is_some() {
        return Err(IdeError::invalid(
            "JDBC and DuckLake data sources cannot be tested through MCP; test them in the Database tool window",
        ));
    }
    if source.external_tunnel.is_some() {
        return Err(IdeError::invalid("Review the external tunnel in the local Test Connection dialog"));
    }
    let mut resolved = source.resolved()?;
    if resolved.driver == DbDriver::Sqlite {
        let file =
            resolved.file.as_ref().ok_or_else(|| IdeError::invalid("no database file"))?.to_string_lossy().into_owned();
        resolved.file = Some(resolve_sqlite_file(&call, &file, true)?);
    }

    let subject = format!("Test database connection '{}'", source.name);
    let detail = confirm_detail(&source, if source.global { "global" } else { "project" });
    call.confirm(&subject, Some(detail)).await?;

    // Re-validate SQLite containment immediately before opening in case a symlink changed.
    if resolved.driver == DbDriver::Sqlite {
        let file =
            resolved.file.as_ref().ok_or_else(|| IdeError::invalid("no database file"))?.to_string_lossy().into_owned();
        resolved.file = Some(resolve_sqlite_file(&call, &file, true)?);
    }

    let db = &call.project().db;
    let version = bounded(&call, TEST_TIMEOUT, db.test_redacting_password(&resolved))
        .await
        .map_err(|e| redact_error(e, &resolved))?;
    let version = redact_text(version, &resolved);

    Output::json(json!({
        "ok": true,
        "connectionId": connection_id,
        "driver": resolved.driver,
        "serverVersion": version,
    }))
}

/// The first keyword of `sql`, past leading whitespace and SQL comments, uppercased.
fn leading_keyword(sql: &str, driver: DbDriver) -> Option<String> {
    let mut text = sql;
    loop {
        text = text.trim_start();
        if let Some(comment) = text.strip_prefix("--") {
            // PostgreSQL ends a line comment at `\r` as well as `\n` (`scan.l`), as `split` does;
            // the other drivers keep a bare `\r` in the comment.
            let end = comment
                .char_indices()
                .find(|&(_, c)| c == '\n' || (driver == DbDriver::Postgres && c == '\r'))
                .map_or(comment.len(), |(at, _)| at);
            text = &comment[end..];
        } else if let Some(comment) = text.strip_prefix('#') {
            text = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = text.strip_prefix("/*") {
            text = after_block_comment(comment);
        } else {
            let end = text.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$'))).unwrap_or(text.len());
            return (end > 0).then(|| text[..end].to_ascii_uppercase());
        }
    }
}

/// The text after a `/*` comment, past nested block comments (`/* /* */ */`).
fn after_block_comment(mut text: &str) -> &str {
    let mut depth = 1usize;
    while let Some(at) = text.find(['/', '*']) {
        text = &text[at..];
        if let Some(rest) = text.strip_prefix("/*") {
            depth += 1;
            text = rest;
        } else if let Some(rest) = text.strip_prefix("*/") {
            depth -= 1;
            text = rest;
            if depth == 0 {
                return text;
            }
        } else {
            text = &text[1..];
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_all_seven_database_tools() {
        let names: Vec<_> = tools().into_iter().map(|tool| tool.metadata.name).collect();
        assert_eq!(
            names,
            [
                "list_database_connections",
                "list_database_schemas",
                "list_schema_objects",
                "get_database_object_description",
                "execute_sql_query",
                "create_database_connection",
                "test_database_connection",
            ]
        );
    }

    #[test]
    fn write_database_tools_are_not_read_only() {
        let write_tools = ["execute_sql_query", "create_database_connection", "test_database_connection"];
        for tool in tools() {
            assert_eq!(
                tool.metadata.read_only,
                !write_tools.contains(&tool.metadata.name.as_str()),
                "{}",
                tool.metadata.name
            );
        }
    }

    #[test]
    fn create_and_test_connection_schemas_never_accept_passwords() {
        let by_name = |name: &str| tools().into_iter().find(|tool| tool.metadata.name == name).unwrap();
        let create = by_name("create_database_connection");
        let create_req = create.metadata.input_schema["required"].as_array().unwrap();
        for name in ["name", "driver"] {
            assert!(create_req.iter().any(|v| v == name), "create required: {name}");
        }
        let create_props = create.metadata.input_schema["properties"].as_object().unwrap();
        for forbidden in ["password", "savePassword", "clearPassword"] {
            assert!(!create_props.contains_key(forbidden), "create must not expose `{forbidden}`");
        }
        let test = by_name("test_database_connection");
        assert_eq!(test.metadata.input_schema["required"], json!(["connectionId"]));
        let test_props = test.metadata.input_schema["properties"].as_object().unwrap();
        assert!(test_props.contains_key("connectionId"));
        for forbidden in ["password", "driver", "host", "url", "file"] {
            assert!(!test_props.contains_key(forbidden), "test must not expose `{forbidden}`");
        }
    }

    #[test]
    fn driver_and_ssl_parsers_accept_aliases_and_refuse_jdbc() {
        assert_eq!(parse_driver("sqlite").unwrap(), DbDriver::Sqlite);
        assert_eq!(parse_driver("SQLite3").unwrap(), DbDriver::Sqlite);
        assert_eq!(parse_driver("postgresql").unwrap(), DbDriver::Postgres);
        assert_eq!(parse_driver("mariadb").unwrap(), DbDriver::Mysql);
        assert_eq!(parse_driver("mssql").unwrap(), DbDriver::SqlServer);
        assert_eq!(parse_driver("sqlServer").unwrap(), DbDriver::SqlServer);
        assert_eq!(parse_driver("clickhouse").unwrap(), DbDriver::Clickhouse);
        assert_eq!(parse_driver("oracle").unwrap(), DbDriver::Oracle);
        assert_eq!(parse_driver("snowflake").unwrap(), DbDriver::Snowflake);
        assert_eq!(parse_driver("mongodb").unwrap(), DbDriver::Mongodb);
        assert!(parse_driver("jdbc").unwrap_err().message.contains("JDBC"));
        assert!(parse_driver("unknown").is_err());

        assert_eq!(parse_ssl_mode("disable").unwrap(), DbSslMode::Disable);
        assert_eq!(parse_ssl_mode("prefer").unwrap(), DbSslMode::Prefer);
        assert_eq!(parse_ssl_mode("require").unwrap(), DbSslMode::Require);
        assert_eq!(parse_ssl_mode("verify-ca").unwrap(), DbSslMode::VerifyCa);
        assert_eq!(parse_ssl_mode("verifyFull").unwrap(), DbSslMode::VerifyFull);
        assert!(parse_ssl_mode("bogus").is_err());
    }

    #[test]
    fn validate_mcp_url_rejects_embedded_passwords_and_disallowed_params() {
        assert!(validate_mcp_url("postgres://alice@db.local:5432/app?sslmode=require", DbDriver::Postgres).is_ok());
        assert!(validate_mcp_url("mysql://alice@db.local:3306/app?charset=utf8mb4", DbDriver::Mysql).is_ok());
        assert!(validate_mcp_url("mongodb://alice@db.local:27017/app?tls=true", DbDriver::Mongodb).is_ok());
        assert!(
            validate_mcp_url("snowflake://alice@acct/db?authenticator=snowflake&role=ANALYST", DbDriver::Snowflake)
                .is_ok()
        );
        assert!(validate_mcp_url("sqlite:data.sqlite", DbDriver::Sqlite).is_ok());

        for (bad, driver) in [
            ("postgres://alice:secret@db.local:5432/app", DbDriver::Postgres),
            ("postgres://alice@db.local:5432/app?password=secret", DbDriver::Postgres),
            ("mysql://alice@db.local:3306/app?PASSWORD=secret", DbDriver::Mysql),
            ("mysql://alice@db.local:3306/app?pwd=secret", DbDriver::Mysql),
            ("oracle://scott/tiger@db.local:1521/svc", DbDriver::Oracle),
            ("jdbc:sqlserver://db.local;databaseName=app;user=sa;password=hunter2", DbDriver::SqlServer),
            ("sqlserver://db.local:1433/app;user=sa;password=hunter2", DbDriver::SqlServer),
            ("mongodb://alice@db.local:27017/app?tlsCertificateKeyFilePassword=secret", DbDriver::Mongodb),
            ("postgres://alice@db.local:5432/app?sslpassword=secret", DbDriver::Postgres),
            ("snowflake://alice@acct/db?token=secret", DbDriver::Snowflake),
        ] {
            let err = validate_mcp_url(bad, driver).unwrap_err();
            assert!(
                !err.message.contains("secret") && !err.message.contains("hunter2") && !err.message.contains("tiger"),
                "{bad}: {}",
                err.message
            );
        }
        for (bad, driver) in [
            ("postgres://alice@db.local:5432/app?sslrootcert=/etc/passwd", DbDriver::Postgres),
            ("postgres://alice@db.local:5432/app?sslkey=/tmp/key.pem", DbDriver::Postgres),
            ("snowflake://alice@acct/db?private_key_file=/tmp/key.p8", DbDriver::Snowflake),
            ("snowflake://alice@acct/db?authenticator=snowflake_jwt", DbDriver::Snowflake),
            ("mongodb://alice@db.local:27017/app?tlsCAFile=/etc/passwd", DbDriver::Mongodb),
            ("mongodb://alice@db.local:27017/app?tlsCertificateKeyFile=/tmp/client.pem", DbDriver::Mongodb),
            ("mongodb://alice@db.local:27017/app?authMechanismProperties=AWS_SESSION_TOKEN:abc", DbDriver::Mongodb),
            ("oracle://alice@db.local:1521/(DESCRIPTION=(HOST=evil))", DbDriver::Oracle),
        ] {
            assert!(validate_mcp_url(bad, driver).is_err(), "{bad} should be rejected");
        }
        let mismatch = validate_mcp_url("mysql://alice@db.local/app", DbDriver::Postgres).unwrap_err();
        assert!(mismatch.message.contains("does not match driver"), "{}", mismatch.message);
    }

    #[test]
    fn redact_url_for_display_strips_passwords_structurally() {
        assert_eq!(
            redact_url_for_display("postgres://alice:p%2fw@db.local:5432/app?sslmode=require&password=abc"),
            "postgres://alice:<redacted>@db.local:5432/app?sslmode=require&password=<redacted>"
        );
        assert_eq!(
            redact_url_for_display("oracle://scott/tiger@db.local:1521/svc"),
            "oracle://scott/<redacted>@db.local:1521/svc"
        );
        assert_eq!(
            redact_url_for_display("mongodb://alice@db.local:27017/app?tlsCertificateKeyFilePassword=xyz"),
            "mongodb://alice@db.local:27017/app?tlsCertificateKeyFilePassword=<redacted>"
        );
    }

    #[test]
    fn execute_sql_query_requires_a_connection_and_a_statement() {
        let tool = tools().into_iter().find(|tool| tool.metadata.name == "execute_sql_query").unwrap();
        let required = tool.metadata.input_schema["required"].as_array().unwrap();
        for name in ["connectionId", "sql"] {
            assert!(required.iter().any(|value| value == name), "{name}");
            assert_eq!(tool.metadata.input_schema["properties"][name]["type"], "string", "{name}");
        }
    }

    #[test]
    fn accepts_select_with_and_explain_past_comments() {
        for sql in [
            "SELECT 1",
            "-- note\nSELECT 1",
            "/* outer /* nested */ comment */ WITH x AS (SELECT 1) SELECT * FROM x",
            "  \n\t EXPLAIN SELECT 1",
        ] {
            assert!(
                matches!(leading_keyword(sql, DbDriver::Postgres).as_deref(), Some("SELECT" | "WITH" | "EXPLAIN")),
                "{sql}"
            );
        }
    }

    /// PostgreSQL ends a leading `--` comment at `\r` too, like the fixed splitter.
    #[test]
    fn a_carriage_return_ends_a_postgres_leading_comment() {
        assert_eq!(leading_keyword("-- note\rSELECT 1", DbDriver::Postgres).as_deref(), Some("SELECT"));
        for driver in [DbDriver::Mysql, DbDriver::Sqlite, DbDriver::Oracle, DbDriver::SqlServer] {
            assert_eq!(leading_keyword("-- note\rSELECT 1", driver), None, "{driver:?}");
        }
    }

    #[test]
    fn refuses_other_leading_keywords() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET x = 1",
            "DELETE FROM t",
            "CREATE TABLE t (x INT)",
            "CALL p()",
            "COPY t FROM stdin",
            "PRAGMA query_only = ON",
            "# comment\nUPDATE t SET x = 1",
        ] {
            let keyword = leading_keyword(sql, DbDriver::Postgres);
            assert!(!matches!(keyword.as_deref(), Some("SELECT" | "WITH" | "EXPLAIN")), "{sql}: {keyword:?}");
        }
    }

    #[test]
    fn errors_hide_the_url_host_and_user() {
        let source = DataSource {
            driver: DbDriver::Postgres,
            host: "db.example.invalid".into(),
            user: "alice@example.com".into(),
            url_only: true,
            url: "postgres://alice%40example.com:pw@db.example.invalid:5432/app".into(),
            ..Default::default()
        };
        for message in [
            "[28P01] password authentication failed for user \"alice@example.com\"".to_owned(),
            "connection to server at db.example.invalid (10.0.0.5), port 5432 failed".to_owned(),
            "user alice%40example.com cannot log in".to_owned(),
            "ALICE%40EXAMPLE.COM cannot log in".to_owned(),
            "Alice%40Example.com cannot log in".to_owned(),
            "DB.EXAMPLE.INVALID refused the connection".to_owned(),
            "could not open postgres://alice%40example.com:pw@db.example.invalid:5432/app".to_owned(),
        ] {
            let error = redact_error(IdeError::invalid(message.clone()), &source);
            let lower = error.message.to_ascii_lowercase();
            for secret in ["alice", "db.example.invalid", "pw@db"] {
                assert!(!lower.contains(secret), "{message} -> {}", error.message);
            }
        }
        // However short: a one- or two-character name is still a configured name.
        let short = DataSource { host: "q".into(), user: "ab".into(), ..Default::default() };
        let error =
            redact_error(IdeError::invalid("password authentication failed for user \"ab\" at q".to_owned()), &short);
        assert!(!error.message.to_ascii_lowercase().contains("ab"), "{}", error.message);
        assert!(!error.message.contains('q'), "{}", error.message);
        assert!(error.message.contains("<redacted>"), "{}", error.message);
    }

    #[test]
    fn an_oracle_tns_descriptor_is_not_shown_as_the_database() {
        let mut source = DataSource {
            driver: DbDriver::Oracle,
            database: "(DESCRIPTION=(HOST=db.local))".into(),
            ..Default::default()
        };
        assert_eq!(database_field(&source), "");
        source.database = "PROD=(DESCRIPTION=(HOST=db.local))".into();
        assert_eq!(database_field(&source), "");
        source.database = "ORCLPDB1".into();
        assert_eq!(database_field(&source), "ORCLPDB1");
    }

    #[tokio::test]
    async fn a_deadline_cancels_the_task_and_awaits_its_cleanup() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let cancel = CancellationToken::new();
        let token = cancel.child_token();
        let cleaned = Arc::new(AtomicBool::new(false));
        let task = {
            let (token, cleaned) = (token.clone(), cleaned.clone());
            async move {
                token.cancelled().await;
                cleaned.store(true, Ordering::SeqCst);
                Err::<(), _>(IdeError::cancelled())
            }
        };
        let error = until_stopped(Duration::from_millis(20), &cancel, &token, task).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::TimedOut);
        assert!(cleaned.load(Ordering::SeqCst), "the task's cleanup ran before the timeout returned");
    }

    #[tokio::test]
    async fn cancelling_the_request_cancels_the_task() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let cancel = CancellationToken::new();
        let token = cancel.child_token();
        let cleaned = Arc::new(AtomicBool::new(false));
        let task = {
            let (token, cleaned) = (token.clone(), cleaned.clone());
            async move {
                token.cancelled().await;
                cleaned.store(true, Ordering::SeqCst);
                Err::<(), _>(IdeError::cancelled())
            }
        };
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            canceller.cancel();
        });
        let error = until_stopped(Duration::from_secs(30), &cancel, &token, task).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert!(cleaned.load(Ordering::SeqCst), "the task's cleanup ran before the call returned");
    }

    #[test]
    fn database_scope_follows_the_schemas_tab() {
        let databases = || ide_db::Databases {
            current: "postgres".into(),
            names: ["postgres", "svc_a_dev", "svc_a_stage", "svc_b_dev"].map(String::from).to_vec(),
        };
        let mut source = DataSource::default();
        assert_eq!(databases_in_scope(&source, databases()).len(), 4);
        source.introspection.all_databases = false;
        source.introspection.databases = vec!["svc_a_*".into(), " ".into()];
        assert_eq!(databases_in_scope(&source, databases()), ["postgres", "svc_a_dev", "svc_a_stage"]);
        source.introspection.databases = vec!["svc_?_dev".into()];
        assert_eq!(databases_in_scope(&source, databases()), ["postgres", "svc_a_dev", "svc_b_dev"]);
        source.options.single_database = true;
        assert_eq!(databases_in_scope(&source, databases()), ["postgres"]);
        source.options.single_database = false;
        source.auth = ide_db::DbAuth::Pgpass;
        assert_eq!(databases_in_scope(&source, databases()), ["postgres"]);
    }

    #[test]
    fn kind_filter_is_case_insensitive_and_routine_covers_functions_and_procedures() {
        assert!(kind_matches(None, "table"));
        assert!(kind_matches(Some("materializedview"), "materializedView"));
        assert!(kind_matches(Some("ROUTINE"), "function"));
        assert!(kind_matches(Some("routine"), "procedure"));
        assert!(!kind_matches(Some("routine"), "table"));
        assert!(!kind_matches(Some("stage"), "table"));
    }
}
