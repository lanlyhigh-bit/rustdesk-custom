use super::local_file::LocalFile;
use crate::{platform::unix::local_file::construct_file_list, ClipboardFile, CliprdrError};
use hbb_common::{
    bytes::{BufMut, BytesMut},
    log,
};
use parking_lot::Mutex;
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::SystemTime, usize};

const MAX_CONN_SNAPSHOTS: usize = 32;

lazy_static::lazy_static! {
    // local files are cached, this value should not be changed when copying files
    // Because `CliprdrFileContentsRequest` only contains the index of the file in the list.
    // We need to keep the file list in the same order as the remote side.
    // We may add a `FileId` field to `CliprdrFileContentsRequest` in the future.
    static ref CLIP_FILES: Arc<Mutex<ClipFiles>> = Default::default();
}

#[derive(Debug)]
enum FileContentsRequest {
    Size {
        stream_id: i32,
        file_idx: usize,
    },

    Range {
        stream_id: i32,
        file_idx: usize,
        offset: u64,
        length: u64,
    },
}

// Cheap fingerprint of one top-level selected entry. A change in size/mtime --
// or a directory in the selection -- forces sync_files() to rebuild (see below).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct FileSig {
    size: u64,
    mtime: Option<SystemTime>,
    is_dir: bool,
}

// Stat the top-level selected paths only (no recursion), same order as `files`.
fn fingerprint(files: &[String]) -> Vec<FileSig> {
    files
        .iter()
        .map(|s| match std::fs::metadata(s) {
            Ok(mt) => FileSig {
                size: mt.len(),
                mtime: mt.modified().ok(),
                is_dir: mt.is_dir(),
            },
            Err(_) => FileSig::default(),
        })
        .collect()
}

#[derive(Default, Clone)]
struct ConnFileSnapshot {
    seq: u64,
    file_list: Vec<Arc<Mutex<LocalFile>>>,
    first_file_index: usize,
}

#[derive(Default)]
struct ClipFiles {
    files: Vec<String>,
    // Fingerprint of `files` (same len/order); detects in-place edits on re-copy.
    sigs: Vec<FileSig>,
    file_list: Vec<Arc<Mutex<LocalFile>>>,
    first_file_index: usize,
    files_pdu: Vec<u8>,
    // 按连接保存 FormatDataRequest 时的文件列表快照（仅克隆 Arc），避免传输大文件期间
    // 本机剪贴板变更覆盖正在拉取的文件索引。
    conn_snapshots: HashMap<i32, ConnFileSnapshot>,
    next_snapshot_seq: u64,
}

impl ClipFiles {
    fn clear(&mut self) {
        self.files.clear();
        self.sigs.clear();
        self.file_list.clear();
        self.first_file_index = usize::MAX;
        self.files_pdu.clear();
        self.conn_snapshots.clear();
    }

    fn sync_files(
        &mut self,
        clipboard_files: &[String],
        sigs: Vec<FileSig>,
    ) -> Result<(), CliprdrError> {
        let clipboard_paths = clipboard_files
            .iter()
            .map(|s| PathBuf::from(s))
            .collect::<Vec<_>>();
        let raw_list = construct_file_list(&clipboard_paths)?;
        self.first_file_index = raw_list
            .iter()
            .position(|f| !f.path.is_dir())
            .unwrap_or(usize::MAX);
        self.file_list = raw_list
            .into_iter()
            .map(|f| Arc::new(Mutex::new(f)))
            .collect();
        self.files = clipboard_files.to_vec();
        self.sigs = sigs;
        Ok(())
    }

    fn build_file_list_pdu(&mut self) -> Result<(), CliprdrError> {
        let mut data = BytesMut::with_capacity(4 + 592 * self.file_list.len());
        data.put_u32_le(self.file_list.len() as u32);
        for file in self.file_list.iter() {
            data.put(file.lock().as_bin()?.as_slice());
        }
        self.files_pdu = data.to_vec();
        Ok(())
    }

