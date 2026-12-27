use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{
    Row,
    config::DbConfig,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit::*,
    types::ValueRef,
};
use std::time::Duration;

fn field(row: &Row<'_>, i: usize) -> rusqlite::Result<Value> {
    Ok(match row.get_ref(i)? {
        ValueRef::Null => Value::Null,
        ValueRef::Text(s) => json!(String::from_utf8_lossy(s)),
        ValueRef::Blob(b) => Value::String(STANDARD.encode(b)),
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(n) => json!(n),
    })
}
pub(super) fn object(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut result = json!({});
    for (i, key) in row.as_ref().column_names().enumerate() {
        result[key] = field(row, i)?;
    }
    Ok(result)
}

// Reject tails before prepare, including empty statements. SQLite also checks
// the parsed statement boundary. Quoted identifiers can contain semicolons.
fn validate(sql: &str) -> Result<()> {
    ensure!(
        sql.len() <= 65536 && !sql.contains('\0'),
        "SQL_INVALID: invalid query length or NUL"
    );
    let mut chars = sql.chars().peekable();
    let mut started = false;
    let mut ended = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == '-' && chars.next_if_eq(&'-').is_some() {
            for ch in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.next_if_eq(&'*').is_some() {
            loop {
                let ch = chars.next().context("SQL_INVALID: unfinished comment")?;
                if ch == '*' && chars.next_if_eq(&'/').is_some() {
                    break;
                }
            }
            continue;
        }
        ensure!(!ended, "SQL_MULTI_STATEMENT: expected a single query");
        if !started {
            ensure!(c != ';', "SQL_INVALID: empty statement");
            let mut word = c.to_string();
            while let Some(ch) = chars.next_if(|ch| ch.is_ascii_alphabetic()) {
                word.push(ch);
            }
            ensure!(
                matches!(word.to_ascii_lowercase().as_str(), "select" | "with"),
                "SQL_FORBIDDEN: SELECT or WITH only"
            );
            started = true;
        } else if c == ';' {
            ended = true
        } else if matches!(c, '\'' | '"' | '\u{60}' | '[') {
            let end = if c == '[' { ']' } else { c };
            loop {
                let ch = chars.next().context("SQL_INVALID: unfinished quote")?;
                if ch == end && (c == '[' || chars.next_if_eq(&end).is_none()) {
                    break;
                }
            }
        }
    }
    ensure!(started, "SQL_INVALID: empty query");
    Ok(())
}

