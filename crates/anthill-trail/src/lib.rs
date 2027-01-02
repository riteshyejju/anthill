pub mod mcp;

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anthill_core::{AnthillError, Cursor, Message, NewMessage, Result};
use tempfile::NamedTempFile;

pub const TRAIL_FILE_NAME: &str = "trail.jsonl";
pub const LOCK_FILE_NAME: &str = "trail.lock";
pub const CURSORS_DIR_NAME: &str = "cursors";
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";

/// Handle to a single swarm run's append-only `trail.jsonl` broker directory.
#[derive(Debug, Clone)]
pub struct TrailStore {
    root: PathBuf,
}

/// Summary returned by [`TrailStore::verify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyReport {
    pub message_count: u64,
    pub byte_len: u64,
    pub last_seq: u64,
}

impl TrailStore {
    /// Open or initialize a run directory containing `trail.jsonl`, `trail.lock`,
    /// `cursors/`, and `artifacts/`.
    pub fn open_or_init(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join(CURSORS_DIR_NAME))?;
        fs::create_dir_all(root.join(ARTIFACTS_DIR_NAME))?;

        let store = Self { root };

        OpenOptions::new()
            .create(true)
            .append(true)
            .open(store.trail_path())?;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(store.lock_path())?;

        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn trail_path(&self) -> PathBuf {
        self.root.join(TRAIL_FILE_NAME)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join(LOCK_FILE_NAME)
    }

    pub fn cursors_dir(&self) -> PathBuf {
        self.root.join(CURSORS_DIR_NAME)
    }

    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join(ARTIFACTS_DIR_NAME)
    }

    fn cursor_path(&self, actor: &str) -> PathBuf {
        let safe_name: String = actor
            .chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => c,
                _ => '_',
            })
            .collect();
        self.cursors_dir().join(format!("{safe_name}.cur"))
    }

    /// Append a message under an exclusive advisory file lock with monotonic `seq`.
    pub fn append(&self, new_msg: NewMessage) -> Result<Message> {
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())?;

        // OS-level exclusive advisory lock (released automatically on drop).
        lock_file.lock()?;

        let next_seq = self.read_last_seq_locked()? + 1;
        let msg = new_msg.into_envelope(next_seq);

        let mut line = serde_json::to_vec(&msg)?;
        line.push(b'\n');

        let mut trail = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.trail_path())?;
        trail.write_all(&line)?;
        trail.flush()?;

        Ok(msg)
    }

    /// Read complete newline-terminated messages starting from `cursor.byte_offset`.
    ///
    /// Readers never acquire the write lock. If a writer is mid-append and the final
    /// line lacks a trailing `\n`, this stops *before* that torn line and returns a
    /// cursor pointing to its start so the next read picks it up cleanly.
    pub fn read_since(
        &self,
        cursor: Cursor,
        limit: Option<usize>,
    ) -> Result<(Vec<Message>, Cursor)> {
        let mut file = File::open(self.trail_path())?;
        let file_len = file.metadata()?.len();
        if cursor.byte_offset >= file_len {
            return Ok((Vec::new(), cursor));
        }

        file.seek(SeekFrom::Start(cursor.byte_offset))?;
        let mut reader = BufReader::new(file);

        let mut messages = Vec::new();
        let mut offset = cursor.byte_offset;
        let mut last_seq = cursor.last_seq;
        let mut buf = Vec::new();

        loop {
            if let Some(max) = limit
                && messages.len() >= max
            {
                break;
            }

            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }

            // Torn trailing line — stop before it and preserve the safe cursor.
            if !buf.ends_with(b"\n") {
                break;
            }

            let trimmed = trim_line_end(&buf);
            if !trimmed.is_empty() {
                let msg: Message = serde_json::from_slice(trimmed)?;
                last_seq = msg.seq;
                messages.push(msg);
            }

            offset += read as u64;
        }

        Ok((
            messages,
            Cursor {
                byte_offset: offset,
                last_seq,
            },
        ))
    }

    /// Load an actor's saved cursor, defaulting to byte offset `0`.
    pub fn load_cursor(&self, actor: &str) -> Result<Cursor> {
        let path = self.cursor_path(actor);
        if !path.exists() {
            return Ok(Cursor::default());
        }
        let raw = fs::read_to_string(path)?;
        let cursor = serde_json::from_str(&raw)?;
        Ok(cursor)
    }

    /// Persist an actor's cursor atomically (write temp file in same directory + rename).
    pub fn save_cursor(&self, actor: &str, cursor: Cursor) -> Result<()> {
        let target = self.cursor_path(actor);
        let mut tmp = NamedTempFile::new_in(self.cursors_dir())?;
        let data = serde_json::to_vec(&cursor)?;
        tmp.write_all(&data)?;
        tmp.as_file().sync_all()?;
        tmp.persist(target).map_err(|e| e.error)?;
        Ok(())
    }

    /// Validate JSON syntax and strictly monotonic sequence numbering across `trail.jsonl`.
    pub fn verify(&self) -> Result<VerifyReport> {
        let file = File::open(self.trail_path())?;
        let byte_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);

        let mut buf = Vec::new();
        let mut line_num = 0usize;
        let mut expected_seq = 1u64;
        let mut count = 0u64;
        let mut last_seq = 0u64;

        loop {
            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            line_num += 1;

            if !buf.ends_with(b"\n") {
                return Err(AnthillError::TrailIntegrity {
                    line: line_num,
                    reason: "incomplete trailing line (missing newline)".into(),
                });
            }

            let trimmed = trim_line_end(&buf);
            if trimmed.is_empty() {
                continue;
            }

            let msg: Message =
                serde_json::from_slice(trimmed).map_err(|e| AnthillError::TrailIntegrity {
                    line: line_num,
                    reason: format!("invalid JSON envelope: {e}"),
                })?;

            if msg.seq != expected_seq {
                return Err(AnthillError::TrailIntegrity {
                    line: line_num,
                    reason: format!("expected seq {expected_seq}, found {}", msg.seq),
                });
            }

            last_seq = msg.seq;
            expected_seq += 1;
            count += 1;
        }

        Ok(VerifyReport {
            message_count: count,
            byte_len,
            last_seq,
        })
    }

    /// Read the sequence number of the last complete line while the writer lock is held.
    fn read_last_seq_locked(&self) -> Result<u64> {
        let mut file = File::open(self.trail_path())?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(0);
        }

        // Scan backwards in chunks to avoid reading the entire log on every append.
        let mut end = len;
        let chunk_size: u64 = 4096;
        let mut tail = Vec::new();

        while end > 0 {
            let start = end.saturating_sub(chunk_size);
            let to_read = (end - start) as usize;
            let mut chunk = vec![0u8; to_read];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut chunk)?;

            chunk.extend_from_slice(&tail);
            tail = chunk;

            // Find the last non-empty complete line within the accumulated suffix.
            let stripped = trim_line_end(&tail);
            if let Some(pos) = stripped.iter().rposition(|&b| b == b'\n') {
                let last_line = &stripped[pos + 1..];
                if !last_line.is_empty() {
                    let msg: Message = serde_json::from_slice(last_line)?;
                    return Ok(msg.seq);
                }
            } else if start == 0 {
                if stripped.is_empty() {
                    return Ok(0);
                }
                let msg: Message = serde_json::from_slice(stripped)?;
                return Ok(msg.seq);
            }

            end = start;
        }

        Ok(0)
    }
}

