//! Application-table fixture layout for the pinned openCypher MERGE features.
use super::{Database, Psql, sql};
use orchiddb::{execution::postgres_mapped::MappedPostgresGraph, session::Schema};
use serde_json::{Value, json};
use std::{io, path::Path};

const PROPERTIES: &[&str] = &[
    "bornIn", "created", "foobar", "id", "name", "name2", "num", "numbers", "v", "var", "x", "y",
];
const TYPES: &[&str] = &[
    "A", "ACTED_IN", "B", "FB", "FOO", "KNOWS", "R", "REL", "T", "TYPE", "X",
];

pub(super) struct ApplicationSchema {
    schema: Schema,
    nodes: String,
    edges: Vec<String>,
}

impl ApplicationSchema {
    pub(super) fn provision(db: &Database) -> Result<Self, String> {
        let nodes = format!("{}.vertices", db.0);
        let edges: Vec<_> = TYPES
            .iter()
            .enumerate()
            .map(|(index, _)| format!("{}.links_{index}", db.0))
            .collect();
        let properties = PROPERTIES
            .iter()
            .map(|key| (*key, format!("p_{key}")))
            .collect::<Vec<_>>();
        let declarations = properties
            .iter()
            .map(|(_, column)| format!(", \"{column}\" jsonb"))
            .collect::<Vec<_>>()
            .join("");
        sql(&format!(
            "CREATE TABLE {nodes} (pk bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                labels text[] NOT NULL{declarations})"
        ))
        .map_err(|error| error.to_string())?;
        for table in &edges {
            sql(&format!(
                "CREATE TABLE {table} (pk bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                    src bigint NOT NULL REFERENCES {nodes}, dst bigint NOT NULL REFERENCES {nodes}{declarations})"
            )).map_err(|error| error.to_string())?;
        }
        let c = |name: &str, data_type: &str| json!({"name":name,"data_type":data_type});
        let physical_properties = properties.iter().map(|(_, col)| c(col, "json"));
        let named_properties: serde_json::Map<_, _> = properties
            .iter()
            .map(|(key, col)| (key.to_string(), json!(col)))
            .collect();
        let node_columns = [c("pk", "int64"), c("labels", "list:string")]
            .into_iter()
            .chain(physical_properties.clone())
            .collect::<Vec<_>>();
        let edge_columns = [c("pk", "int64"), c("src", "int64"), c("dst", "int64")]
            .into_iter()
            .chain(physical_properties)
            .collect::<Vec<_>>();
        let mut tables = vec![json!({
            "name":nodes,
            "columns":node_columns,
        })];
        let relationships: Vec<_> = TYPES
            .iter()
            .zip(&edges)
            .map(|(kind, table)| {
                tables.push(json!({
                    "name":table,
                    "columns":edge_columns,
                }));
                json!({"label":kind,"table":table,"id":"pk","source":"src","target":"dst",
                "source_label":"Vertex","target_label":"Vertex","properties":named_properties})
            })
            .collect();
        let schema = Schema::from_value(json!({
            "tables":tables,
            "nodes":[{"label":"Vertex","table":nodes,"id":"pk","labels_column":"labels",
                "properties":named_properties}],
            "edges":relationships
        }))?;
        Ok(Self {
            schema,
            nodes,
            edges,
        })
    }

    pub(super) async fn open(&self, lean: &Path) -> Result<MappedPostgresGraph<Psql>, String> {
        MappedPostgresGraph::new(Psql, lean, self.schema.clone())
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) fn reset(&self) -> Result<(), io::Error> {
        sql(&format!(
            "TRUNCATE TABLE {}, {}",
            self.nodes,
            self.edges.join(", ")
        ))?;
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Result<Value, io::Error> {
        // Observe physical rows and stored values independently of the Cypher adapter.
        let properties = "(SELECT COALESCE(jsonb_agg(jsonb_build_array(substr(key, 3), value) ORDER BY key), '[]'::jsonb)
                            FROM jsonb_each(to_jsonb(row)) WHERE left(key, 2) = 'p_' AND value <> 'null'::jsonb)";
        let vertices = format!(
            "(SELECT COALESCE(jsonb_agg(jsonb_build_object('id',pk,'labels',labels,'properties',{properties})
                ORDER BY pk), '[]'::jsonb) FROM {} AS row)", self.nodes
        );
        let relationships = self.edges.iter().enumerate().map(|(index, table)| format!(
            "(SELECT COALESCE(jsonb_agg(jsonb_build_object('id', '{index}:' || pk,'properties',{properties})
                ORDER BY pk), '[]'::jsonb) FROM {table} AS row)"
        )).collect::<Vec<_>>().join(" || ");
        let rows = sql(&format!(
            "SELECT jsonb_build_object('nodes',{vertices},'relationships',{relationships})::text"
        ))?;
        serde_json::from_str(
            rows.first()
                .ok_or_else(|| io::Error::other("missing mapped table snapshot"))?,
        )
        .map_err(io::Error::other)
    }
}
