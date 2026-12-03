//! Cypher writes against physical PostgreSQL tables registered in a graph schema.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    SqlDialect, SqlSession, execute,
    postgres_graph::{Evaluator, GraphError, GraphRows, cell, parameter, text, work},
};
use crate::{
    compiler::{CompileRequest, Table},
    ir::rel::mapping::{ForeignKeyEndpoint, KeyColumns},
    session::{Query, Schema},
};

/// A Cypher connection to application-owned PostgreSQL tables. Node labels,
/// relationship types, properties and physical keys come from the registered schema.
pub struct MappedPostgresGraph<S> {
    session: S,
    lean: PathBuf,
    layout: Layout,
}

impl<S: SqlSession> MappedPostgresGraph<S> {
    /// Register the existing OrchidDB graph schema with a PostgreSQL session.
    /// Use an autocommit session at READ COMMITTED isolation for writes.
    pub async fn new(
        session: S,
        lean: impl AsRef<Path>,
        schema: Schema,
    ) -> Result<Self, GraphError<S::Error>> {
        if session.dialect() != SqlDialect::Postgres {
            return Err(GraphError::Graph("a PostgreSQL session is required".into()));
        }
        let schema = schema.resolve().await.map_err(GraphError::Graph)?;
        let request = schema
            .request("postgres", &Query::cypher("RETURN 1"))
            .map_err(GraphError::Graph)?;
        let layout = Layout::new(request).map_err(GraphError::Graph)?;
        Ok(Self {
            session,
            lean: lean.as_ref().to_owned(),
            layout,
        })
    }

    /// Run Cypher against the registered tables. PostgreSQL checks the input
    /// snapshot again with the tables locked before applying any writes.
    pub async fn query(&mut self, query: Query) -> Result<GraphRows, GraphError<S::Error>> {
        let evaluator = Evaluator::new(&self.lean, query)?;
        let projection = self.layout.projection();
        let raw = cell(
            &mut self.session,
            format!("SELECT ({projection})::text AS value"),
        )
        .await?
        .ok_or_else(|| GraphError::Graph("missing mapped graph snapshot".into()))?;
        let before = self.layout.snapshot(&raw).map_err(GraphError::Graph)?;
        let (result, new) = evaluator.run(json!(&before.graph)).await?;
        if let Some(new) = new {
            let after = serde_json::from_value(new)
                .map_err(|error| GraphError::Graph(error.to_string()))?;
            if let Some(sql) = self
                .layout
                .mutation(&before, after, &raw, &projection)
                .map_err(GraphError::Graph)?
            {
                let output = execute(&mut self.session, &work(sql, false)).await?;
                for batch in output {
                    batch.map_err(|error| GraphError::Graph(error.to_string()))?;
                }
            }
        }
        Ok(result)
    }

    pub fn into_session(self) -> S {
        self.session
    }
}

type Columns = BTreeMap<String, String>;
type PhysicalRow = Map<String, Value>;
type Properties = Vec<(String, Value)>;
type Assignments = BTreeMap<String, String>;

struct Relation {
    table: String,
    key: Vec<String>,
    properties: Columns,
    types: Columns,
    columns: BTreeSet<String>,
    nullable: BTreeSet<String>,
}

struct Nodes {
    labels: BTreeSet<String>,
    labels_column: Option<String>,
    relation: Relation,
}

struct Edges {
    name: String,
    source_label: String,
    target_label: String,
    source: Vec<String>,
    target: Vec<String>,
    relation: Relation,
    owner: Option<ForeignKeyEndpoint>,
}

struct Layout {
    nodes: Vec<Nodes>,
    edges: Vec<Edges>,
}

#[derive(Serialize, Deserialize)]
struct Graph {
    format: u8,
    next_id: u64,
    nodes: Vec<Vertex>,
    relationships: Vec<Edge>,
}

#[derive(Serialize, Deserialize)]
struct Vertex {
    id: u64,
    labels: BTreeSet<String>,
    properties: Properties,
}

#[derive(Serialize, Deserialize)]
struct Edge {
    id: u64,
    #[serde(rename = "type")]
    name: String,
    src: u64,
    dst: u64,
    properties: Properties,
}

struct Before {
    graph: Graph,
    nodes: BTreeMap<u64, (usize, Vec<Value>)>,
    edges: BTreeMap<u64, (usize, Vec<Value>)>,
}

