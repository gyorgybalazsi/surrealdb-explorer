//! Turning a single record into a node or an edge.

use serde_json::Value as JsonValue;
use surrealdb::types::{ToSql, Value};

use super::model::{GraphData, GraphEdge, GraphNode};
use super::tables::Table;

/// Adds one record to the graph: as an edge if it is a relation
/// (has `in` and `out` record ids), otherwise as a node.
pub fn add(data: &mut GraphData, table: &Table, row: Value) {
    let Value::Object(obj) = &row else { return };
    let Some(Value::RecordId(id)) = obj.get("id") else { return };
    let id = id.to_sql();

    let endpoints = match (obj.get("in"), obj.get("out")) {
        (Some(Value::RecordId(from)), Some(Value::RecordId(to))) => {
            Some((from.to_sql(), to.to_sql()))
        }
        _ => None,
    };

    match endpoints {
        Some((from, to)) => data.edges.push(GraphEdge {
            id,
            from,
            to,
            label: table.name.clone(),
            data: to_json(row),
        }),
        // A relation-table record without valid endpoints has nothing to connect.
        None if table.is_relation => {}
        None => data.nodes.push(GraphNode {
            id,
            table: table.name.clone(),
            data: to_json(row),
        }),
    }
}

/// Converts a record to JSON for the sidebar. Bytes become `"<N bytes>"`,
/// because `into_json_value` writes one number per byte, so a 2 KB payload
/// would add about 2,000 lines to the sidebar.
fn to_json(value: Value) -> JsonValue {
    match value {
        Value::Bytes(bytes) => JsonValue::String(format!("<{} bytes>", bytes.len())),
        Value::Array(array) => JsonValue::Array(array.into_iter().map(to_json).collect()),
        Value::Set(set) => JsonValue::Array(set.into_iter().map(to_json).collect()),
        Value::Object(object) => JsonValue::Object(object.into_iter().map(|(k, v)| (k, to_json(v))).collect()),
        other => other.into_json_value(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use surrealdb::types::{Array, Bytes, Object};

    use super::*;

    #[test]
    fn bytes_show_as_their_size() {
        let nested = Value::Array(Array::from(vec![Value::Bytes(Bytes::from(vec![1u8, 2, 3]))]));
        let row = Value::Object(Object::from(BTreeMap::from([
            ("payload".to_owned(), Value::Bytes(Bytes::from(vec![0u8; 2048]))),
            ("nested".to_owned(), nested),
            ("name".to_owned(), Value::String("x".into())),
        ])));
        assert_eq!(to_json(row), json!({"payload": "<2048 bytes>", "nested": ["<3 bytes>"], "name": "x"}));
    }
}
