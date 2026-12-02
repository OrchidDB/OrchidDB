//! Experimental read-only bridge from OrchidDB's mapped corpus probe to Lean.
use arrow::datatypes::{DataType, TimeUnit};
use orchiddb::ir::{
    catalog::{PropertyGraph, import},
    rel::mapping::{GraphMapping, MappedSource},
    temporal,
    value::Value as GraphValue,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

pub fn encoded_temporal(ty: &DataType) -> bool {
    orchiddb::ir::functions::domain::descriptor(ty).is_some_and(|(name, storage)| {
        name.starts_with("cypher_temporal") && *storage == DataType::Utf8
    })
}

pub fn temporal_json(value: &temporal::TemporalValue) -> Value {
    use chrono::Timelike;
    use temporal::TemporalValue::*;
    let clock = |t: chrono::NaiveTime| i64::from(t.num_seconds_from_midnight());
    let key = match value {
        Date(_) | WideDate(_) => json!([
            9,
            value.calendar_date().unwrap().epoch_days() * 86400,
            0,
            0,
            ""
        ]),
        LocalTime(t) => json!([10, clock(*t), t.nanosecond(), 0, ""]),
        Time(t, off) => json!([11, clock(*t) - i64::from(*off), t.nanosecond(), off, ""]),
        LocalDateTime(_) | WideLocalDateTime(..) => {
            let t = value.time().unwrap();
            json!([
                12,
                value.calendar_date().unwrap().epoch_days() * 86400 + clock(t),
                t.nanosecond(),
                0,
                ""
            ])
        }
        DateTime(t, zone) => json!([
            13,
            t.timestamp(),
            t.nanosecond(),
            t.offset().local_minus_utc(),
            zone.as_deref().unwrap_or("")
        ]),
        Duration {
            months,
            days,
            seconds,
            nanos,
        } => json!([8, months, days, seconds, nanos]),
    };
    let mut components = serde_json::Map::new();
    for name in [
        "year",
        "quarter",
        "month",
        "week",
        "weekYear",
        "day",
        "ordinalDay",
        "weekDay",
        "dayOfWeek",
        "dayOfQuarter",
        "hour",
        "minute",
        "second",
        "millisecond",
        "microsecond",
        "nanosecond",
        "timezone",
        "offset",
        "offsetMinutes",
        "offsetSeconds",
        "epochSeconds",
        "epochMillis",
        "years",
        "quarters",
        "months",
        "weeks",
        "days",
        "hours",
        "minutes",
        "seconds",
        "milliseconds",
        "microseconds",
        "nanoseconds",
        "quartersOfYear",
        "monthsOfYear",
        "monthsOfQuarter",
        "daysOfWeek",
        "minutesOfHour",
        "secondsOfMinute",
        "secondsOfHour",
        "millisecondsOfSecond",
        "microsecondsOfSecond",
        "nanosecondsOfSecond",
    ] {
        let scalar = match value.component(name) {
            GraphValue::Int(n) => json!(n),
            GraphValue::BigInt(n) => n.to_string().parse::<Value>().unwrap_or(Value::Null),
            GraphValue::String(s) => json!(s),
            _ => continue,
        };
        components.insert(name.to_owned(), scalar);
    }
    let tag = format!("${}", value.kind());
    json!({(tag): value.to_string(), "$temporal": key, "$components": components})
}

fn lean_type(ty: &DataType) -> Result<Value, String> {
    if encoded_temporal(ty) || orchiddb::ir::functions::scalar_union::is_type(ty) {
        return Ok(json!("jsonb"));
    }
    if orchiddb::ir::functions::domain::descriptor(ty)
        == Some(("cypher_temporal", &DataType::Date32))
    {
        return Ok(json!("date"));
    }
    Ok(match ty {
        DataType::Int64 => json!("int64"),
        DataType::Utf8 => json!("text"),
        DataType::Boolean => json!("boolean"),
        DataType::Float64 => json!("double"),
        DataType::Date32 => json!("date"),
        DataType::Timestamp(TimeUnit::Microsecond, None) => json!("timestamp"),
        DataType::Decimal128(12, 2) => json!("decimal12_2"),
        DataType::List(item) => json!({"list": {"elem": lean_type(item.data_type())?}}),
        _ => return Err(format!("unsupported Arrow type {ty}")),
    })
}

fn table_name(source: &MappedSource) -> Result<&str, String> {
    match source {
        MappedSource::Table(name) => Ok(name),
        _ => Err("Lean probe requires a physical table source".into()),
    }
}

pub fn label_set(labels: &[String]) -> String {
    let mut labels = labels.to_vec();
    labels.sort_unstable();
    json!(labels).to_string()
}

fn mapping_wire(graph: &PropertyGraph, mapping: &GraphMapping) -> Result<Value, String> {
    let mut nodes = Vec::new();
    for label in mapping.labels() {
        let node = mapping.node(&label).ok_or("missing node mapping")?;
        let mut value = json!({
            "label": label, "table": table_name(&node.source)?, "key": node.id_column.columns(),
            "properties": node.properties.iter().collect::<Vec<_>>()
        });
        if node.labels_column.is_some() {
            let mut subtypes = std::collections::BTreeSet::new();
            for id in graph.node_ids(&label).map_err(|e| e.to_string())? {
                let labels = graph.node_labels(&label, id);
                let set = label_set(&labels);
                subtypes.extend(
                    labels
                        .into_iter()
                        .filter(|other| other != &label)
                        .map(|other| (other, set.clone())),
                );
            }
            value["subtypes"] = json!({"column": "__lean_label_set", "values": subtypes});
        }
        nodes.push(value);
    }

    let mut edges = Vec::new();
    for relationship in mapping.rel_types() {
        for edge in mapping.edge_partitions(&relationship) {
            let id = edge
                .id_column
                .as_ref()
                .ok_or("relationship has no declared id")?;
            edges.push(json!({
                "relationship": relationship, "table": table_name(&edge.source)?,
                "sourceLabel": edge.src_label, "targetLabel": edge.dst_label,
                "sourceKey": edge.src_column.columns(), "targetKey": edge.dst_column.columns(),
                "id": id.columns(), "properties": edge.properties.iter().collect::<Vec<_>>()
            }));
        }
    }

    let mut tables = Vec::new();
    for name in mapping.physical_table_names() {
        let schema = mapping
            .table_schema(&name)
            .ok_or_else(|| format!("missing schema for {name:?}"))?;
        let mut columns = Vec::new();
        for field in schema.fields() {
            let ty = lean_type(field.data_type())
                .map_err(|error| format!("{name}.{}: {error}", field.name()))?;
            columns
                .push(json!({"name": field.name(), "type": ty, "nullable": field.is_nullable()}));
        }
        tables.push(json!({"name": name, "columns": columns}));
    }
    Ok(json!({"nodes": nodes, "edges": edges, "tables": tables, "computed": []}))
}

fn sexp(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push_str("(list");
            for item in items {
                out.push(' ');
                sexp(item, out);
            }
            out.push(')');
        }
        Value::Object(fields) => {
            out.push_str("(map");
            for (key, item) in fields {
                write!(out, " ({} ", json!(key)).expect("write to string");
                sexp(item, out);
                out.push(')');
            }
            out.push(')');
        }
        atom => write!(out, "{atom}").expect("write to string"),
    }
}