fn quoted(name: &str) -> Result<String, String> {
    if name.is_empty() || name.len() > 63 || name.contains('\0') {
        return Err(format!("invalid PostgreSQL identifier {name:?}"));
    }
    Ok(SqlDialect::Postgres.quote_ident(name))
}

fn table_name(name: &str) -> Result<String, String> {
    use datafusion::common::TableReference;
    let reference = TableReference::from(name);
    match reference {
        TableReference::Full { .. } => {
            Err("mapped writes require tables on the current PostgreSQL database".into())
        }
        TableReference::Bare { table } => quoted(&table),
        TableReference::Partial { schema, table } => {
            Ok(format!("{}.{}", quoted(&schema)?, quoted(&table)?))
        }
    }
}

fn column(name: &str) -> String {
    SqlDialect::Postgres.quote_ident(name)
}

impl Relation {
    fn new(
        tables: &[Table],
        name: &str,
        key: &KeyColumns,
        properties: Columns,
        extra: &[&KeyColumns],
    ) -> Result<Self, String> {
        key.validate().map_err(|error| error.to_string())?;
        let table = table_name(name)?;
        let schema = tables
            .iter()
            .find(|item| item.name == name)
            .ok_or_else(|| format!("missing table schema for {name}"))?;
        if schema
            .engine
            .as_deref()
            .is_some_and(|engine| engine != "postgres")
        {
            return Err(format!("{name} is registered on another engine"));
        }
        let types: Columns = schema
            .columns
            .iter()
            .map(|item| (item.name.clone(), item.data_type.clone()))
            .collect();
        let nullable = schema
            .columns
            .iter()
            .filter(|item| item.nullable)
            .map(|item| item.name.clone())
            .collect();
        let columns: BTreeSet<_> = key
            .columns()
            .iter()
            .chain(properties.values())
            .chain(extra.iter().flat_map(|key| key.columns()))
            .cloned()
            .collect();
        for physical in &columns {
            quoted(physical)?;
            if !types.contains_key(physical) {
                return Err(format!(
                    "column {physical} is missing from the schema for {name}"
                ));
            }
        }
        Ok(Self {
            table,
            key: key.columns().to_vec(),
            properties,
            types,
            columns,
            nullable,
        })
    }

