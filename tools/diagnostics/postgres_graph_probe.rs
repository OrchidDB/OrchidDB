//! Live conformance driver for the public PostgreSQL graph query API.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use arrow::{
    array::StringArray,
    datatypes::{DataType, Field, Schema},
    record_batch::{RecordBatch, RecordBatchIterator},
};
use orchiddb::{
    compiler::CompiledSql,
    execution::{
        SqlDialect, SqlSession,
        postgres_graph::{GraphError, PostgresGraph},
    },
    session::Query,
};
use serde::Deserialize;
use serde_json::{Value, json};

struct Psql;

fn sql(command: &str) -> Result<Vec<String>, io::Error> {
    let mut child = Command::new("psql")
        .args(["-X", "-qAt", "-w", "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = writeln!(child.stdin.take().unwrap(), "{command};");
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    written?;
    let stdout = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    Ok(stdout.lines().map(str::to_owned).collect())
}

impl SqlSession for Psql {
    type Error = io::Error;
    type Output<'a> =
        RecordBatchIterator<std::array::IntoIter<Result<RecordBatch, arrow::error::ArrowError>, 1>>;

    fn dialect(&self) -> SqlDialect {
        SqlDialect::Postgres
    }

    async fn query<'a>(&'a mut self, work: &CompiledSql) -> Result<Self::Output<'a>, Self::Error> {
        let rows = sql(&work.sql)?;
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Utf8,
            false,
        )]));
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(StringArray::from(rows))]);
        Ok(RecordBatchIterator::new([batch].into_iter(), schema))
    }
}

struct Database(String);

impl Database {
    fn create() -> Result<Self, io::Error> {
        let schema = format!(
            "orchid_lean_merge_{}_{:x}",
            std::process::id(),
            rand::random::<u32>()
        );
        sql(&format!(
            "BEGIN; CREATE SCHEMA {schema}; CREATE TABLE {schema}.graphs \
             (name text PRIMARY KEY, revision bigint NOT NULL, payload text NOT NULL); COMMIT"
        ))?;
        Ok(Self(schema))
    }

    fn graph(&self, lean: &Path, name: &str) -> PostgresGraph<Psql> {
        PostgresGraph::new(Psql, lean, &self.0, "graphs", name).unwrap()
    }

    fn snapshot(&self, index: usize) -> Result<Value, io::Error> {
        let rows = sql(&format!(
            "SELECT payload FROM {}.graphs WHERE name = 'case{index}'",
            self.0
        ))?;
        let [row] = rows.as_slice() else {
            return Err(io::Error::other("missing test graph"));
        };
        serde_json::from_str(row).map_err(io::Error::other)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Err(error) = sql(&format!("DROP SCHEMA {} CASCADE", self.0)) {
            eprintln!("clean up conformance database schema: {error}");
        }
    }
}

#[derive(Deserialize)]
struct Scenario {
    query: String,
    setup: Vec<String>,
    params: BTreeMap<String, Value>,
    controls: Vec<String>,
}

fn observations(snapshot: &Value) -> BTreeMap<&'static str, BTreeSet<String>> {
    let mut sets = BTreeMap::from([
        ("nodes", BTreeSet::new()),
        ("relationships", BTreeSet::new()),
        ("labels", BTreeSet::new()),
        ("properties", BTreeSet::new()),
    ]);
    for kind in ["nodes", "relationships"] {
        for record in snapshot[kind].as_array().into_iter().flatten() {
            sets.get_mut(kind).unwrap().insert(record["id"].to_string());
            for label in record["labels"].as_array().into_iter().flatten() {
                sets.get_mut("labels").unwrap().insert(label.to_string());
            }
            for property in record["properties"].as_array().into_iter().flatten() {
                let identity = json!([kind, record["id"], property]);
                sets.get_mut("properties")
                    .unwrap()
                    .insert(identity.to_string());
            }
        }
    }
    sets
}

fn encode_error(error: GraphError<io::Error>) -> Value {
    match error {
        GraphError::Parse { code, message } => {
            json!({"parse_error": message, "parse_error_code": code})
        }
        GraphError::Compile(code) => json!({"compile_error": code}),
        GraphError::Runtime { code, message } => {
            json!({"runtime_error": message, "runtime_error_code": code})
        }
        remaining => json!({"error": remaining.to_string()}),
    }
}