fn invoke(binary: &Path, mode: &str, request: Value) -> Result<String, String> {
    let mut payload = String::new();
    sexp(&request, &mut payload);
    let mut compiler = Command::new(binary)
        .arg(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("bridge: {e}"))?;
    let written = compiler
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(payload.as_bytes());
    let output = compiler
        .wait_with_output()
        .map_err(|e| format!("bridge: {e}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(if error.trim().is_empty() {
            format!("bridge: compiler exited with {}", output.status)
        } else {
            error.trim().to_owned()
        });
    }
    written.map_err(|e| format!("bridge: {e}"))?;
    String::from_utf8(output.stdout).map_err(|e| format!("bridge: {e}"))
}

fn fixture_value(value: &Value) -> Result<GraphValue, String> {
    if let Some(fields) = value.as_object().filter(|fields| fields.len() == 1) {
        if let Some(bits) = fields.get("$bits").and_then(Value::as_str) {
            return Ok(GraphValue::Float(f64::from_bits(
                bits.parse::<u64>().map_err(|e| e.to_string())?,
            )));
        }
        let (key, item) = fields.iter().next().expect("single field");
        if let Some(kind) = key.strip_prefix('$') {
            if matches!(
                kind,
                "date" | "time" | "localtime" | "datetime" | "localdatetime" | "duration"
            ) {
                let text = item.as_str().ok_or("expected a temporal fixture string")?;
                return Ok(GraphValue::Temporal(temporal::parse(kind, text)?));
            }
        }
    }
    if let Some(items) = value.as_array() {
        return Ok(GraphValue::List(
            items.iter().map(fixture_value).collect::<Result<_, _>>()?,
        ));
    }
    Ok(import::parameter(value))
}

