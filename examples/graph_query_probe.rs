//! 图查询耗时探针：打开当前生效的 `.grafeo`，逐行读 GQL，逐行回写耗时。
//!
//! 命令行每跑一条查询都要重新打开、关闭图库，测不出查询本身要多久；本探针把打开、
//! 查询、关闭分开计时。由 `tools/graph-speed.py` 驱动，也可以手工用：
//!
//! ```text
//! echo 'MATCH (n:Node) RETURN count(n)' | cargo run --example graph_query_probe -- x.grafeo my_project
//! ```
//!
//! 输出每行一个 JSON：先是 `open_ms`，然后每条查询一行 `ms`、`row_count`、`first_row`，最后是 `close_ms`。

use anyhow::{Context, Result, bail};
use metadata_checker::grafeo_generation::{ActivePointer, reopen_complete_grafeo_candidate};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::ownership::ProjectBinding;
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Instant;

/// 探针要测完整结果集的耗时，上限只用来防止误写的查询耗尽内存。
const MAX_ROWS: usize = 10_000_000;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [db_path, project_ref] = args.as_slice() else {
        bail!(
            "usage: graph_query_probe <x.grafeo> <project-ref>  (queries on stdin, one per line)"
        );
    };
    let binding = ProjectBinding::new(project_ref)?;
    let active =
        reopen_complete_grafeo_candidate(&ActivePointer::for_database(Path::new(db_path)))?;

    let mut out = std::io::stdout().lock();
    let started = Instant::now();
    let store = GrafeoGraphStore::open_with_ownership(&active, &binding)?;
    emit(&mut out, serde_json::json!({ "open_ms": millis(started) }))?;

    for line in std::io::stdin().lock().lines() {
        let query = line.context("read query from stdin")?;
        if query.trim().is_empty() {
            continue;
        }
        let started = Instant::now();
        let result = store
            .query_gql_read_only(&query, MAX_ROWS)
            .map_err(|error| anyhow::anyhow!("query failed: {query}: {error:?}"))?;
        let elapsed = millis(started);
        let json = result.to_json();
        emit(
            &mut out,
            serde_json::json!({
                "ms": elapsed,
                "row_count": json["row_count"],
                "first_row": json["rows"].get(0),
            }),
        )?;
    }

    let started = Instant::now();
    store.close()?;
    emit(&mut out, serde_json::json!({ "close_ms": millis(started) }))
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn emit(out: &mut impl Write, value: serde_json::Value) -> Result<()> {
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}
