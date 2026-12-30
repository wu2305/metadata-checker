use anyhow::{Context, Result};
use std::path::Path;
use std::time::SystemTime;

// ============================================================================
// M36 DocumentProvider：内容读取抽象
// ============================================================================

/// 文档内容读取抽象。
///
/// M36 的边界：只负责 `read_bytes` / `read_to_string` / `metadata`，
/// 不增加 `write_bytes`；写入 session/cache 放到 M40。
/// 目录遍历（discover files）放到 M39 `ProjectIndexer`。
///
/// 长期意义上的 StorageProvider（redb / IndexedDB / memory index）
/// 由 M39/M99 引入真正的存储后端抽象，M36 不替换现有 redb。
pub trait DocumentProvider {
    /// 读取原始字节。
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>>;

    /// 读取文件元数据。
    fn metadata(&self, path: &Path) -> Result<DocumentFileMetadata>;

    /// 读取 UTF-8 文本。
    fn read_to_string(&self, path: &Path) -> Result<String> {
        let bytes = self.read_bytes(path)?;
        String::from_utf8(bytes)
            .with_context(|| format!("Failed to decode UTF-8 from: {}", path.display()))
    }
}

/// 文档层文件元数据。
///
/// 只保留扫描和增量判断需要的稳定字段，避免上层直接依赖
/// `std::fs::Metadata` 这种本地文件系统专用类型。
#[derive(Debug, Clone)]
pub struct DocumentFileMetadata {
    pub modified: Option<SystemTime>,
    pub size: u64,
}

/// 目录枚举与打开不是原子操作。Unix 上避免等候 FIFO 的另一端，并以已打开的句柄
/// 重新检查文件类型。仍允许符号链接指向普通文件。
pub(crate) fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    #[cfg(all(unix, feature = "cli-local"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.read(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected a regular file at {}", path.display()),
        ));
    }
    Ok(file)
}

/// 在核验过类型的同一个句柄上读取，避免再次按路径打开。
pub(crate) fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// 本地文件系统文档读取实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalDocumentProvider;

impl DocumentProvider for LocalDocumentProvider {
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        read_regular(path).with_context(|| format!("Failed to read file: {}", path.display()))
    }

    fn metadata(&self, path: &Path) -> Result<DocumentFileMetadata> {
        let metadata = std::fs::metadata(path)
            .with_context(|| format!("Failed to read metadata: {}", path.display()))?;
        Ok(DocumentFileMetadata {
            modified: metadata.modified().ok(),
            size: metadata.len(),
        })
    }
}

// ============================================================================
// 向后兼容别名（M36 保留）
// ============================================================================

/// 兼容别名：旧代码中的 `StorageProvider` 等同于 `DocumentProvider`。
///
/// M36 重命名后保留此别名，避免一次性改动所有调用方。
/// 新代码应优先使用 `DocumentProvider`。
pub trait StorageProvider: DocumentProvider {}

impl<T: DocumentProvider> StorageProvider for T {}

/// 兼容别名：旧代码中的 `LocalStorageProvider` 等同于 `LocalDocumentProvider`。
pub use LocalDocumentProvider as LocalStorageProvider;

/// 兼容别名：旧代码中的 `StorageFileMetadata` 等同于 `DocumentFileMetadata`。
pub type StorageFileMetadata = DocumentFileMetadata;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    struct MemoryDocumentProvider {
        path: PathBuf,
        bytes: Vec<u8>,
    }

    impl DocumentProvider for MemoryDocumentProvider {
        fn read_bytes(&self, path: &Path) -> Result<Vec<u8>> {
            if path == self.path {
                Ok(self.bytes.clone())
            } else {
                anyhow::bail!("missing memory file: {}", path.display())
            }
        }

        fn metadata(&self, path: &Path) -> Result<DocumentFileMetadata> {
            if path == self.path {
                Ok(DocumentFileMetadata {
                    modified: Some(SystemTime::UNIX_EPOCH),
                    size: self.bytes.len() as u64,
                })
            } else {
                anyhow::bail!("missing memory file metadata: {}", path.display())
            }
        }
    }

    #[test]
    fn test_document_provider_read_to_string_uses_provider_bytes() {
        let storage = MemoryDocumentProvider {
            path: PathBuf::from("memory.spg"),
            bytes: br#"{"canvas":{}}"#.to_vec(),
        };

        let text = storage
            .read_to_string(Path::new("memory.spg"))
            .expect("memory file should decode");
        assert_eq!(text, r#"{"canvas":{}}"#);
    }

    /// 模拟目录扫描完才被管道替换的文档。通过线程超时让旧实现也能给出测试失败。
    #[cfg(all(unix, feature = "cli-local"))]
    #[test]
    fn replaced_document_rejects_fifo_without_waiting_for_a_writer() {
        let root = std::env::temp_dir().join(format!(
            "mc-fifo-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("target.spg");
        let link = root.join("alias.spg");
        std::fs::write(&path, b"{}").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(LocalDocumentProvider.read_bytes(&link).unwrap(), b"{}");
        std::fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader =
            std::thread::spawn(move || send.send(read_regular(&link).unwrap_err().kind()).unwrap());
        let outcome = receive.recv_timeout(std::time::Duration::from_secs(3));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(outcome.unwrap(), std::io::ErrorKind::InvalidData);
        reader.join().unwrap();
    }

    #[test]
    fn test_local_document_provider_is_storage_provider_alias() {
        fn takes_storage(
            _: &dyn StorageProvider,
            _: &dyn DocumentProvider,
            _: &dyn StorageProvider,
            _: &dyn DocumentProvider,
            _: &dyn StorageProvider,
            _: &dyn DocumentProvider,
            _: &dyn StorageProvider,
            _: &dyn DocumentProvider,
        ) {
        }
        let local = LocalDocumentProvider;
        takes_storage(
            &local, &local, &local, &local, &local, &local, &local, &local,
        );
    }
}