pub fn fixture(
    binary: &Path,
    setup: &[String],
    params: &BTreeMap<String, Value>,
) -> Result<PropertyGraph, String> {
    let graph = PropertyGraph::new();
    if setup.is_empty() {
        return Ok(graph);
    }
    let snapshot = invoke(
        binary,
        "--fixture-request",
        json!({"setup": setup, "params": params}),
    )?;
    let snapshot: Value = serde_json::from_str(&snapshot).map_err(|e| e.to_string())?;
    let items = |key: &str| {
        snapshot[key]
            .as_array()
            .ok_or_else(|| format!("invalid fixture {key}"))
    };
    let properties = |item: &Value| {
        item["properties"]
            .as_object()
            .ok_or("invalid fixture properties")?
            .iter()
            .map(|(key, value)| Ok((key.clone(), fixture_value(value)?)))
            .collect::<Result<BTreeMap<_, _>, String>>()
    };
    let mut nodes = BTreeMap::new();
    for item in items("nodes")? {
        let id = item["id"].as_u64().ok_or("invalid fixture node id")?;
        let mut labels = item["labels"]
            .as_array()
            .ok_or("invalid fixture node labels")?
            .iter()
            .map(|label| {
                label
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("invalid fixture label")
            })
            .collect::<Result<Vec<_>, _>>()?;
        labels.sort_unstable();
        let label = labels.first().cloned().unwrap_or_default();
        let node = graph
            .try_insert_node(label, properties(item)?)
            .map_err(|e| e.to_string())?;
        graph
            .set_node_labels(&node, labels)
            .map_err(|e| e.to_string())?;
        nodes.insert(id, node);
    }
    for item in items("edges")? {
        let endpoint = |key: &str| {
            item[key]
                .as_u64()
                .and_then(|id| nodes.get(&id))
                .ok_or("missing fixture endpoint")
        };
        let label = item["label"]
            .as_str()
            .ok_or("invalid fixture relationship type")?;
        graph
            .insert_edge(label, endpoint("src")?, endpoint("dst")?, properties(item)?)
            .map_err(|e| e.to_string())?;
    }
    Ok(graph)
}

