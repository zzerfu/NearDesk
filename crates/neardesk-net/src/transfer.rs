//! 文件与文件夹安全接收引擎（两端共用）。
//!
//! - 规范化并校验相对路径，拒绝 `..`、绝对路径、Windows 盘符前缀与 NUL 字符；
//! - 传输中先写入 `.neardesk.<id>.part` 临时文件，完整落盘后原子重命名为不冲突的目标文件名；
//! - 取消、失败或对象 `Drop` 时自动清理所有未完成的 `.part` 临时文件。

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 默认文件接收目录：系统「下载」目录下的 `NearDesk` 子目录。
pub fn default_download_dir() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");

    match home {
        Some(base) if !base.is_empty() => PathBuf::from(base).join("Downloads").join("NearDesk"),
        _ => PathBuf::from("NearDesk"),
    }
}

/// 校验并清理对端发来的相对路径，防止目录穿越与非法文件名。
pub fn sanitize_relative_path(raw: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        bail!("路径包含非法空字符");
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        bail!("不允许绝对路径：{raw}");
    }

    let mut clean = PathBuf::new();
    for (idx, seg) in normalized.split('/').enumerate() {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            bail!("不允许包含上级目录跳转：{raw}");
        }
        if idx == 0 && seg.contains(':') {
            bail!("不允许包含盘符前缀：{raw}");
        }
        clean.push(seg);
    }

    if clean.as_os_str().is_empty() {
        bail!("文件相对路径为空");
    }
    Ok(clean)
}

