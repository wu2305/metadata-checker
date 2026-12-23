//! 项目绑定构图的端到端成本基线；正确性判据不依赖时间阈值。
#![cfg(feature = "cli-local")]

use anyhow::{Context, Result, ensure};
use metadata_checker::graph::{EdgeType, GraphDB};
use metadata_checker::graph_store::GraphReadStore;
use metadata_checker::ownership::ProjectBinding;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const PROJECT_REF: &str = "m59-bound-scan-baseline";
const PAGE: &str = "page:app/b.spg";
const OLD_LABEL: &str = "comp:app/b.spg|label_b";
const NEW_LABEL: &str = "comp:app/b.spg|label_b_v2";
const BACKENDS: &[&str] = &[
    "graphdb",
    #[cfg(feature = "grafeo-store")]
    "grafeo",
];
const PAGE_A: &str = include_str!("fixtures/m59_grafeo_source_facts/app/a.spg");
const PAGE_B: &str = include_str!("fixtures/m59_grafeo_source_facts/app/b.spg");
const PAGE_B_UPDATED: &str = include_str!("fixtures/m59_grafeo_source_facts/app/b-updated.spg");
const TABLE: &str = include_str!("fixtures/m59_grafeo_source_facts/db/orders.tbl");

/// 独占临时目录，源文件和图库互不混用。
struct Workspace(PathBuf);

