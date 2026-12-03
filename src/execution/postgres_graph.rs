//! Managed Cypher graphs on caller-owned PostgreSQL sessions.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use arrow::array::{Array, LargeStringArray, StringArray, StringViewArray};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ExecutionError, SqlDialect, SqlSession, execute};
use crate::{compiler::CompiledSql, session::Query};

#[derive(Debug, thiserror::Error)]
pub enum GraphError<E> {
    #[error("Cypher parse error ({code}): {message}")]
    Parse { code: String, message: String },
    #[error("Cypher compile error: {0}")]
    Compile(String),
    #[error("Cypher runtime error: {message}")]
    Runtime {
        code: Option<String>,
        message: String,
    },
    #[error("PostgreSQL graph: {0}")]
    Graph(String),
    #[error(transparent)]
    Sql(#[from] ExecutionError<E>),
    #[error("graph changed concurrently; retry the query")]
    Conflict,
}

/// Column names and ordered rows. Graph values and exact floats retain the
/// tagged JSON representation returned by the Lean evaluator.
#[derive(Debug, Deserialize, Serialize)]
pub struct GraphRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// A graph registered in a PostgreSQL state table. The supplied session uses
/// autocommit, so each revision check and replacement commits as one statement.
pub struct PostgresGraph<S> {
    session: S,
    lean: PathBuf,
    table: String,
    name: String,
}

impl<S: SqlSession> PostgresGraph<S> {
    /// Register a graph name and its storage before executing Cypher queries.
    /// The caller provisions the state table and grants the session access.
    pub fn new(
        session: S,
        lean: impl AsRef<Path>,
        schema: &str,
        table: &str,
        name: &str,
    ) -> Result<Self, GraphError<S::Error>> {
        if session.dialect() != SqlDialect::Postgres {
            return Err(GraphError::Graph("a PostgreSQL session is required".into()));
        }
        let identifier = |value: &str| {
            if value.is_empty() || value.len() > 63 || value.contains('\0') {
                return Err(GraphError::Graph("invalid PostgreSQL identifier".into()));
            }
            Ok(SqlDialect::Postgres.quote_ident(value))
        };
        if name.contains('\0') {
            return Err(GraphError::Graph("a graph name cannot contain NUL".into()));
        }
        Ok(Self {
            session,
            lean: lean.as_ref().to_owned(),
            table: format!("{}.{}", identifier(schema)?, identifier(table)?),
            name: text(name),
        })
    }

    /// Create the named graph if it does not exist.
    pub async fn initialize(&mut self) -> Result<(), GraphError<S::Error>> {
        let sql = format!(
            "WITH initialized AS (INSERT INTO {} (name, revision, payload) \
             VALUES ({}, 0, 'null') ON CONFLICT (name) DO NOTHING RETURNING name) \
             SELECT 'initialized'::text AS value FROM initialized",
            self.table, self.name
        );
        cell(&mut self.session, sql).await?;
        Ok(())
    }

    /// Execute Cypher through Lean. A graph replacement is conditional on the
    /// revision Lean read, so concurrent queries cannot overwrite each other.
    pub async fn query(&mut self, query: Query) -> Result<GraphRows, GraphError<S::Error>> {
        let evaluator = Evaluator::new(&self.lean, query)?;
        for _ in 0..32 {
            let read = format!(
                "SELECT json_build_array(revision, payload)::text AS value FROM {} WHERE name = {}",
                self.table, self.name
            );
            let stored = cell(&mut self.session, read)
                .await?
                .ok_or_else(|| GraphError::Graph("graph has not been initialized".into()))?;
            let (revision, payload): (i64, String) = serde_json::from_str(&stored)
                .map_err(|error| GraphError::Graph(error.to_string()))?;
            let state: Value = serde_json::from_str(&payload)
                .map_err(|error| GraphError::Graph(error.to_string()))?;
            let (result, next) = evaluator.run(state).await?;
            let Some(next) = next else {
                return Ok(result);
            };
            let write = format!(
                "UPDATE {} SET revision = revision + 1, payload = {} \
                 WHERE name = {} AND revision = {revision} RETURNING revision::text AS value",
                self.table,
                text(&next.to_string()),
                self.name
            );
            if cell(&mut self.session, write).await?.is_some() {
                return Ok(result);
            }
        }
        Err(GraphError::Conflict)
    }

    pub fn into_session(self) -> S {
        self.session
    }
}

pub(super) struct Evaluator {
    lean: PathBuf,
    source: String,
    parameters: serde_json::Map<String, Value>,
    seed: u64,
}

impl Evaluator {
    pub(super) fn new<E>(lean: &Path, query: Query) -> Result<Self, GraphError<E>> {
        if query.language != "cypher" || query.authorization.is_some() {
            return Err(GraphError::Graph(
                "this graph accepts Cypher with authorization enforced by the PostgreSQL session"
                    .into(),
            ));
        }
        let parameters = query
            .parameters
            .iter()
            .map(|(name, value)| Ok((name.clone(), parameter(value)?)))
            .collect::<Result<serde_json::Map<_, _>, String>>()
            .map_err(GraphError::Graph)?;
        Ok(Self {
            lean: lean.to_owned(),
            source: query.text,
            parameters,
            seed: rand::random(),
        })
    }

