use crate::control::Control;
use anyhow::Result;
use std::{fs::File, io::Read, path::Path, sync::atomic::Ordering};
const BUFFER: usize = 1024 * 1024;

// 哈希读缓冲的线程局部复用：并行哈希的每个工作线程按文件反复到达 full_hash，
// 逐文件分配/释放 1MB 大块（Windows 堆走直接分配）只是纯开销。缓冲随线程存活、
// 长度恒为 BUFFER；本函数是线程内唯一使用者且读循环串行，take/归还式借用即可。
thread_local! {
    static READ_BUFFER: std::cell::RefCell<Vec<u8>> =
        std::cell::RefCell::new(vec![0u8; BUFFER]);
}
fn with_read_buffer<R>(f: impl FnOnce(&mut [u8]) -> Result<R>) -> Result<R> {
    READ_BUFFER.with(|slot| f(&mut slot.borrow_mut()[..]))
}

/// 本地内容判定只关心「是否相同」，固定 BLAKE3：不选算法、不做兼容外部 Hash 清单；
/// 单个文件在一次整理中只计算一次完整哈希（C-12），不再有预哈希采样阶段。
/// P-08：假定处理期间文件不被其他程序改动，故不做读取前后的快照比对。
pub fn full_hash(path: &Path, ctl: &Control) -> Result<String> {
    ctl.checkpoint()?;
    let mut file = File::open(path)?;
    let mut hash = blake3::Hasher::new();
    let hashed = with_read_buffer(|buffer| {
        loop {
            ctl.checkpoint()?;
            let count = file.read(buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            ctl.read_bytes.fetch_add(count as u64, Ordering::Relaxed);
        }
        Ok(())
    });
    hashed?;
    Ok(format!("blake3:{}", hash.finalize().to_hex()))
}

#[cfg(test)]
mod tests {
    use super::full_hash;
    use crate::control::Control;
    use std::fs;
    use std::sync::atomic::Ordering;

    // 覆盖 S-03
    #[test]
    fn full_hash_matches_known_blake3_vector() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a");
        fs::write(&file, b"abc").unwrap();
        let ctl = Control::default();
        assert_eq!(
            full_hash(&file, &ctl).unwrap(),
            "blake3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(ctl.read_bytes.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn full_hash_empty_and_multi_buffer_files() {
        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            full_hash(&empty, &Control::default()).unwrap(),
            format!("blake3:{}", blake3::hash(b"").to_hex())
        );
        // 跨越 1 MiB 读取缓冲边界后仍须得到整文件摘要。
        let data = vec![7u8; 1_048_577];
        let big = temp.path().join("big");
        fs::write(&big, &data).unwrap();
        let ctl = Control::default();
        assert_eq!(
            full_hash(&big, &ctl).unwrap(),
            format!("blake3:{}", blake3::hash(&data).to_hex())
        );
        assert_eq!(ctl.read_bytes.load(Ordering::Relaxed), 1_048_577);
    }

    // 覆盖 C-10
    #[test]
    fn cancelled_hash_does_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a");
        fs::write(&file, b"abc").unwrap();
        let ctl = Control::default();
        ctl.cancel();
        assert!(full_hash(&file, &ctl).is_err());
        assert_eq!(ctl.read_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn full_hash_missing_file_is_error_without_reading() {
        let temp = tempfile::tempdir().unwrap();
        let ctl = Control::default();
        assert!(full_hash(&temp.path().join("missing"), &ctl).is_err());
        assert_eq!(ctl.read_bytes.load(Ordering::Relaxed), 0);
    }
}
