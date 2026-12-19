//! Synthetic-only readback for the paired Grafeo release probe; not a public CLI contract.
fn main() -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    use metadata_checker::graph_grafeo::GrafeoGraphStore;
    use metadata_checker::graph_store::{GraphReadStore, IndexStateStore, OwnershipStore};
    use metadata_checker::ownership::ProjectBinding;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::hash::Hasher;
    use std::path::{Path, PathBuf};
    use twox_hash::XxHash64;

    let mut args = std::env::args().skip(1);
    let _project = args.next().context("project argument")?;
    let db = PathBuf::from(args.next().context("db argument")?);
    let stage = args.next().context("stage argument")?;
    let size: usize = std::env::var("P72_SIZE")?.parse()?;
    ensure!(matches!(size, 0 | 4096) && matches!(stage.as_str(), "cold" | "noop" | "edit"));
    let raw = format!(
        "{{\"dimensions\":[{{\"dataType\":\"C\",\"dbfield\":\"value\",\"name\":\"value\",\"remark\":\"{}\"}}],\"version\":\"1.0\"}}\n",
        "x".repeat(size),
    );
    let fingerprint = |bytes: &[u8]| {
        let mut hasher = XxHash64::default();
        hasher.write(bytes);
        format!("s3-{:x}", hasher.finish())
    };
    let seed = fingerprint(raw.as_bytes());
    let edited = fingerprint(format!("{raw}\n").as_bytes());
    let binding = ProjectBinding::new("m59-p72-fixture").expect("synthetic binding");
    let store = GrafeoGraphStore::open_read_only_with_ownership(&db, &binding)?;
    let mut graph = BTreeMap::<String, (Vec<Value>, Vec<Value>)>::new();
    let node_fact = |node: &metadata_checker::graph::Node| -> anyhow::Result<Value> {
        let meta = node.meta.as_ref().context("missing node meta")?;
        if let Some(stem) = node.id.strip_prefix("model:") {
            Ok(json!(["model", stem, meta["dimensions"][0]["remark"]]))
        } else if let Some(path) = node.id.strip_prefix("field:") {
            let (stem, field) = path.split_once('.').context("field id")?;
            Ok(json!(["field", stem, field, meta["remark"]]))
        } else {
            anyhow::bail!("unexpected synthetic node {}", node.id)
        }
    };
    let edge_fact = |edge: &metadata_checker::graph::Edge| -> anyhow::Result<Value> {
        let stem = edge.from.strip_prefix("model:").context("contains source")?;
        let target = edge.to.strip_prefix("field:").context("contains target")?;
        let (target_stem, field) = target.split_once('.').context("field id")?;
        ensure!(stem == target_stem && format!("{:?}", edge.edge_type) == "Contains");
        ensure!(edge.field_path.is_none() && edge.meta.is_none());
        Ok(json!(["model_owns_field", stem, field]))
    };
    for node in store.iter_nodes()? {
        let origin = node.origin_file.as_deref().context("node origin")?;
        graph.entry(origin.to_owned()).or_default().0.push(node_fact(&node)?);
        for item in store.get_node_edges(&node.id)?.context("node neighbors")?.outgoing {
            let edge = &item.edge;
            let origin = edge.origin_file.as_deref().context("edge origin")?;
            graph.entry(origin.to_owned()).or_default().1.push(edge_fact(edge)?);
        }
    }
    let rows = |facts: BTreeMap<String, (Vec<Value>, Vec<Value>)>| -> Vec<Value> {
        facts.into_iter().map(|(path, (nodes, edges))| json!({"path":path,"nodes":nodes,"edges":edges})).collect()
    };
    let mut ledger = BTreeMap::new();
    for (owner, file) in store.ownership_ledgers().context("ledger unavailable")? {
        ensure!(owner == &file.origin_file);
        let expected = if stage == "edit" && owner == "tables/m00000.tbl" { &edited } else { &seed };
        ensure!(&file.revision == expected, "durable ledger revision mismatch");
        let owners = file.entities.iter().map(|x| x.origin_file.as_str())
            .chain(file.edges.iter().map(|x| x.origin_file.as_str()));
        ensure!(owners.into_iter().all(|origin| origin == owner));
        let nodes = file.entities.iter().map(|x| node_fact(&x.node)).collect::<anyhow::Result<Vec<_>>>()?;
        let edges = file.edges.iter().map(|x| edge_fact(&x.edge)).collect::<anyhow::Result<Vec<_>>>()?;
        ledger.insert(owner.to_owned(), (nodes, edges));
    }
    let mut states = BTreeMap::new();
    for (path, state) in IndexStateStore::load_file_states(&store)? {
        ensure!(Path::new(&path).is_relative());
        let disposition = if state.file_hash == seed {
            "matches_seed"
        } else if state.file_hash == edited {
            "matches_edited"
        } else {
            "unexpected_revision"
        };
        states.insert(path, disposition);
    }
    let diagnostics = store.load_scanner_diagnostic_entries()?;
    store.close()?;
    println!("{}", json!({
        "schema":1, "graph":rows(graph), "ledger":rows(ledger),
        "file_states":states, "diagnostics":diagnostics
    }));
    Ok(())
}