fn trim_line_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use anthill_core::MessageKind;
    use serde_json::json;
    use std::thread;

    fn sample(from: &str, seq_hint: usize) -> NewMessage {
        NewMessage {
            from: from.into(),
            to: "chamber:builder".into(),
            task_id: Some(format!("T-{seq_hint:03}")),
            reply_to: None,
            kind: MessageKind::TaskProgress,
            payload: json!({ "step": seq_hint }),
        }
    }

    #[test]
    fn append_read_and_cursor_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();

        let m1 = store.append(sample("queen", 1)).unwrap();
        let m2 = store.append(sample("chamber:scout", 2)).unwrap();
        assert_eq!(m1.seq, 1);
        assert_eq!(m2.seq, 2);

        let cur0 = store.load_cursor("chamber:builder").unwrap();
        assert_eq!(cur0, Cursor::default());

        let (batch1, cur1) = store.read_since(cur0, Some(1)).unwrap();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].seq, 1);
        store.save_cursor("chamber:builder", cur1).unwrap();

        let loaded = store.load_cursor("chamber:builder").unwrap();
        assert_eq!(loaded, cur1);

        let (batch2, cur2) = store.read_since(loaded, None).unwrap();
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].seq, 2);
        assert_eq!(cur2.last_seq, 2);

        let report = store.verify().unwrap();
        assert_eq!(report.message_count, 2);
        assert_eq!(report.last_seq, 2);
    }

    #[test]
    fn torn_trailing_line_parks_cursor_safely() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();

        store.append(sample("queen", 1)).unwrap();
        let (msgs, cur1) = store.read_since(Cursor::default(), None).unwrap();
        assert_eq!(msgs.len(), 1);

        // Simulate a writer that has flushed only half of the next JSON line.
        let mut raw = OpenOptions::new()
            .append(true)
            .open(store.trail_path())
            .unwrap();
        let partial = r#"{"seq":2,"id":"partial"#;
        raw.write_all(partial.as_bytes()).unwrap();
        raw.flush().unwrap();

        let (none, cur_parked) = store.read_since(cur1, None).unwrap();
        assert!(none.is_empty());
        assert_eq!(cur_parked, cur1);
    }

    #[test]
    fn concurrent_writers_produce_strict_monotonic_trail() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();

        let threads = 8;
        let per_thread = 25;
        let mut handles = Vec::new();

        for t in 0..threads {
            let s = store.clone();
            handles.push(thread::spawn(move || {
                for i in 0..per_thread {
                    s.append(sample(&format!("chamber:worker-{t}"), i)).unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let report = store.verify().unwrap();
        let expected = (threads * per_thread) as u64;
        assert_eq!(report.message_count, expected);
        assert_eq!(report.last_seq, expected);
    }
}