// A temp view binds the query and exposes column names and types even for empty results.
// Query the view once and roll back all fixture setup on the same PostgreSQL session.
fn postgres(setup: &[String], sql: &str) -> Result<Value, Value> {
    const FIXTURE_READY: &str = "orchid-lean-fixture-ready";
    const QUERY_BOUND: &str = "orchid-lean-query-bound";
    let mut script = String::from(
        "BEGIN;\nSET LOCAL statement_timeout = '10s';\nSET LOCAL TIME ZONE 'UTC';\nSET LOCAL intervalstyle = 'iso_8601';\n",
    );
    for statement in setup {
        writeln!(script, "{statement};").expect("write to string");
    }
    writeln!(script, "\\echo {FIXTURE_READY}").expect("write to string");
    writeln!(
        script,
        "CREATE TEMP VIEW __orchid_lean_result AS {};",
        sql.trim().trim_end_matches(';')
    )
    .expect("write to string");
    writeln!(script, "\\echo {QUERY_BOUND}").expect("write to string");
    script.push_str(concat!(
        "SELECT json_build_object('columns', (SELECT COALESCE(json_agg(attname ORDER BY attnum), '[]'::json) ",
        "FROM pg_attribute WHERE attrelid = 'pg_temp.__orchid_lean_result'::regclass AND attnum > 0), ",
        "'types', (SELECT COALESCE(json_agg(atttypid::regtype::text ORDER BY attnum), '[]'::json) FROM pg_attribute ",
        "WHERE attrelid = 'pg_temp.__orchid_lean_result'::regclass AND attnum > 0), ",
        "'rows', (SELECT COALESCE(json_agg(row_to_json(r.*)), '[]'::json) FROM pg_temp.__orchid_lean_result r));\n",
        "ROLLBACK;\n"
    ));
    let mut client = Command::new("psql")
        .args(["-X", "-qAt", "-w", "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failure("postgres-connect", e))?;
    let written = client
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes());
    let output = client
        .wait_with_output()
        .map_err(|e| failure("postgres-connect", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stage = if stdout.lines().any(|line| line == QUERY_BOUND) {
            "postgres-execute"
        } else if stdout.lines().any(|line| line == FIXTURE_READY) {
            "postgres-bind"
        } else {
            "postgres-fixture"
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut error = failure(stage, stderr.trim());
        if stage == "postgres-execute" {
            let code = stderr
                .split_once("CypherError:")
                .map(|(_, suffix)| {
                    suffix
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect::<String>()
                })
                .or_else(|| {
                    (stderr.contains("percentile value") && stderr.contains("not between 0 and 1"))
                        .then(|| "NumberOutOfRange".to_owned())
                });
            error["runtime_error"] = json!(stderr.trim());
            error["runtime_error_code"] = json!(code);
        }
        return Err(error);
    }
    written.map_err(|e| failure("postgres-connect", e))?;
    let mut result: Value = serde_json::from_str(stdout.lines().last().unwrap_or_default())
        .map_err(|e| failure("result", e))?;
    let columns = result["columns"].as_array().cloned().unwrap_or_default();
    for row in result["rows"]
        .as_array_mut()
        .ok_or_else(|| failure("result", "missing rows"))?
    {
        *row = Value::Array(
            columns
                .iter()
                .map(|column| row[column.as_str().expect("PostgreSQL column name")].clone())
                .collect(),
        );
    }
    result["stage"] = json!("executed");
    Ok(result)
}

fn failure(stage: &str, error: impl ToString) -> Value {
    json!({"stage": stage, "error": error.to_string()})
}

pub fn validate(
    binary: &Path,
    query: &str,
    params: &BTreeMap<String, Value>,
    procedures: &[Value],
) -> Result<Value, String> {
    let reply = invoke(
        binary,
        "--validate-request",
        json!({
            "query": query, "params": params, "procedures": procedures
        }),
    )?;
    serde_json::from_str(&reply).map_err(|error| error.to_string())
}

pub fn execute(
    binary: &Path,
    graph: &PropertyGraph,
    mapping: &GraphMapping,
    setup: &[String],
    query: &str,
    params: &BTreeMap<String, Value>,
    procedures: &[Value],
) -> Value {
    let mapping = match mapping_wire(graph, mapping) {
        Ok(mapping) => mapping,
        Err(error) => return failure("mapping", error),
    };
    let sql = match invoke(
        binary,
        "--compile-request",
        json!({
            "mapping": mapping, "query": query, "params": params,
            "exact_temporal_results": true, "procedures": procedures
        }),
    ) {
        Ok(sql) => sql,
        Err(error) => {
            let stage = match error.split_once(": ") {
                Some((
                    stage @ ("parse" | "mapping" | "parameters" | "elaboration" | "lowering"
                    | "render"),
                    _,
                )) => stage,
                _ => "bridge",
            };
            return failure(stage, &error);
        }
    };

    let mut result = postgres(setup, &sql).unwrap_or_else(|error| error);
    result["sql"] = json!(sql);
    result
}