    fn snapshot_for_conn(&mut self, conn_id: i32) -> Vec<u8> {
        if self.conn_snapshots.len() >= MAX_CONN_SNAPSHOTS
            && !self.conn_snapshots.contains_key(&conn_id)
        {
            if let Some(oldest_conn) = self
                .conn_snapshots
                .iter()
                .min_by_key(|(_, snap)| snap.seq)
                .map(|(&id, _)| id)
            {
                self.conn_snapshots.remove(&oldest_conn);
            }
        }
        self.next_snapshot_seq = self.next_snapshot_seq.wrapping_add(1);
        let seq = self.next_snapshot_seq;
        self.conn_snapshots.insert(
            conn_id,
            ConnFileSnapshot {
                seq,
                file_list: self.file_list.clone(),
                first_file_index: self.first_file_index,
            },
        );
        self.files_pdu.clone()
    }

    fn clear_conn_snapshot(&mut self, conn_id: i32) {
        self.conn_snapshots.remove(&conn_id);
    }

    fn active_list(&self, conn_id: i32) -> (&[Arc<Mutex<LocalFile>>], usize) {
        if let Some(snap) = self.conn_snapshots.get(&conn_id) {
            (&snap.file_list, snap.first_file_index)
        } else {
            (&self.file_list, self.first_file_index)
        }
    }

    fn get_files_for_audit(
        file_list: &[Arc<Mutex<LocalFile>>],
        first_file_index: usize,
        request: &FileContentsRequest,
    ) -> Option<ClipboardFile> {
        if let FileContentsRequest::Range {
            file_idx, offset, ..
        } = request
        {
            if *file_idx == first_file_index && *offset == 0 {
                let files: Vec<(String, u64)> = file_list
                    .iter()
                    .filter_map(|f| {
                        let f = f.lock();
                        if f.path.is_file() {
                            Some((f.path.to_string_lossy().to_string(), f.size))
                        } else {
                            None
                        }
                    })
                    .collect::<_>();
                if files.is_empty() {
                    return None;
                } else {
                    return Some(ClipboardFile::Files { files });
                }
            }
        }
        None
    }
}

fn decode_file_contents_request(
    stream_id: i32,
    list_index: i32,
    dw_flags: i32,
    n_position_low: i32,
    n_position_high: i32,
    cb_requested: i32,
) -> Result<FileContentsRequest, CliprdrError> {
    let file_idx = usize::try_from(list_index).map_err(|_| CliprdrError::InvalidRequest {
        description: format!("negative file index {list_index}"),
    })?;
    if dw_flags == 0x1 {
        Ok(FileContentsRequest::Size {
            stream_id,
            file_idx,
        })
    } else if dw_flags == 0x2 {
        // 先转无符号 u32 再扩宽为 u64，避免 >2GB 偏移时 i32 符号扩展污染高 32 位。
        let offset = ((n_position_high as u32) as u64) << 32 | ((n_position_low as u32) as u64);
        let length = (cb_requested as u32) as u64;
        Ok(FileContentsRequest::Range {
            stream_id,
            file_idx,
            offset,
            length,
        })
    } else {
        Err(CliprdrError::InvalidRequest {
            description: format!("got invalid FileContentsRequest, dw_flags: {dw_flags}"),
        })
    }
}