/// 若目标路径已存在，则自动追加 `(1)`、`(2)`… 避免静默覆盖已有文件。
pub fn unique_file_path(target: &Path) -> PathBuf {
    if !target.exists() {
        return target.to_path_buf();
    }
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");

    for idx in 1u32..=10_000 {
        let name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}.neardesk.{}", std::process::id()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferOutcome {
    Accepted,
    Completed { saved_path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkOutcome {
    Progress {
        received_bytes: u64,
        should_ack: bool,
    },
    Completed {
        saved_path: String,
        total_bytes: u64,
    },
}

struct ActiveReceive {
    rel_path: String,
    target_path: PathBuf,
    part_path: PathBuf,
    file: File,
    expected_size: u64,
    received_bytes: u64,
    last_ack_bytes: u64,
}

/// 文件接收状态机（单线程或受外层互斥锁保护顺序写入）。
pub struct FileReceiver {
    root: PathBuf,
    active: HashMap<u32, ActiveReceive>,
}

impl FileReceiver {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            active: HashMap::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn set_root(&mut self, root: PathBuf) {
        self.root = root;
    }

    pub fn active_info(&self, transfer_id: u32) -> Option<(&str, u64)> {
        self.active
            .get(&transfer_id)
            .map(|item| (item.rel_path.as_str(), item.expected_size))
    }

    /// 响应对端 `FileOffer`：创建目录或空文件立即完成，否则打开 `.part` 临时文件准备收包。
    pub fn offer(
        &mut self,
        transfer_id: u32,
        raw_path: &str,
        size: u64,
        is_dir: bool,
    ) -> Result<OfferOutcome> {
        if self.active.contains_key(&transfer_id) {
            bail!("传输编号 {transfer_id} 已存在");
        }
        let rel = sanitize_relative_path(raw_path)?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let dest = self.root.join(&rel);

        if is_dir {
            fs::create_dir_all(&dest)
                .with_context(|| format!("创建接收目录失败：{}", dest.display()))?;
            return Ok(OfferOutcome::Completed {
                saved_path: dest.to_string_lossy().into_owned(),
            });
        }

        let parent = dest.parent().context("无法解析目标文件的父目录")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("创建父目录失败：{}", parent.display()))?;

        if size == 0 {
            let final_path = unique_file_path(&dest);
            File::create(&final_path)
                .with_context(|| format!("创建空文件失败：{}", final_path.display()))?;
            return Ok(OfferOutcome::Completed {
                saved_path: final_path.to_string_lossy().into_owned(),
            });
        }

        let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let part_path = parent.join(format!(".{file_name}.neardesk.{transfer_id}.part"));
        let file = File::create(&part_path)
            .with_context(|| format!("创建临时接收文件失败：{}", part_path.display()))?;

        self.active.insert(
            transfer_id,
            ActiveReceive {
                rel_path: rel_str,
                target_path: dest,
                part_path,
                file,
                expected_size: size,
                received_bytes: 0,
                last_ack_bytes: 0,
            },
        );
        Ok(OfferOutcome::Accepted)
    }

    /// 顺序写入一个文件分片；收齐全部字节并刷新后重命名为最终文件。
    pub fn write_chunk(
        &mut self,
        transfer_id: u32,
        offset: u64,
        data: &[u8],
        eof: bool,
    ) -> Result<ChunkOutcome> {
        let Some(active) = self.active.get_mut(&transfer_id) else {
            bail!("未知的文件传输编号：{transfer_id}");
        };

        if offset != active.received_bytes {
            let err = anyhow::anyhow!(
                "文件分片偏移不连续：期望 {}，收到 {offset}",
                active.received_bytes
            );
            let _ = self.cancel(transfer_id);
            return Err(err);
        }

        let Some(next_bytes) = active.received_bytes.checked_add(data.len() as u64) else {
            let _ = self.cancel(transfer_id);
            bail!("文件大小计数溢出");
        };
        if next_bytes > active.expected_size {
            let expected = active.expected_size;
            let _ = self.cancel(transfer_id);
            bail!("接收字节数超出声明大小：{next_bytes} > {expected}");
        }

        if !data.is_empty() {
            if let Err(err) = active.file.write_all(data) {
                let _ = self.cancel(transfer_id);
                return Err(err).context("写入临时文件失败");
            }
        }
        active.received_bytes = next_bytes;

        if active.received_bytes == active.expected_size {
            let Some(mut finished) = self.active.remove(&transfer_id) else {
                bail!("文件接收状态异常：传输 {transfer_id} 已失效");
            };
            if let Err(err) = finished.file.flush() {
                drop(finished.file);
                let _ = fs::remove_file(&finished.part_path);
                return Err(err).context("刷新文件缓冲失败");
            }
            drop(finished.file);

            let final_path = unique_file_path(&finished.target_path);
            if let Err(err) = fs::rename(&finished.part_path, &final_path) {
                let _ = fs::remove_file(&finished.part_path);
                return Err(err).with_context(|| {
                    format!(
                        "重命名临时文件失败：{} -> {}",
                        finished.part_path.display(),
                        final_path.display()
                    )
                });
            }
            return Ok(ChunkOutcome::Completed {
                saved_path: final_path.to_string_lossy().into_owned(),
                total_bytes: finished.expected_size,
            });
        }

        if eof {
            let expected = active.expected_size;
            let got = active.received_bytes;
            let _ = self.cancel(transfer_id);
            bail!("文件在未收完时提前结束：{got} / {expected} 字节");
        }

        const ACK_INTERVAL: u64 = 1024 * 1024;
        let should_ack =
            active.received_bytes.saturating_sub(active.last_ack_bytes) >= ACK_INTERVAL;
        if should_ack {
            active.last_ack_bytes = active.received_bytes;
        }
        Ok(ChunkOutcome::Progress {
            received_bytes: active.received_bytes,
            should_ack,
        })
    }

    /// 取消某个传输并清理对应临时文件。
    pub fn cancel(&mut self, transfer_id: u32) -> Option<String> {
        let active = self.active.remove(&transfer_id)?;
        let rel = active.rel_path;
        let part_path = active.part_path;
        drop(active.file);
        let _ = fs::remove_file(&part_path);
        Some(rel)
    }

    /// 清理全部未完成传输的临时文件。
    pub fn clear(&mut self) {
        let items: Vec<ActiveReceive> = self.active.drain().map(|(_, v)| v).collect();
        for item in items {
            let part_path = item.part_path;
            drop(item.file);
            let _ = fs::remove_file(&part_path);
        }
    }
}

impl Drop for FileReceiver {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "neardesk_transfer_test_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_rejects_traversal_and_unsafe_paths() {
        for bad in [
            "",
            ".",
            "..",
            "../secret.txt",
            "a/../../b",
            "/etc/passwd",
            "\\Windows\\System32",
            "C:\\evil.exe",
            "C:rel.txt",
            "bad\0name.txt",
        ] {
            assert!(sanitize_relative_path(bad).is_err(), "应拒绝路径：{bad:?}");
        }

        assert_eq!(
            sanitize_relative_path("docs\\sub/hello.txt").unwrap(),
            PathBuf::from("docs").join("sub").join("hello.txt")
        );
    }

    #[test]
    fn receives_nested_folder_empty_dir_empty_file_and_collision_rename() {
        let root = temp_dir("nested");
        let mut rx = FileReceiver::new(root.clone());

        // 1) 空文件夹
        assert!(matches!(
            rx.offer(1, "project/empty_dir", 0, true).unwrap(),
            OfferOutcome::Completed { .. }
        ));
        assert!(root.join("project/empty_dir").is_dir());

        // 2) 空文件
        assert!(matches!(
            rx.offer(2, "project/empty.txt", 0, false).unwrap(),
            OfferOutcome::Completed { .. }
        ));
        assert_eq!(fs::read(root.join("project/empty.txt")).unwrap(), b"");

        // 3) 分片文件 + 重名冲突自动重命名
        assert_eq!(
            rx.offer(3, "project/hello.txt", 11, false).unwrap(),
            OfferOutcome::Accepted
        );
        assert!(matches!(
            rx.write_chunk(3, 0, b"hello ", false).unwrap(),
            ChunkOutcome::Progress {
                received_bytes: 6,
                should_ack: false
            }
        ));
        match rx.write_chunk(3, 6, b"world", true).unwrap() {
            ChunkOutcome::Completed {
                saved_path,
                total_bytes,
            } => {
                assert_eq!(total_bytes, 11);
                assert_eq!(fs::read(&saved_path).unwrap(), b"hello world");
            }
            other => panic!("期望 Completed，实际 {other:?}"),
        }

        // 同名再次发送，应落盘为 hello (1).txt
        assert_eq!(
            rx.offer(4, "project/hello.txt", 5, false).unwrap(),
            OfferOutcome::Accepted
        );
        match rx.write_chunk(4, 0, b"again", true).unwrap() {
            ChunkOutcome::Completed { saved_path, .. } => {
                assert!(saved_path.ends_with("hello (1).txt"));
                assert_eq!(fs::read(&saved_path).unwrap(), b"again");
            }
            other => panic!("期望 Completed，实际 {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_and_drop_remove_partial_temp_files() {
        let root = temp_dir("cleanup");
        {
            let mut rx = FileReceiver::new(root.clone());
            rx.offer(10, "a.bin", 100, false).unwrap();
            rx.write_chunk(10, 0, b"1234", false).unwrap();
            assert!(root.join(".a.bin.neardesk.10.part").exists());

            assert_eq!(rx.cancel(10).as_deref(), Some("a.bin"));
            assert!(!root.join(".a.bin.neardesk.10.part").exists());

            rx.offer(11, "b.bin", 100, false).unwrap();
            rx.write_chunk(11, 0, b"5678", false).unwrap();
            assert!(root.join(".b.bin.neardesk.11.part").exists());
        }
        assert!(!root.join(".b.bin.neardesk.11.part").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_out_of_order_oversized_early_eof_and_cleans_up() {
        let root = temp_dir("errors");
        let mut rx = FileReceiver::new(root.clone());

        rx.offer(20, "c.bin", 10, false).unwrap();
        assert!(
            rx.offer(20, "dup.bin", 10, false).is_err(),
            "重复传输编号应被拒绝"
        );
        assert!(
            rx.write_chunk(20, 1, b"a", false).is_err(),
            "非连续偏移应被拒绝"
        );
        assert!(
            !root.join(".c.bin.neardesk.20.part").exists(),
            "出错后应清理临时文件"
        );
        assert!(rx.active_info(20).is_none());

        rx.offer(21, "d.bin", 4, false).unwrap();
        assert!(
            rx.write_chunk(21, 0, b"12345", false).is_err(),
            "超出声明大小应被拒绝"
        );
        assert!(rx.active_info(21).is_none());

        rx.offer(22, "e.bin", 10, false).unwrap();
        assert!(
            rx.write_chunk(22, 0, b"123", true).is_err(),
            "提前 EOF 应被拒绝"
        );
        assert!(!root.join(".e.bin.neardesk.22.part").exists());

        assert!(
            rx.write_chunk(999, 0, b"x", false).is_err(),
            "未知传输编号应被拒绝"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
