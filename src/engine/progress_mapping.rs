use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::command::Redactor;

const MAX_GRAPH_RECORDS: usize = 64;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct FilterMapping {
    pub graphs: Vec<GraphEdge>,
    pub mapping: Vec<StreamRoute>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct GraphEdge {
    pub index: usize,
    #[serde(alias = "src_id")]
    pub id: String,
    #[serde(alias = "src_name")]
    pub name: String,
    #[serde(alias = "src_filter")]
    pub filter: String,
    pub dst_id: String,
    pub dst_name: String,
    pub dst_filter: String,
    pub inpad: String,
    pub outpad: String,
    pub timebase: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub format: String,
    #[serde(rename = "sampling", alias = "sampling_hz")]
    pub sampling: u64,
    pub layout: String,
    pub width: u64,
    pub height: u64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct StreamRoute {
    pub input: Option<StreamIndex>,
    pub output: Option<StreamIndex>,
    pub graph: Option<GraphPort>,
    pub copy: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct StreamIndex {
    pub index: usize,
    pub stream: usize,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct GraphPort {
    pub index: usize,
    pub id: String,
    pub name: String,
}

#[derive(Deserialize)]
struct WireGraph {
    index: usize,
    graph: Vec<GraphEdge>,
}

#[derive(Deserialize)]
struct WireMapping {
    graphs: Vec<WireGraph>,
    mapping: Vec<StreamRoute>,
}

impl FilterMapping {
    pub fn is_empty(&self) -> bool {
        self.graphs.is_empty() && self.mapping.is_empty()
    }

    pub(super) fn parse(payload: &str, redactor: &Redactor) -> Option<Self> {
        let record: WireMapping = serde_json::from_str(payload).ok()?;
        // The wire IDs are FFmpeg pointers. Reuse an opaque ID for each node in this report.
        let mut nodes = BTreeMap::new();
        let mut opaque_id = |id: &str| {
            if id.is_empty() || id.len() > 32 {
                return String::new();
            }
            let next = nodes.len();
            nodes
                .entry(id.to_owned())
                .or_insert_with(|| format!("node_{next}"))
                .clone()
        };
        let mut graphs = Vec::new();
        for (index, mut edge) in record
            .graphs
            .into_iter()
            .flat_map(|graph| graph.graph.into_iter().map(move |edge| (graph.index, edge)))
            .take(MAX_GRAPH_RECORDS)
        {
            edge.index = index;
            edge.id = opaque_id(&edge.id);
            edge.dst_id = opaque_id(&edge.dst_id);
            for label in [
                &mut edge.name,
                &mut edge.filter,
                &mut edge.dst_name,
                &mut edge.dst_filter,
                &mut edge.inpad,
                &mut edge.outpad,
                &mut edge.kind,
                &mut edge.format,
                &mut edge.layout,
            ] {
                *label = diagnostic_label(label, redactor);
            }
            if edge.timebase.len() > 23
                || !edge.timebase.split_once('/').is_some_and(|(num, den)| {
                    num.parse::<i32>().is_ok() && den.parse::<i32>().is_ok_and(|den| den > 0)
                })
            {
                edge.timebase.clear();
            }
            graphs.push(edge);
        }
        let mut mapping = record.mapping;
        mapping.truncate(MAX_GRAPH_RECORDS);
        for route in &mut mapping {
            if let Some(port) = &mut route.graph {
                port.id = opaque_id(&port.id);
                port.name = diagnostic_label(&port.name, redactor);
            }
        }
        Some(Self { graphs, mapping })
    }
}

pub(super) fn diagnostic_label(value: &str, redactor: &Redactor) -> String {
    if value.len() > 64
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b' ' | b'+' | b'-' | b'_' | b'.' | b'(' | b')' | b',' | b'#' | b':'
                )
        })
    {
        return String::new();
    }
    redactor.clean(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn graph_records_and_labels_are_bounded() {
        let edge = json!({"src_id":"abc123","src_name":"a".repeat(65),"dst_id":"def456","timebase":"/var/private"});
        let graph = json!({"graphs":[{"index":3,"graph":vec![edge; 70]}],
            "mapping":vec![json!({"input":null,"output":{"index":0,"stream":0}});70]});
        let report = FilterMapping::parse(&graph.to_string(), &Redactor::default()).unwrap();
        assert_eq!(report.graphs.len(), 64);
        assert_eq!(report.mapping.len(), 64);
        assert!(
            report
                .graphs
                .iter()
                .all(|edge| edge.name.is_empty() && edge.timebase.is_empty())
        );
        assert_eq!(report.graphs[0].index, 3);
        assert_eq!(report.graphs[0].id, report.graphs[63].id);
        assert!(!serde_json::to_string(&report).unwrap().contains("abc123"));
    }
}
