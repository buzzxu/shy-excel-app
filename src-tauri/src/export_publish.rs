//! 单文件导出归位：完整产物原子发布，决不覆盖现有文件。
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// 在下载目录发布一个完整的工作簿。新建硬链接是同一文件系统内的原子操作，
/// 如果同名路径已存在（包括目录、符号链接），不会替换它；重名时尝试下一个序号。
fn publish_no_replace(
    src: &Path,
    dir: &Path,
    base: &str,
    ext: &str,
    mut link: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let mut n = 1u64;
    loop {
        let name = if n == 1 {
            format!("{base}.{ext}")
        } else {
            format!("{base} ({n}).{ext}")
        };
        let target = dir.join(name);
        match link(src, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n = n.checked_add(1).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::AlreadyExists, "导出文件序号已用尽")
                })?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// 源文件属于本任务独占的工作目录。只有成功发布完整文件后才尝试清理源文件。
/// 不支持硬链接（如 FAT/exFAT、部分网络盘）或跨设备时，原地交付完整产物；
/// 不退回可能覆盖其它任务文件或暴露半成品的 rename/copy。
pub(crate) fn finalize_single_export(src: &Path, dir: &Path, work: &Path, base: &str) -> PathBuf {
    let ext = src.extension().and_then(|s| s.to_str()).unwrap_or("xlsx");
    match publish_no_replace(src, dir, base, ext, |src, dst| fs::hard_link(src, dst)) {
        Ok(target) => {
            if fs::remove_file(src).is_ok() {
                let _ = fs::remove_dir(work);
            }
            target
        }
        Err(_) => src.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            loop {
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("shyexcel_publish_{}_{n}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("创建测试目录失败: {e}"),
                }
            }
        }

        fn job(&self, name: &str, bytes: &[u8]) -> (PathBuf, PathBuf) {
            let work = self.0.join(name);
            fs::create_dir(&work).unwrap();
            let src = work.join("workbook.xlsx");
            fs::write(&src, bytes).unwrap();
            (work, src)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn two_jobs_contend_for_exactly_the_same_candidate() {
        let dl = TestDir::new();
        let (_wa, a) = dl.job("job-a", b"workbook A");
        let (_wb, b) = dl.job("job-b", b"workbook B");
        let ready = Arc::new(Barrier::new(2));
        let dir = &dl.0;
        let published = thread::scope(|s| {
            let workers = [a, b].map(|src| {
                let ready = ready.clone();
                s.spawn(move || {
                    let mut first = true;
                    let target = publish_no_replace(&src, dir, "export", "xlsx", |src, dst| {
                        if first {
                            first = false;
                            assert_eq!(dst, dir.join("export.xlsx"));
                            ready.wait();
                        }
                        fs::hard_link(src, dst)
                    })
                    .unwrap();
                    (src, target)
                })
            });
            workers.map(|w| w.join().unwrap())
        });
        assert_ne!(published[0].1, published[1].1);
        for (src, target) in &published {
            assert_eq!(fs::read(src).unwrap(), fs::read(target).unwrap());
        }
        assert!(dir.join("export.xlsx").is_file());
        assert!(dir.join("export (2).xlsx").is_file());
    }

    #[test]
    fn finalize_preserves_existing_files_and_returns_own_paths() {
        let dl = TestDir::new();
        let existing = dl.0.join("export.xlsx");
        fs::write(&existing, b"existing workbook").unwrap();
        let ready = Arc::new(Barrier::new(8));
        let dir = &dl.0;
        let results = thread::scope(|s| {
            let workers: Vec<_> = (0..8)
                .map(|n| {
                    let bytes = format!("workbook {n}").into_bytes();
                    let (work, src) = dl.job(&format!("job-{n}"), &bytes);
                    let ready = ready.clone();
                    s.spawn(move || {
                        ready.wait();
                        let target = finalize_single_export(&src, dir, &work, "export");
                        assert_eq!(target.parent(), Some(dir.as_path()));
                        assert!(!work.exists());
                        (target, bytes)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            results
                .iter()
                .map(|(path, _)| path)
                .collect::<HashSet<_>>()
                .len(),
            8
        );
        for (target, bytes) in results {
            assert_eq!(fs::read(target).unwrap(), bytes);
        }
        assert_eq!(fs::read(existing).unwrap(), b"existing workbook");
    }

    #[test]
    fn publication_failure_keeps_complete_original_workbook() {
        let dl = TestDir::new();
        let (work, src) = dl.job("job", b"complete workbook");
        // 目标目录不存在，模拟文件系统拒绝发布，必须返回工作目录中的完整产物。
        let result = finalize_single_export(&src, &dl.0.join("missing"), &work, "export");
        assert_eq!(result, src);
        assert_eq!(fs::read(&result).unwrap(), b"complete workbook");
        assert!(work.is_dir());
        assert!(!dl.0.join("export.xlsx").exists());
    }

    #[test]
    fn normal_single_file_keeps_name_extension_and_cleans_work_directory() {
        let dl = TestDir::new();
        let (work, src) = dl.job("job", b"complete workbook");
        let target = finalize_single_export(&src, &dl.0, &work, "export");
        assert_eq!(target, dl.0.join("export.xlsx"));
        assert_eq!(fs::read(target).unwrap(), b"complete workbook");
        assert!(!work.exists());
    }

    #[cfg(unix)]
    #[test]
    fn existing_dangling_symlink_is_not_replaced() {
        let dl = TestDir::new();
        let original = dl.0.join("export.xlsx");
        let missing = dl.0.join("missing.xlsx");
        std::os::unix::fs::symlink(&missing, &original).unwrap();
        let (work, src) = dl.job("job", b"complete workbook");
        let target = finalize_single_export(&src, &dl.0, &work, "export");
        assert_eq!(target, dl.0.join("export (2).xlsx"));
        assert_eq!(fs::read_link(original).unwrap(), missing);
        assert_eq!(fs::read(target).unwrap(), b"complete workbook");
        assert!(!work.exists());
    }
}