async fn scenario(
    db: &Database,
    lean: &Path,
    index: usize,
    scenario: Scenario,
) -> Result<Value, String> {
    let mut graph = db.graph(lean, &format!("case{index}"));
    graph
        .initialize()
        .await
        .map_err(|error| error.to_string())?;
    let request = |source| {
        let mut query = Query::cypher(source);
        query.parameters = scenario.params.clone();
        query
    };
    for setup in scenario.setup {
        graph
            .query(request(setup))
            .await
            .map_err(|error| format!("fixture: {error}"))?;
    }
    let before = db.snapshot(index).map_err(|error| error.to_string())?;
    let result = graph.query(request(scenario.query)).await;
    let after = db.snapshot(index).map_err(|error| error.to_string())?;
    let mut reply = match result {
        Ok(rows) => serde_json::to_value(rows).map_err(|error| error.to_string())?,
        Err(error) if before == after => return Ok(encode_error(error)),
        Err(error) => return Err(format!("a failing query changed PostgreSQL state: {error}")),
    };
    let before = observations(&before);
    let after = observations(&after);
    let mut effects = BTreeMap::new();
    for key in before.keys() {
        effects.insert(
            format!("+{key}"),
            after[key].difference(&before[key]).count(),
        );
        effects.insert(
            format!("-{key}"),
            before[key].difference(&after[key]).count(),
        );
    }
    reply["effects"] = json!(effects);
    // Reopen the graph so control queries must obtain their state from PostgreSQL.
    let mut graph = db.graph(lean, &format!("case{index}"));
    let mut controls = Vec::new();
    for source in scenario.controls {
        let control = graph
            .query(request(source))
            .await
            .map_err(|error| format!("control: {error}"))?;
        controls.push(control);
    }
    reply["controls"] = json!(controls);
    Ok(reply)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let lean = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("expected path to cypher-lean")?,
    );
    let db = Database::create()?;
    for (index, line) in io::stdin().lock().lines().enumerate() {
        let request = serde_json::from_str::<Scenario>(&line?)?;
        let output = scenario(&db, &lean, index, request)
            .await
            .unwrap_or_else(|error| json!({"error": error}));
        println!("{output}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lean_binary() -> PathBuf {
        PathBuf::from(
            std::env::var_os("CYPHER_LEAN").expect("set CYPHER_LEAN to the Lean executable"),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires CYPHER_LEAN and a live PostgreSQL connection"]
    async fn writes_are_atomic_and_concurrent_merges_observe_committed_changes() {
        let lean = lean_binary();
        let db = Database::create().unwrap();
        let mut graph = db.graph(&lean, "case0");
        graph.initialize().await.unwrap();
        let mut jobs = Vec::new();
        for _ in 0..8 {
            let mut writer = db.graph(&lean, "case0");
            jobs.push(tokio::spawn(async move {
                writer.query(Query::cypher(
                    "MERGE (p:Person {id: 7}) ON CREATE SET p.hits = 1 ON MATCH SET p.hits = p.hits + 1"
                )).await.unwrap();
            }));
        }
        for job in jobs {
            job.await.unwrap();
        }
        let state = db.snapshot(0).unwrap();
        assert_eq!(state["nodes"].as_array().unwrap().len(), 1);
        let rows = graph
            .query(Query::cypher("MATCH (p:Person) RETURN p.hits"))
            .await
            .unwrap();
        assert_eq!(rows.rows, vec![vec![json!(8)]]);
        let error = graph
            .query(Query::cypher("MERGE (:Mark) MERGE (:Other {k: null})"))
            .await
            .unwrap_err();
        assert!(matches!(error, GraphError::Runtime { .. }));
        assert_eq!(db.snapshot(0).unwrap(), state);
        let rows = graph.query(Query::cypher(
            "MATCH (p:Person) WITH id(p) AS original, p DELETE p MERGE (q:Person {id: 7}) RETURN id(q) > original"
        )).await.unwrap();
        assert_eq!(rows.rows, vec![vec![json!(true)]]);
    }

    #[tokio::test]
    #[ignore = "requires CYPHER_LEAN and a live PostgreSQL connection"]
    async fn a_reopened_graph_preserves_property_types_and_parameters() {
        let lean = lean_binary();
        let db = Database::create().unwrap();
        let mut graph = db.graph(&lean, "case0");
        graph.initialize().await.unwrap();
        let data = "☃'\\\n\0";
        graph
            .query(
                Query::cypher(
                    "MERGE (p:Person {id: $id})
             SET p.list = $list, p.payload = $data['$bits'], p.f = $float,
                 p.ts = datetime('2015-07-21T21:40:32.123456789+01:00')",
                )
                .parameter("id", 7)
                .parameter("data", json!({"$bits": data}))
                .parameter("list", json!([1, 2]))
                .parameter("float", json!(-0.0f64)),
            )
            .await
            .unwrap();
        let mut reopened = db.graph(&lean, "case0");
        let rows = reopened
            .query(
                Query::cypher(
                    "MATCH (p:Person {id: $id}) RETURN p.ts.nanosecond, p.payload, p.list, p.f",
                )
                .parameter("id", 7),
            )
            .await
            .unwrap();
        assert_eq!(
            rows.rows,
            vec![vec![
                json!(123456789),
                json!(data),
                json!([1, 2]),
                json!({"$bits": (-0.0f64).to_bits().to_string()}),
            ]]
        );
    }
}