fn authorize(ctx: AuthContext<'_>) -> Authorization {
    use AuthAction::*;
    let allowed = match ctx.action {
        Select | Recursive => true,
        Read { table_name, .. } => {
            let name = table_name.to_ascii_lowercase();
            !name.starts_with("pragma_")
                || matches!(name.as_str(), "pragma_table_info" | "pragma_table_xinfo")
        }
        Function { function_name } => !matches!(
            function_name.to_ascii_lowercase().as_str(),
            "load_extension"
                | "randomblob"
                | "zeroblob"
                | "writefile"
                | "readfile"
                | "fts3_tokenizer"
                | "eval"
        ),
        Pragma {
            pragma_name: "data_version",
            pragma_value: None,
        } => ctx.database_name == Some("main"),
        Pragma {
            pragma_name: "table_info" | "table_xinfo",
            ..
        } => matches!(ctx.database_name, None | Some("main")),
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

impl Mirror {
    pub fn query(&self, args: &Value, cfg: &Config) -> Result<Output> {
        ensure!(
            !cfg.restricted(),
            "SQL_DISABLED_WITH_CHAT_ALLOWLIST: use chats and messages"
        );
        let cap = cfg.number("TG_SQL_MAX_ROWS", 200).max(1);
        let rows = (args["max_rows"].as_u64().unwrap_or(200) as usize).clamp(1, cap);
        self.read_until(
            args,
            rows,
            cfg.number("TG_SQL_MAX_BYTES", 65536),
            cfg.number("TG_SQL_STEP_LIMIT", 500000),
            Instant::now()
                + Duration::from_secs(cfg.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64),
        )
    }

    #[cfg(test)]
    pub(super) fn read(
        &self,
        args: &Value,
        rows: usize,
        bytes: usize,
        steps: usize,
    ) -> Result<Output> {
        self.read_until(
            args,
            rows,
            bytes,
            steps,
            Instant::now() + Duration::from_secs(55),
        )
    }

    pub(super) fn read_until(
        &self,
        args: &Value,
        rows: usize,
        bytes: usize,
        steps: usize,
        deadline: Instant,
    ) -> Result<Output> {
        let sql = args["sql"]
            .as_str()
            .context("SQL_INVALID: expected SQL string")?;
        validate(sql)?;
        let mut db = Connection::open_with_flags(
            &self.file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .context("MIRROR_UNAVAILABLE: cannot open mirror")?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN")?;
        identity(&db)?;
        // Virtual table construction may request schema authorizations.
        // Connect only these fixed modules before installing the authorizer.
        for table in [
            "messages_fts",
            "transcripts_fts",
            "pragma_table_info",
            "pragma_table_xinfo",
            "json_each",
            "json_tree",
        ] {
            db.prepare(&format!("SELECT * FROM {table} LIMIT 0"))?;
        }
        for (limit, size) in [
            (
                SQLITE_LIMIT_LENGTH,
                bytes.saturating_mul(4).clamp(262144, i32::MAX as usize) as i32,
            ),
            (SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 512),
            (SQLITE_LIMIT_EXPR_DEPTH, 200),
            (SQLITE_LIMIT_SQL_LENGTH, 65536),
            (SQLITE_LIMIT_VARIABLE_NUMBER, 1000),
            (SQLITE_LIMIT_COLUMN, 256),
            (SQLITE_LIMIT_COMPOUND_SELECT, 50),
            (SQLITE_LIMIT_VDBE_OP, 100000),
            (SQLITE_LIMIT_ATTACHED, 0),
            (SQLITE_LIMIT_WORKER_THREADS, 0),
        ] {
            db.set_limit(limit, size)?;
        }
        let mut left = steps;
        db.progress_handler(
            100,
            Some(move || {
                left = left.saturating_sub(100);
                // A tool timeout drops the async join handle. The blocking
                // SQLite worker must release its WAL snapshot independently.
                left == 0 || Instant::now() >= deadline
            }),
        )?;
        db.authorizer(Some(authorize))?;
        execute(&db, sql, &args["params"], rows, bytes).map_err(|error| {
            let Some(e) = error.downcast_ref::<rusqlite::Error>() else {
                return error;
            };
            let msg = e.to_string();
            let code = match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::OperationInterrupted) if Instant::now() >= deadline => {
                    "TIMEOUT"
                }
                Some(rusqlite::ErrorCode::OperationInterrupted) => "SQL_STEP_LIMIT",
                Some(rusqlite::ErrorCode::AuthorizationForStatementDenied) => "SQL_FORBIDDEN",
                _ if msg.contains("not authorized") || msg.contains("prohibited") => {
                    "SQL_FORBIDDEN"
                }
                _ => "SQL_ERROR",
            };
            let hint = if msg.contains("fts5: syntax error")
                || (msg.contains("no such column") && sql.to_ascii_lowercase().contains("fts"))
            {
                " Hint: wrap FTS5 terms containing -, @, :, / or + in double quotes."
            } else {
                ""
            };
            anyhow::anyhow!(
                "{code}: {}{hint}",
                msg.chars().take(256).collect::<String>()
            )
        })
    }
}

fn execute(
    db: &Connection,
    sql: &str,
    bindings: &Value,
    max_rows: usize,
    max_bytes: usize,
) -> Result<Output> {
    let mut stmt = db.prepare(sql)?;
    ensure!(stmt.readonly(), "SQL_FORBIDDEN: query is not read-only");
    let count = stmt.parameter_count();
    match bindings {
        Value::Array(a) => ensure!(a.len() == count, "SQL_INVALID: parameter count mismatch"),
        Value::Object(_) => (),
        Value::Null if count == 0 => (),
        _ => bail!("SQL_INVALID: expected positional or named parameters"),
    }
    for i in 1..=count {
        let v = if bindings.is_array() {
            &bindings[i - 1]
        } else {
            let key = stmt
                .parameter_name(i)
                .context("SQL_INVALID: expected named parameter")?;
            bindings
                .get(&key[1..])
                .or_else(|| bindings.get(key))
                .context("SQL_INVALID: missing named parameter")?
        };
        stmt.raw_bind_parameter(i, scalar(v)?)?;
    }
    let columns = stmt.column_names().map(String::from).collect::<Vec<_>>();
    let mut bytes = serde_json::to_vec(&columns)?.len() + 96;
    ensure!(
        bytes <= max_bytes,
        "SQL_ERROR: column names exceed byte budget"
    );
    let mut cursor = stmt.raw_query();
    let mut rows = Vec::new();
    let mut truncated = false;
    'outer: while let Some(row) = cursor.next()? {
        if rows.len() == max_rows {
            truncated = true;
            break;
        }
        bytes += 3;
        let mut values = Vec::new();
        for i in 0..columns.len() {
            // Avoid cloning and encoding a large cell that cannot fit even
            // before JSON escaping or base64 expansion.
            if matches!(row.get_ref(i)?, ValueRef::Text(s) | ValueRef::Blob(s) if s.len() > max_bytes.saturating_sub(bytes))
            {
                truncated = true;
                break 'outer;
            }
            let v = field(row, i)?;
            bytes += serde_json::to_vec(&v)?.len() + 1;
            if bytes > max_bytes {
                truncated = true;
                break 'outer;
            }
            values.push(v);
        }
        rows.push(values);
    }
    let returned = rows.len();
    Ok(Output::new(json!({"columns":columns,"rows":rows}))
        .with_meta(json!({"returned":returned,"truncated":truncated})))
}