    pub(super) async fn run<E>(
        &self,
        state: Value,
    ) -> Result<(GraphRows, Option<Value>), GraphError<E>> {
        let request = json!({
            "query": self.source, "params": self.parameters, "seed": self.seed, "state": state,
        });
        let executable = self.lean.clone();
        let mut reply = tokio::task::spawn_blocking(move || run_lean(&executable, &request))
            .await
            .map_err(|error| GraphError::Graph(error.to_string()))?
            .map_err(GraphError::Graph)?;
        if let Some(message) = reply["parse_error"].as_str() {
            return Err(GraphError::Parse {
                code: reply["parse_error_code"]
                    .as_str()
                    .unwrap_or("UnexpectedSyntax")
                    .to_owned(),
                message: message.to_owned(),
            });
        }
        if let Some(code) = reply["compile_error"].as_str() {
            return Err(GraphError::Compile(code.to_owned()));
        }
        if let Some(message) = reply["runtime_error"].as_str() {
            return Err(GraphError::Runtime {
                code: reply["runtime_error_code"].as_str().map(str::to_owned),
                message: message.to_owned(),
            });
        }
        let next = reply
            .as_object_mut()
            .and_then(|fields| fields.remove("state"));
        let result: GraphRows =
            serde_json::from_value(reply).map_err(|error| GraphError::Graph(error.to_string()))?;
        Ok((result, next))
    }
}

pub(super) fn work(sql: String, returns_value: bool) -> CompiledSql {
    CompiledSql {
        version: 1,
        dialect: "postgres".into(),
        sql,
        logical_plan: String::new(),
        fields: if returns_value {
            vec!["value".into()]
        } else {
            Vec::new()
        },
        result_form: "rows".into(),
        field_types: if returns_value {
            vec![Some("string".into())]
        } else {
            Vec::new()
        },
        execution_plan: None,
        execution_engine: None,
        transfers: Vec::new(),
        rule_trace: Vec::new(),
        constraint_proofs: Vec::new(),
        layout_selections: Vec::new(),
        representation_selections: Vec::new(),
        plan_estimates: Vec::new(),
        statistics_usage: None,
        optimizer_decisions: Vec::new(),
    }
}

pub(super) async fn cell<S: SqlSession>(
    session: &mut S,
    sql: String,
) -> Result<Option<String>, GraphError<S::Error>> {
    let work = work(sql, true);
    let output = execute(session, &work).await?;
    let mut value = None;
    for batch in output {
        let batch = batch.map_err(|error| GraphError::Graph(error.to_string()))?;
        if batch.num_rows() == 0 {
            continue;
        }
        if value.is_some() || batch.num_rows() != 1 || batch.num_columns() != 1 {
            return Err(GraphError::Graph(
                "unexpected state query result shape".into(),
            ));
        }
        let array = batch.column(0).as_any();
        value = array
            .downcast_ref::<StringArray>()
            .filter(|a| a.is_valid(0))
            .map(|a| a.value(0).to_owned())
            .or_else(|| {
                array
                    .downcast_ref::<LargeStringArray>()
                    .filter(|a| a.is_valid(0))
                    .map(|a| a.value(0).to_owned())
            })
            .or_else(|| {
                array
                    .downcast_ref::<StringViewArray>()
                    .filter(|a| a.is_valid(0))
                    .map(|a| a.value(0).to_owned())
            });
        if value.is_none() {
            return Err(GraphError::Graph(
                "expected a non-null PostgreSQL text result".into(),
            ));
        }
    }
    Ok(value)
}

pub(super) fn parameter(value: &Value) -> Result<Value, String> {
    Ok(match value {
        Value::Object(map) => {
            let entries = map
                .iter()
                .map(|(key, value)| Ok((key, parameter(value)?)))
                .collect::<Result<Vec<_>, String>>()?;
            json!({"map": {"entries": entries}})
        }
        Value::Array(values) => {
            let values = values
                .iter()
                .map(parameter)
                .collect::<Result<Vec<_>, _>>()?;
            json!({"list": {"values": values}})
        }
        Value::Number(number) if number.as_str().contains(['.', 'e', 'E']) => {
            let float = number
                .as_f64()
                .ok_or("Cypher floating-point parameter is out of range")?;
            json!({"$bits": float.to_bits().to_string()})
        }
        Value::Number(number) if !number.is_i64() => {
            return Err("Cypher integer parameter is outside the signed 64-bit range".into());
        }
        _ => value.clone(),
    })
}

pub(super) fn text(value: &str) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(value.len() * 2);
    for byte in value.bytes() {
        write!(&mut hex, "{byte:02x}").expect("write to string");
    }
    format!("convert_from(decode('{hex}', 'hex'), 'UTF8')")
}

fn run_lean(executable: &Path, request: &Value) -> Result<Value, String> {
    let mut child = Command::new(executable)
        .arg("--execute-snapshot")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start Lean evaluator: {error}"))?;
    let input = request.to_string();
    let write = child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Lean evaluator: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    write.map_err(|error| error.to_string())?;
    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())
}