    fn projection(&self) -> String {
        let columns = self
            .columns
            .iter()
            .map(|name| column(name))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "(SELECT COALESCE(jsonb_agg(to_jsonb(mapped) ORDER BY to_jsonb(mapped)::text COLLATE \"C\"), '[]'::jsonb) \
             FROM (SELECT {columns} FROM {}) AS mapped)",
            self.table
        )
    }

    fn properties(&self, row: &PhysicalRow) -> Result<Properties, String> {
        self.properties
            .iter()
            .filter_map(|(property, physical)| {
                let value = row.get(physical)?;
                (!value.is_null()).then(|| {
                    from_postgres(value, &self.types[physical])
                        .map(|value| (property.clone(), value))
                })
            })
            .collect()
    }

    fn identity(&self, row: &PhysicalRow) -> Result<Vec<Value>, String> {
        let values = key_parts(row, &self.key);
        if values.iter().any(Value::is_null) {
            return Err(format!("null element key in {}", self.table));
        }
        Ok(values)
    }

    fn changes(
        &self,
        old: Option<&Properties>,
        new: &Properties,
        fixed: &[String],
    ) -> Result<PhysicalRow, String> {
        let next: BTreeMap<_, _> = new.iter().map(|(k, v)| (k.as_str(), v)).collect();
        for name in next.keys() {
            if !self.properties.contains_key(*name) {
                return Err(format!("unmapped property {name:?} on {}", self.table));
            }
        }
        let prior: BTreeMap<_, _> = old
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        let mut out = Map::new();
        for (name, physical) in &self.properties {
            let before = prior.get(name.as_str()).copied().unwrap_or(&Value::Null);
            let after = next.get(name.as_str()).copied().unwrap_or(&Value::Null);
            if before == after {
                continue;
            }
            if old.is_some() && fixed.contains(physical) {
                return Err(format!(
                    "cannot change physical identity or endpoint column {physical:?} on {}",
                    self.table
                ));
            }
            let value = to_postgres(after)?;
            if out
                .insert(physical.clone(), value.clone())
                .is_some_and(|previous| previous != value)
            {
                return Err(format!(
                    "conflicting values for column {physical:?} on {}",
                    self.table
                ));
            }
        }
        Ok(out)
    }

    fn record_from(&self, expression: &str) -> String {
        format!("jsonb_populate_record(NULL::{}, {expression})", self.table)
    }

    fn key_test(&self) -> String {
        self.key
            .iter()
            .map(|key| {
                let key = column(key);
                format!("existing.{key} IS NOT DISTINCT FROM address.{key}")
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    fn delete(&self, key: &[Value]) -> String {
        let key = self.record_from(&json_sql(Value::Object(
            self.key.iter().cloned().zip(key.iter().cloned()).collect(),
        )));
        format!(
            "DELETE FROM {} AS existing USING {key} AS address WHERE {};\n",
            self.table,
            self.key_test()
        )
    }

    fn update(&self, key: &[Value], data: PhysicalRow) -> Option<String> {
        let address = json_sql(Value::Object(
            self.key.iter().cloned().zip(key.iter().cloned()).collect(),
        ));
        self.update_from(&address, as_expressions(data))
    }

    fn update_from(&self, key: &str, data: Assignments) -> Option<String> {
        if data.is_empty() {
            return None;
        }
        let assignments = data
            .keys()
            .map(|name| {
                let name = column(name);
                format!("{name} = incoming.{name}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let address = self.record_from(key);
        let incoming = self.record_from(&object_expression(&data));
        Some(format!(
            "UPDATE {} AS existing SET {assignments} FROM {address} AS address, {incoming} AS incoming WHERE {};\n",
            self.table,
            self.key_test()
        ))
    }

    fn insert(&self, data: Assignments, into_id: Option<u64>) -> String {
        let mut sql = if data.is_empty() {
            format!("INSERT INTO {} DEFAULT VALUES", self.table)
        } else {
            let columns = data
                .keys()
                .map(|key| column(key))
                .collect::<Vec<_>>()
                .join(", ");
            let incoming = self.record_from(&object_expression(&data));
            format!(
                "INSERT INTO {} ({columns}) SELECT {columns} FROM {incoming}",
                self.table
            )
        };
        if let Some(id) = into_id {
            let columns = self
                .key
                .iter()
                .map(|key| column(key))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                sql,
                " RETURNING jsonb_build_array({columns}) INTO STRICT generated_key;"
            )
            .unwrap();
            writeln!(
                sql,
                "identities := identities || jsonb_build_object('{id}', generated_key);"
            )
            .unwrap();
        } else {
            sql.push_str(";\n");
        }
        sql
    }
}

fn key_parts(row: &PhysicalRow, keys: &[String]) -> Vec<Value> {
    keys.iter()
        .map(|name| row.get(name).cloned().unwrap_or(Value::Null))
        .collect()
}

fn json_sql(value: Value) -> String {
    format!("{}::jsonb", text(&value.to_string()))
}

fn key_string(values: &[Value]) -> String {
    serde_json::to_string(values).expect("serialize physical key")
}

fn element_id(kind: &str, table: &str, key: &str) -> u64 {
    let input = json!([kind, table, key]).to_string();
    let hash = Sha256::digest(input);
    u64::from_be_bytes(hash[..8].try_into().unwrap()) & ((1u64 << 62) - 1)
}

fn from_postgres(value: &Value, ty: &str) -> Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    if let Some(ty) = ty.strip_prefix("list:") {
        let values = value
            .as_array()
            .ok_or("expected a PostgreSQL array")?
            .iter()
            .map(|value| from_postgres(value, ty))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(json!({"list": {"values": values}}));
    }
    if matches!(ty, "float32" | "float64") || ty.starts_with("decimal:") {
        let float = if let Some(value) = value.as_str() {
            value.parse::<f64>().map_err(|error| error.to_string())?
        } else {
            value
                .as_f64()
                .ok_or("expected a PostgreSQL numeric value")?
        };
        return Ok(json!({"$bits": float.to_bits().to_string()}));
    }
    let tag = if ty.starts_with("timestamptz") {
        Some("$datetime")
    } else if ty.starts_with("timestamp") {
        Some("$localdatetime")
    } else if ty == "date" {
        Some("$date")
    } else if matches!(ty, "time" | "time_s" | "time_ms" | "time_ns") {
        Some("$localtime")
    } else {
        None
    };
    if let Some(tag) = tag {
        return Ok(json!({(tag): value}));
    }
    parameter(value)
}

fn to_postgres(value: &Value) -> Result<Value, String> {
    let Value::Object(tag) = value else {
        return Ok(value.clone());
    };
    if tag.len() != 1 {
        return Err("invalid encoded Cypher property".into());
    }
    let (kind, body) = tag.iter().next().expect("one property tag");
    match kind.as_str() {
        "list" => Ok(Value::Array(
            body["values"]
                .as_array()
                .ok_or("invalid Cypher list")?
                .iter()
                .map(to_postgres)
                .collect::<Result<_, _>>()?,
        )),
        "map" => {
            let entries: Vec<(String, Value)> =
                serde_json::from_value(body["entries"].clone()).map_err(|e| e.to_string())?;
            Ok(Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| Ok((key, to_postgres(&value)?)))
                    .collect::<Result<_, String>>()?,
            ))
        }
        "$bits" => {
            let bits = body
                .as_str()
                .ok_or("invalid Cypher float")?
                .parse::<u64>()
                .map_err(|e| e.to_string())?;
            let float = f64::from_bits(bits);
            if float.is_finite() {
                Ok(json!(float))
            } else {
                Ok(json!(if float.is_nan() {
                    "NaN"
                } else if float.is_sign_negative() {
                    "-Infinity"
                } else {
                    "Infinity"
                }))
            }
        }
        "$date" | "$localtime" | "$time" | "$localdatetime" | "$datetime" | "$duration" => {
            Ok(body.clone())
        }
        _ => Err("a graph element cannot be written as a SQL column value".into()),
    }
}

impl Layout {
    fn new(request: CompileRequest) -> Result<Self, String> {
        if request.managed_table.is_some()
            || !request.sources.is_empty()
            || !request.logical_sources.is_empty()
            || !request.collection_sources.is_empty()
            || !request.representation_sources.is_empty()
            || !request.computed_relationships.is_empty()
            || !request.cypher_relationships.is_empty()
        {
            return Err(
                "mapped PostgreSQL writes require physical tables on one connection".into(),
            );
        }
        let mut nodes = Vec::<Nodes>::new();
        let mut labels = BTreeSet::new();
        for node in request.nodes {
            if node.source_query.is_some()
                || !node.permission_scopes.is_empty()
                || !node.parameters.is_empty()
            {
                return Err(format!(
                    "label {:?} requires a direct writable table mapping",
                    node.label
                ));
            }
            if !labels.insert(node.label.clone()) {
                return Err(format!(
                    "label {:?} has more than one placement",
                    node.label
                ));
            }
            let mut relation =
                Relation::new(&request.tables, &node.table, &node.id, node.properties, &[])?;
            if let Some(column) = &node.labels_column {
                quoted(column)?;
                if relation.types.get(column).map(String::as_str) != Some("list:string")
                    || relation.columns.contains(column)
                {
                    return Err(format!(
                        "labels column {column:?} on {} must be a separate list:string column",
                        relation.table
                    ));
                }
                relation.columns.insert(column.clone());
            }
            if let Some(existing) = nodes
                .iter_mut()
                .find(|entry| entry.relation.table == relation.table)
            {
                if existing.relation.key != relation.key
                    || existing.relation.properties != relation.properties
                    || existing.labels_column != node.labels_column
                {
                    return Err(format!(
                        "node labels sharing {} require the same key and property mappings",
                        relation.table
                    ));
                }
                existing.labels.insert(node.label);
                continue;
            }
            nodes.push(Nodes {
                labels: BTreeSet::from([node.label]),
                labels_column: node.labels_column,
                relation,
            });
        }
        let mut tables: BTreeSet<_> = nodes
            .iter()
            .map(|entry| entry.relation.table.clone())
            .collect();
        let mut placements = BTreeSet::new();
        let mut edges = Vec::new();
        for edge in request.edges {
            if edge.source_query.is_some() || !edge.parameters.is_empty() {
                return Err(format!(
                    "relationship {:?} requires a directly mapped relationship table",
                    edge.label
                ));
            }
            if !placements.insert((
                edge.label.clone(),
                edge.source_label.clone(),
                edge.target_label.clone(),
            )) {
                return Err(format!(
                    "relationship {:?} has more than one placement for its endpoints",
                    edge.label
                ));
            }
            for (label, columns) in [
                (&edge.source_label, &edge.source),
                (&edge.target_label, &edge.target),
            ] {
                let endpoint = nodes
                    .iter()
                    .find(|node| node.labels.contains(label))
                    .ok_or_else(|| format!("unknown endpoint label {label:?}"))?;
                columns.validate().map_err(|error| error.to_string())?;
                if columns.len() != endpoint.relation.key.len() {
                    return Err(format!("wrong key arity for endpoint {label:?}"));
                }
            }
            let relation = Relation::new(
                &request.tables,
                &edge.table,
                &edge.id,
                edge.properties,
                &[&edge.source, &edge.target],
            )?;
            if let Some(owner) = edge.foreign_key {
                let (owner_label, owner_key) = match owner {
                    ForeignKeyEndpoint::Source => (&edge.source_label, &edge.source),
                    ForeignKeyEndpoint::Destination => (&edge.target_label, &edge.target),
                };
                let owner = nodes
                    .iter()
                    .find(|entry| entry.labels.contains(owner_label))
                    .expect("validated endpoint label");
                if owner.relation.table != relation.table
                    || owner_key.columns() != owner.relation.key
                    || edge.id != *owner_key
                {
                    return Err(format!(
                        "foreign-key relationship {:?} must use the owning node table and key",
                        edge.label
                    ));
                }
            } else if !tables.insert(relation.table.clone()) {
                return Err(format!(
                    "{} is shared by multiple writable element mappings",
                    relation.table
                ));
            }
            edges.push(Edges {
                name: edge.label,
                source_label: edge.source_label,
                target_label: edge.target_label,
                source: edge.source.columns().to_vec(),
                target: edge.target.columns().to_vec(),
                relation,
                owner: edge.foreign_key,
            });
        }
        Ok(Self { nodes, edges })
    }

    fn relations(&self) -> impl Iterator<Item = &Relation> {
        self.nodes
            .iter()
            .map(|node| &node.relation)
            .chain(self.edges.iter().map(|edge| &edge.relation))
    }

    fn projection(&self) -> String {
        let tables = self
            .relations()
            .map(Relation::projection)
            .collect::<Vec<_>>()
            .join(", ");
        format!("to_jsonb(ARRAY[{tables}]::jsonb[])")
    }

    fn snapshot(&self, raw: &str) -> Result<Before, String> {
        let sets: Vec<Vec<PhysicalRow>> =
            serde_json::from_str(raw).map_err(|error| error.to_string())?;
        if sets.len() != self.nodes.len() + self.edges.len() {
            return Err("wrong number of tables in the PostgreSQL graph snapshot".into());
        }
        let mut graph = Graph {
            format: 1,
            next_id: 1,
            nodes: Vec::new(),
            relationships: Vec::new(),
        };
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut endpoints = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for (index, (mapping, table)) in self.nodes.iter().zip(&sets).enumerate() {
            let relation = &mapping.relation;
            for row in table {
                let key = relation.identity(row)?;
                let encoded = key_string(&key);
                let id = element_id("node", &relation.table, &encoded);
                if !ids.insert(id) {
                    return Err(format!(
                        "duplicate or colliding node identity in {}",
                        relation.table
                    ));
                }
                for label in &mapping.labels {
                    endpoints.insert((label.clone(), encoded.clone()), id);
                }
                graph.next_id = graph.next_id.max(id + 1);
                nodes.insert(id, (index, key));
                graph.nodes.push(Vertex {
                    id,
                    labels: mapping.labels_column.as_ref().map_or_else(
                        || Ok(mapping.labels.clone()),
                        |column| {
                            serde_json::from_value(row[column].clone()).map_err(|error| {
                                format!("invalid labels on {}: {error}", relation.table)
                            })
                        },
                    )?,
                    properties: relation.properties(row)?,
                });
            }
        }
        for (index, (mapping, table)) in self
            .edges
            .iter()
            .zip(sets.iter().skip(self.nodes.len()))
            .enumerate()
        {
            let relation = &mapping.relation;
            for row in table {
                if mapping.owner.is_some()
                    && key_parts(row, mapping.parent_columns())
                        .iter()
                        .any(Value::is_null)
                {
                    continue;
                }
                let key = relation.identity(row)?;
                let description =
                    json!([mapping.name, mapping.source_label, mapping.target_label]).to_string();
                let id = element_id(&description, &relation.table, &key_string(&key));
                if !ids.insert(id) {
                    return Err(format!(
                        "duplicate or colliding relationship identity in {}",
                        relation.table
                    ));
                }
                let endpoint = |label: &str, names: &[String]| {
                    let values = key_parts(row, names);
                    endpoints
                        .get(&(label.to_owned(), key_string(&values)))
                        .copied()
                        .ok_or_else(|| {
                            format!(
                                "relationship {:?} references a missing {label:?} node",
                                mapping.name
                            )
                        })
                };
                let src = endpoint(&mapping.source_label, &mapping.source)?;
                let dst = endpoint(&mapping.target_label, &mapping.target)?;
                graph.next_id = graph.next_id.max(id + 1);
                edges.insert(id, (index, key));
                graph.relationships.push(Edge {
                    id,
                    name: mapping.name.clone(),
                    src,
                    dst,
                    properties: relation.properties(row)?,
                });
            }
        }
        Ok(Before {
            graph,
            nodes,
            edges,
        })
    }

    fn node_placement(&self, labels: &BTreeSet<String>) -> Result<usize, String> {
        if let Some(index) = self
            .nodes
            .iter()
            .position(|node| node.labels_column.is_none() && &node.labels == labels)
        {
            return Ok(index);
        }
        let candidates = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.labels_column.is_some())
            .collect::<Vec<_>>();
        let qualified = candidates
            .iter()
            .filter(|(_, node)| !node.labels.is_disjoint(labels))
            .collect::<Vec<_>>();
        if let [(index, _)] = qualified.as_slice() {
            return Ok(*index);
        }
        if let [(index, _)] = candidates.as_slice() {
            return Ok(*index);
        }
        Err(format!(
            "no unique application table for node labels {labels:?}"
        ))
    }

    fn edge_placement(&self, nodes: &BTreeMap<u64, usize>, edge: &Edge) -> Result<usize, String> {
        let src = &self.nodes[*nodes
            .get(&edge.src)
            .ok_or("missing source node in MERGE result")?]
        .labels;
        let dst = &self.nodes[*nodes
            .get(&edge.dst)
            .ok_or("missing target node in MERGE result")?]
        .labels;
        let mut candidates = self.edges.iter().enumerate().filter(|(_, mapping)| {
            mapping.name == edge.name
                && src.contains(&mapping.source_label)
                && dst.contains(&mapping.target_label)
        });
        match (candidates.next(), candidates.next()) {
            (Some((index, _)), None) => Ok(index),
            _ => Err(format!(
                "no unique application table for relationship {:?} between {src:?} and {dst:?}",
                edge.name
            )),
        }
    }

    fn mutation(
        &self,
        before: &Before,
        graph: Graph,
        raw: &str,
        projection: &str,
    ) -> Result<Option<String>, String> {
        let after_nodes: BTreeMap<_, _> = graph.nodes.iter().map(|node| (node.id, node)).collect();
        let node_placements = graph
            .nodes
            .iter()
            .map(|node| {
                let index = match before.nodes.get(&node.id) {
                    Some((index, _)) => *index,
                    None => self.node_placement(&node.labels)?,
                };
                Ok((node.id, index))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        let after_edges: BTreeMap<_, _> = graph
            .relationships
            .iter()
            .map(|edge| (edge.id, edge))
            .collect();
        let prior_edges: BTreeMap<_, _> = before
            .graph
            .relationships
            .iter()
            .map(|edge| (edge.id, edge))
            .collect();
        let mut prior_fk = BTreeMap::new();
        for edge in &before.graph.relationships {
            let (index, _) = &before.edges[&edge.id];
            if let Some((owner, _)) = self.edges[*index].owner_and_parent(edge) {
                prior_fk.insert((*index, owner), edge);
            }
        }
        let mut placements = BTreeMap::new();
        let mut live_fk = BTreeMap::new();
        for edge in &graph.relationships {
            let index = match before.edges.get(&edge.id) {
                Some((index, _)) => *index,
                None => self.edge_placement(&node_placements, edge)?,
            };
            placements.insert(edge.id, index);
            if let Some((owner, _)) = self.edges[index].owner_and_parent(edge) {
                if live_fk.insert((index, owner), edge).is_some() {
                    return Err(format!(
                        "foreign-key relationship {:?} allows one edge per owning row",
                        edge.name
                    ));
                }
            }
        }

        let mut commands = String::new();
        let mut deferred_deletions = BTreeSet::new();
        for edge in &before.graph.relationships {
            if after_edges.contains_key(&edge.id) {
                continue;
            }
            let (index, key) = &before.edges[&edge.id];
            let mapping = &self.edges[*index];
            if let Some((owner, parent)) = mapping.owner_and_parent(edge) {
                if !after_nodes.contains_key(&owner) {
                    continue;
                }
                if live_fk.contains_key(&(*index, owner)) {
                    deferred_deletions.insert(parent);
                } else {
                    let data = mapping
                        .parent_columns()
                        .iter()
                        .filter(|col| {
                            !mapping.relation.key.contains(col)
                                && mapping.relation.nullable.contains(*col)
                        })
                        .map(|col| (col.clone(), Value::Null))
                        .collect();
                    let update = mapping.relation.update(key, data).ok_or_else(|| {
                        format!(
                            "foreign-key relationship {:?} has no nullable endpoint column",
                            edge.name
                        )
                    })?;
                    commands.push_str(&update);
                }
            } else {
                commands.push_str(&mapping.relation.delete(key));
            }
        }
        let mut delete_later = String::new();
        for node in &before.graph.nodes {
            let (placement, key) = &before.nodes[&node.id];
            let relation = &self.nodes[*placement].relation;
            let Some(after) = after_nodes.get(&node.id) else {
                let target = if deferred_deletions.contains(&node.id) {
                    &mut delete_later
                } else {
                    &mut commands
                };
                target.push_str(&relation.delete(key));
                continue;
            };
            let mut changes =
                relation.changes(Some(&node.properties), &after.properties, &relation.key)?;
            if node.labels != after.labels {
                let column = self.nodes[*placement]
                    .labels_column
                    .as_ref()
                    .ok_or_else(|| {
                        format!(
                            "label changes require a mapped labels column on {}",
                            relation.table
                        )
                    })?;
                changes.insert(column.clone(), json!(after.labels));
            }
            if let Some(update) = relation.update(key, changes) {
                commands.push_str(&update);
            }
        }

        let mut ready: BTreeSet<_> = before.nodes.keys().copied().collect();
        let mut inserts: Vec<_> = graph
            .nodes
            .iter()
            .filter(|node| !ready.contains(&node.id))
            .collect();
        while !inserts.is_empty() {
            let position = inserts
                .iter()
                .position(|node| {
                    live_fk.iter().all(|((index, owner), edge)| {
                        *owner != node.id
                            || self.edges[*index]
                                .owner_and_parent(edge)
                                .is_some_and(|(_, parent)| ready.contains(&parent))
                    })
                })
                .ok_or("cyclic foreign-key dependencies between newly created nodes")?;
            let node = inserts.remove(position);
            let mapping = &self.nodes[node_placements[&node.id]];
            let mut changes = mapping.relation.changes(None, &node.properties, &[])?;
            if let Some(column) = &mapping.labels_column {
                changes.insert(column.clone(), json!(node.labels));
            }
            let mut fields = as_expressions(changes);
            for ((index, owner), edge) in &live_fk {
                if *owner != node.id {
                    continue;
                }
                let mapping = &self.edges[*index];
                for (name, value) in
                    as_expressions(mapping.relation.changes(None, &edge.properties, &[])?)
                {
                    set_field(&mut fields, &name, value, &mut commands);
                }
                let (_, parent) = mapping.owner_and_parent(edge).expect("foreign-key edge");
                for (i, col) in mapping.parent_columns().iter().enumerate() {
                    set_field(
                        &mut fields,
                        col,
                        format!("identities->'{parent}'->{i}"),
                        &mut commands,
                    );
                }
            }
            commands.push_str(&mapping.relation.insert(fields, Some(node.id)));
            ready.insert(node.id);
        }

        for edge in &graph.relationships {
            let index = placements[&edge.id];
            let mapping = &self.edges[index];
            if let Some((_, key)) = before.edges.get(&edge.id) {
                let original = prior_edges[&edge.id];
                if (edge.src, edge.dst, &edge.name) != (original.src, original.dst, &original.name)
                {
                    return Err("a relationship type and endpoints are immutable".into());
                }
                let fixed = mapping
                    .relation
                    .key
                    .iter()
                    .chain(&mapping.source)
                    .chain(&mapping.target)
                    .cloned()
                    .collect::<Vec<_>>();
                let changes = mapping.relation.changes(
                    Some(&original.properties),
                    &edge.properties,
                    &fixed,
                )?;
                if let Some(update) = mapping.relation.update(key, changes) {
                    commands.push_str(&update);
                }
                continue;
            }
            if let Some((owner, _)) = mapping.owner_and_parent(edge) {
                let Some((_, key)) = before.nodes.get(&owner) else {
                    continue;
                };
                let prior = prior_fk.get(&(index, owner)).map(|edge| &edge.properties);
                let changes =
                    mapping
                        .relation
                        .changes(prior, &edge.properties, &mapping.relation.key)?;
                let mut fields = as_expressions(changes);
                mapping.endpoint_assignments(edge, &mut fields, &mut commands);
                for col in &mapping.relation.key {
                    fields.remove(col);
                }
                let address = json_sql(Value::Object(
                    mapping
                        .relation
                        .key
                        .iter()
                        .cloned()
                        .zip(key.iter().cloned())
                        .collect(),
                ));
                if let Some(update) = mapping.relation.update_from(&address, fields) {
                    commands.push_str(&update);
                }
            } else {
                let changes = mapping.relation.changes(None, &edge.properties, &[])?;
                let mut fields = as_expressions(changes);
                mapping.endpoint_assignments(edge, &mut fields, &mut commands);
                commands.push_str(&mapping.relation.insert(fields, None));
            }
        }
        commands.push_str(&delete_later);
        if commands.is_empty() {
            return Ok(None);
        }
        let tables: BTreeSet<_> = self
            .relations()
            .map(|relation| relation.table.as_str())
            .collect();
        let tables = tables.into_iter().collect::<Vec<_>>().join(", ");
        let keys = Value::Object(
            before
                .nodes
                .iter()
                .map(|(id, (_, key))| (id.to_string(), json!(key)))
                .collect(),
        );
        let prior = text(raw);
        let keys = json_sql(keys);
        let body = format!(
            "DECLARE\n  identities jsonb := {keys};\n  generated_key jsonb;\nBEGIN\n
             IF current_setting('transaction_isolation') <> 'read committed' THEN\n
                 RAISE EXCEPTION 'mapped graph writes require READ COMMITTED';\n
             END IF;\n
             LOCK TABLE {tables} IN SHARE ROW EXCLUSIVE MODE;\n
             IF ({projection}) IS DISTINCT FROM {prior}::jsonb THEN\n
                 RAISE EXCEPTION 'mapped graph changed concurrently' USING ERRCODE = '40001';\n
             END IF;\n{commands}END;"
        );
        let delimiter = (0u64..)
            .map(|index| format!("$orchid_{index}$"))
            .find(|tag| !body.contains(tag))
            .expect("available SQL string delimiter");
        Ok(Some(format!("DO {delimiter}\n{body}\n{delimiter}")))
    }
}

impl Edges {
    fn owner_and_parent(&self, edge: &Edge) -> Option<(u64, u64)> {
        match self.owner? {
            ForeignKeyEndpoint::Source => Some((edge.src, edge.dst)),
            ForeignKeyEndpoint::Destination => Some((edge.dst, edge.src)),
        }
    }

    fn parent_columns(&self) -> &[String] {
        match self.owner {
            Some(ForeignKeyEndpoint::Destination) => &self.source,
            _ => &self.target,
        }
    }

    fn endpoint_assignments(&self, edge: &Edge, fields: &mut Assignments, checks: &mut String) {
        for (id, columns) in [(edge.src, &self.source), (edge.dst, &self.target)] {
            for (index, column) in columns.iter().enumerate() {
                let value = format!("identities->'{id}'->{index}");
                set_field(fields, column, value, checks);
            }
        }
    }
}

fn set_field(fields: &mut Assignments, column: &str, value: String, checks: &mut String) {
    if let Some(prior) = fields.insert(column.to_owned(), value.clone()) {
        writeln!(checks,
            "IF ({prior}) IS DISTINCT FROM ({value}) THEN RAISE EXCEPTION 'conflicting mapped values'; END IF;").unwrap();
    }
}

fn object_expression(fields: &Assignments) -> String {
    if fields.is_empty() {
        return "'{}'::jsonb".into();
    }
    fields
        .iter()
        .map(|(key, value)| format!("jsonb_build_object({}, {value})", text(key)))
        .collect::<Vec<_>>()
        .join(" || ")
}

fn as_expressions(row: PhysicalRow) -> Assignments {
    row.into_iter()
        .map(|(name, value)| (name, json_sql(value)))
        .collect()
}
