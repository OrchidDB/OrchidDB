//! Live conformance driver for the public PostgreSQL graph query API.
mod postgres_mapped_tck;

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
        postgres_graph::{GraphError, GraphRows, PostgresGraph},
        postgres_mapped::MappedPostgresGraph,
    },
    session::Query,
};
use postgres_mapped_tck::ApplicationSchema;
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
    mapped: Option<&ApplicationSchema>,
) -> Result<Value, String> {
    if let Some(mapped) = mapped {
        mapped.reset().map_err(|error| error.to_string())?;
    }
    let mut graph = open_graph(db, lean, index, mapped).await?;
    let snapshot = || {
        mapped
            .map_or_else(|| db.snapshot(index), ApplicationSchema::snapshot)
            .map_err(|error| error.to_string())
    };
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
    let before = snapshot()?;
    let result = graph.query(request(scenario.query)).await;
    let after = snapshot()?;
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
    let mut graph = open_graph(db, lean, index, mapped).await?;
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

enum Graph {
    Managed(PostgresGraph<Psql>),
    Mapped(MappedPostgresGraph<Psql>),
}

impl Graph {
    async fn query(&mut self, query: Query) -> Result<GraphRows, GraphError<io::Error>> {
        match self {
            Self::Managed(graph) => graph.query(query).await,
            Self::Mapped(graph) => graph.query(query).await,
        }
    }
}

async fn open_graph(
    db: &Database,
    lean: &Path,
    index: usize,
    mapped: Option<&ApplicationSchema>,
) -> Result<Graph, String> {
    if let Some(mapped) = mapped {
        return mapped.open(lean).await.map(Graph::Mapped);
    }
    let mut graph = db.graph(lean, &format!("case{index}"));
    graph
        .initialize()
        .await
        .map_err(|error| error.to_string())?;
    Ok(Graph::Managed(graph))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let lean = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("expected path to cypher-lean")?,
    );
    let db = Database::create()?;
    let mapped = std::env::args_os()
        .nth(2)
        .is_some_and(|argument| argument == "--mapped");
    let application = mapped
        .then(|| ApplicationSchema::provision(&db))
        .transpose()?;
    for (index, line) in io::stdin().lock().lines().enumerate() {
        let request = serde_json::from_str::<Scenario>(&line?)?;
        let output = scenario(&db, &lean, index, request, application.as_ref())
            .await
            .unwrap_or_else(|error| json!({"error": error}));
        println!("{output}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orchiddb::session::Schema as GraphSchema;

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

    fn app_schema(db: &Database) -> GraphSchema {
        let s = &db.0;
        let people = format!("{s}.people");
        let orgs = format!("{s}.organizations");
        let memberships = format!("{s}.memberships");
        let field = |name, data_type| json!({"name": name, "data_type": data_type});
        GraphSchema::from_value(json!({
            "tables":[
                {"name": people, "columns":[field("tenant","int64"),field("person_id","int64"),
                    field("display_name","string"),field("hits","int64"),field("app_only","string")]},
                {"name": orgs, "columns":[field("tenant","int64"),field("org_id","int64"),field("code","string")]},
                {"name": memberships, "columns":[field("edge_id","int64"),field("tenant","int64"),
                    field("member","int64"),field("organization","int64"),field("roles","list:string")]}
            ],
            "nodes":[
                {"label":"Person","table":people,"id":["tenant","person_id"],
                 "properties":{"tenant":"tenant","name":"display_name","hits":"hits"}},
                {"label":"Organization","table":orgs,"id":["tenant","org_id"],
                 "properties":{"tenant":"tenant","code":"code"}}
            ],
            "edges":[
                {"label":"MEMBER","table":memberships,"id":"edge_id",
                 "source_label":"Person","source":["tenant","member"],
                 "target_label":"Organization","target":["tenant","organization"],
                 "properties":{"roles":"roles"}}
            ]
        })).unwrap()
    }

    fn provision_app(db: &Database) {
        let s = &db.0;
        sql(&format!(
            "CREATE TABLE {s}.people (tenant bigint NOT NULL, person_id bigint GENERATED ALWAYS AS IDENTITY,
                   display_name text NOT NULL, hits bigint CHECK (hits >= 0), app_only text DEFAULT 'preserved',
                   PRIMARY KEY(tenant, person_id), UNIQUE(tenant, display_name));
             CREATE TABLE {s}.organizations (tenant bigint NOT NULL, org_id bigint GENERATED ALWAYS AS IDENTITY,
                   code text NOT NULL, PRIMARY KEY(tenant, org_id), UNIQUE(tenant, code));
             CREATE TABLE {s}.memberships (edge_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                   tenant bigint NOT NULL, member bigint NOT NULL, organization bigint NOT NULL, roles text[],
                   FOREIGN KEY (tenant, member) REFERENCES {s}.people,
                   FOREIGN KEY (tenant, organization) REFERENCES {s}.organizations)"
        )).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires CYPHER_LEAN and a live PostgreSQL connection"]
    async fn merge_writes_application_tables_and_uses_database_generated_composite_keys() {
        let db = Database::create().unwrap();
        provision_app(&db);
        let mut graph = MappedPostgresGraph::new(Psql, lean_binary(), app_schema(&db))
            .await
            .unwrap();
        let query = || {
            Query::cypher(
                "UNWIND [$tenant, $tenant] AS tenant
             MERGE (p:Person {tenant: tenant, name: $name})
                 ON CREATE SET p.hits = 1
                 ON MATCH SET p.hits = p.hits + 1
             MERGE (o:Organization {tenant: tenant, code: 'research'})
             MERGE (p)-[r:MEMBER]->(o)
                 ON CREATE SET r.roles = ['reader', 'writer']
             RETURN p.name, o.code, r.roles",
            )
            .parameter("tenant", 7)
            .parameter("name", "Ada's team")
        };
        let expected = vec![
            json!("Ada's team"),
            json!("research"),
            json!(["reader", "writer"]),
        ];
        assert_eq!(
            graph.query(query()).await.unwrap().rows,
            vec![expected.clone(), expected.clone()]
        );
        assert_eq!(
            graph.query(query()).await.unwrap().rows,
            vec![expected.clone(), expected]
        );
        let s = &db.0;
        let rows = sql(&format!(
            "SELECT json_build_array(p.tenant,p.display_name,p.hits,p.app_only,o.code,m.roles)::text
             FROM {s}.people p JOIN {s}.memberships m ON (p.tenant,p.person_id)=(m.tenant,m.member)
             JOIN {s}.organizations o ON (o.tenant,o.org_id)=(m.tenant,m.organization)"
        ))
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&rows[0]).unwrap(),
            json!([
                7,
                "Ada's team",
                4,
                "preserved",
                "research",
                ["reader", "writer"]
            ])
        );

        let bad = graph
            .query(Query::cypher(
                "MERGE (:Organization {tenant: 7, code: 'new'})
             MERGE (p:Person {tenant: 8, name: 'bad'}) ON CREATE SET p.hits = -1",
            ))
            .await
            .unwrap_err();
        assert!(matches!(bad, GraphError::Sql(_)));
        assert_eq!(
            sql(&format!("SELECT count(*) FROM {s}.organizations")).unwrap(),
            ["1"]
        );
        assert_eq!(
            sql(&format!("SELECT count(*) FROM {s}.people")).unwrap(),
            ["1"]
        );
    }

    struct ConcurrentEdit {
        edit: Option<String>,
    }

    impl SqlSession for ConcurrentEdit {
        type Error = io::Error;
        type Output<'a> = <Psql as SqlSession>::Output<'a>;
        fn dialect(&self) -> SqlDialect {
            SqlDialect::Postgres
        }
        async fn query<'a>(
            &'a mut self,
            work: &CompiledSql,
        ) -> Result<Self::Output<'a>, Self::Error> {
            if work.sql.starts_with("DO ") {
                if let Some(edit) = self.edit.take() {
                    sql(&edit)?;
                }
            }
            let values = sql(&work.sql)?;
            let schema = Arc::new(Schema::new(vec![Field::new(
                "value",
                DataType::Utf8,
                false,
            )]));
            let batch =
                RecordBatch::try_new(schema.clone(), vec![Arc::new(StringArray::from(values))]);
            Ok(RecordBatchIterator::new([batch].into_iter(), schema))
        }
    }

    #[tokio::test]
    #[ignore = "requires CYPHER_LEAN and a live PostgreSQL connection"]
    async fn mapped_merge_detects_a_stale_snapshot_before_writing() {
        let db = Database::create().unwrap();
        provision_app(&db);
        let table = format!("{}.people", db.0);
        let session = ConcurrentEdit {
            edit: Some(format!(
                "INSERT INTO {table}(tenant,display_name,hits) VALUES(3,'Ada',5)"
            )),
        };
        let mut graph = MappedPostgresGraph::new(session, lean_binary(), app_schema(&db))
            .await
            .unwrap();
        let query = || {
            Query::cypher(
                "MERGE (p:Person {tenant: 3, name: 'Ada'}) ON CREATE SET p.hits = 1
             ON MATCH SET p.hits = p.hits + 1 RETURN p.hits",
            )
        };
        let error = graph.query(query()).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("mapped graph changed concurrently")
        );
        assert_eq!(
            graph.query(query()).await.unwrap().rows,
            vec![vec![json!(6)]]
        );
        assert_eq!(sql(&format!("SELECT hits FROM {table}")).unwrap(), ["6"]);
    }

    #[tokio::test]
    #[ignore = "requires CYPHER_LEAN and a live PostgreSQL connection"]
    async fn mapped_merge_creates_a_required_foreign_key_relationship_with_its_nodes() {
        let db = Database::create().unwrap();
        let s = &db.0;
        let employees = format!("{s}.employees");
        let offices = format!("{s}.offices");
        sql(&format!(
            "CREATE TABLE {offices}(tenant bigint NOT NULL, oid bigint GENERATED ALWAYS AS IDENTITY,
                code text NOT NULL, PRIMARY KEY(tenant,oid));
             CREATE TABLE {employees}(tenant bigint NOT NULL, eid bigint GENERATED ALWAYS AS IDENTITY,
                badge text NOT NULL, oid bigint NOT NULL, desk text, PRIMARY KEY(tenant,eid),
                FOREIGN KEY(tenant,oid) REFERENCES {offices})"
        )).unwrap();
        let c = |name, data_type, nullable| json!({"name": name, "data_type": data_type, "nullable": nullable});
        let schema = GraphSchema::from_value(json!({
            "tables":[
                {"name":employees,"columns":[c("tenant","int64",false),c("eid","int64",false),
                    c("badge","string",false),c("oid","int64",false),c("desk","string",true)]},
                {"name":offices,"columns":[c("tenant","int64",false),c("oid","int64",false),
                    c("code","string",false)]}
            ],
            "nodes":[
                {"label":"Employee","table":employees,"id":["tenant","eid"],
                 "properties":{"tenant":"tenant","badge":"badge"}},
                {"label":"Office","table":offices,"id":["tenant","oid"],
                 "properties":{"tenant":"tenant","code":"code"}}
            ],
            "edges":[{
                "label":"LOCATED","table":employees,"id":["tenant","eid"],"foreign_key":"src",
                "source_label":"Employee","source":["tenant","eid"],
                "target_label":"Office","target":["tenant","oid"],"properties":{"desk":"desk"}
            }]
        }))
        .unwrap();
        let mut graph = MappedPostgresGraph::new(Psql, lean_binary(), schema)
            .await
            .unwrap();
        let query = || {
            Query::cypher(
            "MERGE (e:Employee {tenant: 42, badge: 'A'})-[r:LOCATED]->(o:Office {tenant: 42, code: 'HQ'})
                ON CREATE SET r.desk = 'A1'
                ON MATCH SET r.desk = 'A2'
             RETURN r.desk, o.code"
        )
        };
        assert_eq!(
            graph.query(query()).await.unwrap().rows,
            vec![vec![json!("A1"), json!("HQ")]]
        );
        assert_eq!(
            graph.query(query()).await.unwrap().rows,
            vec![vec![json!("A2"), json!("HQ")]]
        );
        assert_eq!(
            sql(&format!(
                "SELECT e.badge || ':' || e.desk || ':' || o.code FROM {employees} e
             JOIN {offices} o USING (tenant,oid)"
            ))
            .unwrap(),
            ["A:A2:HQ"]
        );
    }
}