fn serve_file_contents_unlocked(
    conn_id: i32,
    target: Arc<Mutex<LocalFile>>,
    next_file: Option<Arc<Mutex<LocalFile>>>,
    request: FileContentsRequest,
) -> Result<ClipboardFile, CliprdrError> {
    let file_contents_resp = match request {
        FileContentsRequest::Size {
            stream_id,
            file_idx,
        } => {
            log::debug!("file contents (size) requested from conn: {}", conn_id);
            let file = target.lock();
            log::debug!("conn {} requested file-{}: {}", conn_id, file_idx, file.name);
            ClipboardFile::FileContentsResponse {
                msg_flags: 0x1,
                stream_id,
                requested_data: file.size.to_le_bytes().to_vec(),
            }
        }
        FileContentsRequest::Range {
            stream_id,
            file_idx,
            offset,
            length,
        } => {
            log::debug!(
                "file contents (range from {} length {}) request from conn: {}",
                offset,
                length,
                conn_id
            );
            let mut file = target.lock();
            log::debug!("conn {} requested file-{}: {}", conn_id, file_idx, file.name);

            if offset > file.size {
                log::error!("invalid reading offset requested from conn: {}", conn_id);
                return Err(CliprdrError::InvalidRequest {
                    description: format!(
                        "invalid reading offset requested from conn: {}",
                        conn_id
                    ),
                });
            }
            let read_size = length.min(file.size.saturating_sub(offset));
            let mut buf = vec![0u8; read_size as usize];
            file.read_exact_at(&mut buf, offset)?;

            ClipboardFile::FileContentsResponse {
                msg_flags: 0x1,
                stream_id,
                requested_data: buf,
            }
        }
    };

    log::debug!("file contents sent to conn: {}", conn_id);
    // 预热下一个文件失败时仅记录日志，避免无权限的后续文件误伤当前已读成功的文件。
    if let Some(next_file) = next_file {
        if let Err(e) = next_file.lock().load_handle() {
            log::debug!("hot reload next clipboard file skipped: {:?}", e);
        }
    }
    Ok(file_contents_resp)
}

#[inline]
pub fn clear_files() {
    CLIP_FILES.lock().clear();
}

pub fn read_file_contents(
    conn_id: i32,
    stream_id: i32,
    list_index: i32,
    dw_flags: i32,
    n_position_low: i32,
    n_position_high: i32,
    cb_requested: i32,
) -> Vec<Result<ClipboardFile, CliprdrError>> {
    let fcr = match decode_file_contents_request(
        stream_id,
        list_index,
        dw_flags,
        n_position_low,
        n_position_high,
        cb_requested,
    ) {
        Ok(req) => req,
        Err(e) => return vec![Err(e)],
    };

    let file_idx = match &fcr {
        FileContentsRequest::Size { file_idx, .. }
        | FileContentsRequest::Range { file_idx, .. } => *file_idx,
    };

    // 仅在取目标文件句柄 Arc 与审计信息时短暂持有全局锁，文件 open/read 放在锁外执行，
    // 防止 macOS TCC 文件夹授权弹窗或慢 I/O 永久死锁全局剪贴板服务。
    let (target, next_file, audit_msg) = {
        let clip_files = CLIP_FILES.lock();
        let (list, first_file_index) = clip_files.active_list(conn_id);
        let Some(target) = list.get(file_idx).cloned() else {
            log::error!(
                "invalid file index {} requested from conn: {}",
                file_idx,
                conn_id
            );
            return vec![Err(CliprdrError::InvalidRequest {
                description: format!(
                    "invalid file index {} requested from conn: {}",
                    file_idx, conn_id
                ),
            })];
        };
        let next_file = list
            .iter()
            .skip(file_idx + 1)
            .find(|f| !f.lock().is_dir)
            .cloned();
        let audit_msg = ClipFiles::get_files_for_audit(list, first_file_index, &fcr);
        (target, next_file, audit_msg)
    };

    let mut res = vec![];
    if let Some(files_res) = audit_msg {
        res.push(Ok(files_res));
    }
    res.push(serve_file_contents_unlocked(conn_id, target, next_file, fcr));
    res
}

pub fn sync_files(files: &[String]) -> Result<(), CliprdrError> {
    // Dedup: skip the rebuild only when paths + sizes + mtimes match and no dir is
    // selected (a dir's own mtime doesn't change when a file inside it is edited).
    let current = fingerprint(files);
    let mut files_lock = CLIP_FILES.lock();
    if files_lock.files == files
        && files_lock.sigs == current
        && !current.iter().any(|sig| sig.is_dir)
    {
        return Ok(());
    }
    files_lock.sync_files(files, current)?;
    files_lock.build_file_list_pdu()
}

