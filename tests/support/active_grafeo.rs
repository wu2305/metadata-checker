//! `.grafeo` 用例的公共入口：按生产口径扫描，并打开当前生效的那一代图库。
//!
//! 扫描把结果写进候选文件，再切换 `<db>.active` 指针，所以 `db` 这个路径本身不是图库。
//! 用例必须经指针找到生效的候选，直接打开 `db` 只会得到一个新建的空库。

use metadata_checker::grafeo_generation::{ActivePointer, reopen_complete_grafeo_candidate};
use metadata_checker::graph_grafeo::GrafeoGraphStore;
use metadata_checker::ownership::ProjectBinding;
use metadata_checker::scanner::IndexReportWithDiagnostics;
use metadata_checker::scanner::indexer::ProjectIndexer;
use std::path::{Path, PathBuf};

/// 用例统一使用的项目绑定：`.grafeo` 扫描必须带绑定。
pub fn binding() -> ProjectBinding {
    ProjectBinding::new("grafeo-tests").expect("binding")
}

/// 走生产扫描入口。
pub fn scan(project: &Path, db: &Path) -> anyhow::Result<IndexReportWithDiagnostics> {
    ProjectIndexer::scan_with_diagnostics_for_project(project, db, &binding())
}

/// 当前生效的图库文件；同时校验它的 manifest 完整且与指针一致。
pub fn active_path(db: &Path) -> PathBuf {
    reopen_complete_grafeo_candidate(&ActivePointer::for_database(db)).expect("active generation")
}

/// 打开当前生效的图库。
pub fn open(db: &Path) -> GrafeoGraphStore {
    GrafeoGraphStore::open_with_ownership(&active_path(db), &binding()).expect("open active grafeo")
}