impl Workspace {
    fn new(backend: &str, extra_pages: usize, sample: usize, fanout: bool) -> Result<Self> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!(
            "m59-bound-scan-{backend}-{extra_pages}-{sample}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let work = Self(root);
        let project = work.project();
        fs::create_dir_all(project.join("app"))?;
        fs::create_dir_all(project.join("db"))?;
        fs::write(project.join("app/a.spg"), PAGE_A)?;
        fs::write(project.join("app/b.spg"), PAGE_B)?;
        fs::write(project.join("db/orders.tbl"), TABLE)?;
        if extra_pages > 0 {
            let prefix = if fanout { "app" } else { "extra" };
            fs::create_dir_all(project.join(prefix))?;
            let payload = if fanout { PAGE_A } else { PAGE_B };
            for index in 0..extra_pages {
                fs::write(project.join(format!("{prefix}/page-{index}.spg")), payload)?;
            }
        }
        Ok(work)
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 构图 CLI 公开的逻辑计数，不代表图库实际写入节点或字节。
#[derive(Debug, Deserialize)]
struct ScanCounts {
    indexed: usize,
    dirty: usize,
    deleted: usize,
    node_count: usize,
    edge_count: usize,
}

/// 运行实际项目绑定 CLI，计时包含进程启动、构图及 stdout。
fn scan(project: &Path, db: &Path) -> Result<(ScanCounts, u128)> {
    let start = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_metadata-checker"))
        .arg("--project-dir")
        .arg(project)
        .arg("--graph-db-path")
        .arg(db)
        .args(["--project-ref", PROJECT_REF, "--build-graph"])
        .output()
        .context("运行项目绑定构图命令")?;
    let scan_us = start.elapsed().as_micros();
    ensure!(
        output.status.success(),
        "构图退出 {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((serde_json::from_slice(&output.stdout)?, scan_us))
}

/// 主线 Grafeo 支持绑定只读图库，但不是绑定运行时刷新基准。
fn open_bound(db: &Path, binding: &ProjectBinding) -> Result<Box<dyn GraphReadStore>> {
    #[cfg(feature = "grafeo-store")]
    if db.extension().and_then(|value| value.to_str()) == Some("grafeo") {
        use metadata_checker::grafeo_generation::{
            ActivePointer, reopen_complete_grafeo_candidate,
        };
        use metadata_checker::graph_grafeo::GrafeoGraphStore;
        // 扫描写候选文件再切换指针，`db` 路径本身不是图库。
        let active = reopen_complete_grafeo_candidate(&ActivePointer::for_database(db))?;
        return Ok(Box::new(GrafeoGraphStore::open_read_only_with_ownership(
            &active, binding,
        )?));
    }
    Ok(Box::new(GraphDB::open_readonly_with_ownership(
        db, binding,
    )?))
}

/// 逐次扫描、重新打开图库并查询，按源夹具单独判定本轮组件。
fn run_sample(
    backend: &str,
    extra_pages: usize,
    sample: usize,
    emit: bool,
    fanout: bool,
) -> Result<()> {
    let work = Workspace::new(backend, extra_pages, sample, fanout)?;
    let project = work.project();
    let db = work.0.join(format!("project.{backend}"));
    let binding = ProjectBinding::new(PROJECT_REF.to_string())?;
    let mut baseline_counts = None;

    for (stage, expected_label) in [
        ("cold_build", OLD_LABEL),
        ("unchanged", OLD_LABEL),
        ("whitespace_only", OLD_LABEL),
        ("replace_stable_cardinality", NEW_LABEL),
    ] {
        match stage {
            "whitespace_only" => fs::write(project.join("app/a.spg"), format!("{PAGE_A}\n "))?,
            "replace_stable_cardinality" => fs::write(project.join("app/b.spg"), PAGE_B_UPDATED)?,
            _ => {}
        }

        let (counts, scan_us) = scan(&project, &db)?;
        assert_eq!(counts.indexed, 3 + extra_pages, "{backend} {stage}");
        assert_eq!(counts.deleted, 0, "{backend} {stage}");
        match stage {
            "cold_build" => assert_eq!(counts.dirty, counts.indexed),
            "unchanged" => assert_eq!(counts.dirty, 0),
            "whitespace_only" => assert_eq!(counts.dirty, 1, "{backend} {stage}"),
            "replace_stable_cardinality" => assert_eq!(
                counts.dirty,
                2 + if fanout { extra_pages } else { 0 },
                "{backend} {stage}"
            ),
            _ => unreachable!(),
        }
        let cardinality = (counts.node_count, counts.edge_count);
        assert_eq!(
            *baseline_counts.get_or_insert(cardinality),
            cardinality,
            "{backend} {stage}: 设计的编辑不改变图的基数"
        );

        let start = Instant::now();
        let graph = open_bound(&db, &binding)?;
        let reopen_us = start.elapsed().as_micros();
        let start = Instant::now();
        let output = metadata_checker::query::build_query_page_output(graph.as_ref(), PAGE)?;
        let page_query_us = start.elapsed().as_micros();
        assert_eq!(output["summary"]["page_id"].as_str(), Some(PAGE));

        let neighbors = graph.get_node_edges(PAGE)?.context("目标页邻接缺失")?;
        assert_eq!(
            neighbors
                .incoming
                .iter()
                .filter(|view| view.edge.edge_type == EdgeType::EmbedsPage)
                .count(),
            1 + if fanout { extra_pages } else { 0 },
            "{backend} {stage} 嵌入页引用数量"
        );
        assert_eq!(graph.get_node(PAGE)?.is_some(), true);
        assert_eq!(graph.get_node(expected_label)?.is_some(), true);
        let other = if expected_label == OLD_LABEL {
            NEW_LABEL
        } else {
            OLD_LABEL
        };
        assert_eq!(graph.get_node(other)?.is_some(), false);

        if emit {
            // 直写 stderr 让通过的测试也保留结构化观测；没有性能阈值。
            writeln!(
                std::io::stderr().lock(),
                "M59_BOUND_SCAN_BASELINE {}",
                json!({
                    "schema_version": "1.1",
                    "debug_assertions": cfg!(debug_assertions),
                    "shape": if fanout { "fanout" } else { "independent" },
                    "backend": backend,
                    "extra_pages": extra_pages,
                    "sample": sample,
                    "stage": stage,
                    "discovered_files": counts.indexed,
                    "dirty_files": counts.dirty,
                    "nodes": counts.node_count,
                    "edges": counts.edge_count,
                    "build_cli_wall_us": scan_us,
                    "reopen_bound_store_wall_us": reopen_us,
                    "first_page_query_wall_us": page_query_us
                })
            )?;
        }
    }

    Ok(())
}

#[test]
fn bound_scan_smoke_follows_fixture_through_noop_and_same_count_replacement() -> Result<()> {
    for &backend in BACKENDS {
        run_sample(backend, 0, 0, false, false)?;
    }
    Ok(())
}

#[test]
fn bound_scan_ci_diagnostic_curve_preserves_edges_and_dirty_scope() -> Result<()> {
    for &backend in BACKENDS {
        for extra_pages in [0, 64, 512] {
            run_sample(backend, extra_pages, 0, true, false)?;
        }
        run_sample(backend, 512, 0, true, true)?;
    }
    Ok(())
}

#[test]
#[ignore = "手工运行项目绑定 CLI 基线曲线，不使用 CI 机器耗时做断言"]
fn bound_scan_release_curve() -> Result<()> {
    for &backend in BACKENDS {
        for extra_pages in [0, 64, 512] {
            // 每个样本独立建库；不依赖前一个样本的最终状态。
            for sample in 0..5 {
                run_sample(backend, extra_pages, sample, true, false)?;
            }
        }
    }
    Ok(())
}