pub fn get_file_list_pdu() -> Vec<u8> {
    CLIP_FILES.lock().files_pdu.clone()
}

pub fn get_file_list_pdu_for_conn(conn_id: i32) -> Vec<u8> {
    CLIP_FILES.lock().snapshot_for_conn(conn_id)
}

pub fn clear_conn_snapshot(conn_id: i32) {
    CLIP_FILES.lock().clear_conn_snapshot(conn_id);
}

#[cfg(test)]
mod sig_test {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Unique temp dir under the system temp dir; removed on drop (no dev-dep).
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mut dir = std::env::temp_dir();
            dir.push(format!("rustdesk_sig_test_{}_{}", tag, nanos));
            fs::create_dir_all(&dir).unwrap();
            TmpDir(dir)
        }
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn path_str(p: &PathBuf) -> String {
        p.to_string_lossy().to_string()
    }

    #[test]
    fn fingerprint_missing_path_is_default() {
        let tmp = TmpDir::new("missing");
        let missing = path_str(&tmp.join("does_not_exist.bin"));
        let sigs = fingerprint(&[missing]);
        assert_eq!(sigs.len(), 1);
        // A path that can't be stat'd -> default sig, which forces a rebuild.
        assert_eq!(sigs[0], FileSig::default());
        assert_eq!(sigs[0].mtime, None);
    }

    #[test]
    fn fingerprint_detects_inplace_edit() {
        let tmp = TmpDir::new("edit");
        let file = tmp.join("a.bin");
        fs::write(&file, b"small").unwrap();
        let p = path_str(&file);

        let before = fingerprint(&[p.clone()]);
        // Same content, same path: fingerprint must be stable.
        let again = fingerprint(&[p.clone()]);
        assert_eq!(before, again);
        assert_eq!(before[0].size, 5);
        assert!(!before[0].is_dir);

        // Edit in place so the file grows.
        fs::write(&file, b"much larger contents than before").unwrap();
        let after = fingerprint(&[p]);
        assert_ne!(before, after);
        assert!(after[0].size > before[0].size);
    }

    #[test]
    fn fingerprint_flags_directory() {
        let tmp = TmpDir::new("dir");
        let sub = tmp.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        let sigs = fingerprint(&[path_str(&sub)]);
        assert_eq!(sigs.len(), 1);
        assert!(sigs[0].is_dir);
    }

    static GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn recopy_after_edit_refreshes_cached_size() {
        let _guard = GLOBAL_TEST_LOCK.lock();
        let tmp = TmpDir::new("recopy");
        let file = tmp.join("doc.bin");
        fs::write(&file, b"v1").unwrap(); // 2 bytes
        let files = vec![path_str(&file)];

        // Drive the public, guarded `sync_files` over the global CLIP_FILES;
        // reset first (this is the only test that touches the global).
        clear_files();

        sync_files(&files).unwrap();
        {
            let cache = CLIP_FILES.lock();
            let idx = cache.first_file_index;
            assert_eq!(cache.file_list[idx].lock().size, 2);
        }

        // In-place edit grows the file; the re-copy must rebuild. Pre-fix the
        // path-only guard early-returned and left the cached size stale at 2.
        fs::write(&file, b"v2 is bigger").unwrap(); // 12 bytes
        sync_files(&files).unwrap();
        {
            let cache = CLIP_FILES.lock();
            let idx = cache.first_file_index;
            assert_eq!(cache.file_list[idx].lock().size, 12);
        }

        clear_files(); // leave the global clean for other tests
    }

    #[test]
    fn decode_offset_above_2gb_without_sign_extension() {
        // 0x8000_0000 作为 i32 是 i32::MIN (-2147483648)，转换后必须为 2 GiB 而非高位全 1
        let req = decode_file_contents_request(1, 0, 0x2, i32::MIN, 0, 262_144).unwrap();
        match req {
            FileContentsRequest::Range {
                offset, length, ..
            } => {
                assert_eq!(offset, 0x8000_0000u64);
                assert_eq!(length, 262_144u64);
            }
            _ => panic!("expected Range request"),
        }
        assert!(decode_file_contents_request(1, -1, 0x2, 0, 0, 16).is_err());
    }

    #[test]
    fn conn_snapshot_survives_clipboard_overwrite() {
        let _guard = GLOBAL_TEST_LOCK.lock();
        let tmp = TmpDir::new("snap");
        let file1 = tmp.join("first.bin");
        let file2 = tmp.join("second.bin");
        fs::write(&file1, b"hello_first").unwrap();
        fs::write(&file2, b"world_second").unwrap();

        clear_files();
        sync_files(&[path_str(&file1)]).unwrap();
        assert!(!get_file_list_pdu_for_conn(42).is_empty());

        // 模拟粘贴途中本机复制了另一个文件
        sync_files(&[path_str(&file2)]).unwrap();

        // 连接 42 仍应从自己的快照读到 first.bin
        let resp = read_file_contents(42, 7, 0, 0x2, 0, 0, 11);
        let data = resp
            .into_iter()
            .filter_map(|r| r.ok())
            .find_map(|msg| match msg {
                ClipboardFile::FileContentsResponse { requested_data, .. } => Some(requested_data),
                _ => None,
            })
            .unwrap();
        assert_eq!(data, b"hello_first");
        clear_files();
    }

    #[test]
    fn unreadable_next_file_does_not_fail_current_read() {
        let _guard = GLOBAL_TEST_LOCK.lock();
        let tmp = TmpDir::new("next_err");
        let file1 = tmp.join("ok.bin");
        let file2 = tmp.join("vanished.bin");
        fs::write(&file1, b"ok_payload").unwrap();
        fs::write(&file2, b"will_vanish").unwrap();

        clear_files();
        sync_files(&[path_str(&file1), path_str(&file2)]).unwrap();
        assert!(!get_file_list_pdu_for_conn(99).is_empty());

        // 在读取第一个文件前删掉第二个文件，验证预热失败不会误伤第一个文件的读取
        fs::remove_file(&file2).unwrap();
        let resp = read_file_contents(99, 1, 0, 0x2, 0, 0, 10);
        let data = resp
            .into_iter()
            .filter_map(|r| r.ok())
            .find_map(|msg| match msg {
                ClipboardFile::FileContentsResponse { requested_data, .. } => Some(requested_data),
                _ => None,
            })
            .unwrap();
        assert_eq!(data, b"ok_payload");
        clear_files();
    }

    #[test]
    fn conn_snapshot_evicts_oldest_only_and_clears_on_disconnect() {
        let _guard = GLOBAL_TEST_LOCK.lock();
        let tmp = TmpDir::new("evict");
        let file1 = tmp.join("f1.bin");
        let file2 = tmp.join("f2.bin");
        fs::write(&file1, b"first").unwrap();
        fs::write(&file2, b"second").unwrap();

        clear_files();
        sync_files(&[path_str(&file1)]).unwrap();
        for conn_id in 1..=(MAX_CONN_SNAPSHOTS as i32) {
            assert!(!get_file_list_pdu_for_conn(conn_id).is_empty());
        }
        // 新连接到来时仅淘汰最老的 conn 1，不误删活跃连接 MAX_CONN_SNAPSHOTS
        sync_files(&[path_str(&file2)]).unwrap();
        assert!(!get_file_list_pdu_for_conn(999).is_empty());
        {
            let cache = CLIP_FILES.lock();
            assert!(!cache.conn_snapshots.contains_key(&1));
            assert!(cache
                .conn_snapshots
                .contains_key(&(MAX_CONN_SNAPSHOTS as i32)));
            assert!(cache.conn_snapshots.contains_key(&999));
        }

        clear_conn_snapshot(999);
        assert!(!CLIP_FILES.lock().conn_snapshots.contains_key(&999));
        clear_files();
    }
}
