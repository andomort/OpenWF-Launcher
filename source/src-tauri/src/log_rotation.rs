//! Small, bounded UTF-8 log files used by acquisition and runtime tools.
//!
//! Rotation happens before a write would exceed the per-file limit. The active
//! file keeps its name and up to three older generations are retained as
//! `<name>.1` (newest) through `<name>.3` (oldest). No log operation walks or
//! scans unrelated folders.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_ROTATED_LOGS: usize = 3;

#[derive(Debug)]
pub struct RotatingLog {
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    max_bytes: u64,
    max_rotated: usize,
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn rotated_path(path: &Path, generation: usize) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("openwf.log");
    path.with_file_name(format!("{name}.{generation}"))
}

fn shift_history(path: &Path, max_rotated: usize) -> io::Result<()> {
    if max_rotated == 0 {
        return remove_if_present(path);
    }
    remove_if_present(&rotated_path(path, max_rotated))?;
    for generation in (1..max_rotated).rev() {
        let from = rotated_path(path, generation);
        if from.exists() {
            fs::rename(&from, rotated_path(path, generation + 1))?;
        }
    }
    if path.exists() {
        fs::rename(path, rotated_path(path, 1))?;
    }
    Ok(())
}

impl RotatingLog {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::with_limits(path, MAX_LOG_BYTES, MAX_ROTATED_LOGS)
    }

    /// Rotate any existing current file once, then open an empty active file.
    /// Used when a new visible console viewer should begin at this launch.
    pub fn open_fresh(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::metadata(path)
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
        {
            shift_history(path, MAX_ROTATED_LOGS)?;
        }
        Self::with_limits(path, MAX_LOG_BYTES, MAX_ROTATED_LOGS)
    }

    pub fn with_limits(path: &Path, max_bytes: u64, max_rotated: usize) -> io::Result<Self> {
        let max_bytes = max_bytes.max(1);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::metadata(path)
            .map(|meta| meta.len() > max_bytes)
            .unwrap_or(false)
        {
            shift_history(path, max_rotated)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            bytes,
            max_bytes,
            max_rotated,
        })
    }

    fn open_active(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        if let Ok(metadata) = file.metadata() {
            self.bytes = metadata.len();
        }
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.take();
        match shift_history(&self.path, self.max_rotated) {
            Ok(()) => {
                self.bytes = 0;
                self.open_active()
            }
            Err(error) => {
                // A sharing violation can leave the current file in place.
                // Reopen it so subsequent writes still have an active handle
                // and the original rotation error is reported to the caller.
                if let Err(reopen_error) = self.open_active() {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "rotate log failed: {error}; reopening active log also failed: {reopen_error}"
                        ),
                    ));
                }
                Err(error)
            }
        }
    }

    /// Append bytes, rotating before a chunk would cross the configured cap.
    /// A single oversized chunk is split so no resulting file exceeds the cap.
    pub fn write_bytes(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.bytes >= self.max_bytes {
                self.rotate()?;
            }
            if self.file.is_none() {
                self.open_active()?;
            }
            let room = (self.max_bytes - self.bytes) as usize;
            let count = room.min(bytes.len());
            let file = self
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("rotating log file handle is unavailable"))?;
            file.write_all(&bytes[..count])?;
            self.bytes += count as u64;
            bytes = &bytes[count..];
        }
        Ok(())
    }

    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        let clean = line.replace(['\r', '\n'], " ");
        let mut bytes = Vec::with_capacity(clean.len() + 1);
        bytes.extend_from_slice(clean.as_bytes());
        bytes.push(b'\n');
        self.write_bytes(&bytes)?;
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }
}

/// Continuously move a child process's stdout/stderr into one rotating log.
pub async fn pump_reader_to_log<R>(reader: R, log: Arc<Mutex<RotatingLog>>) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    pump_reader_to_logs(reader, vec![log]).await
}

/// Continuously move a child process's stdout/stderr into one or more
/// independent rotating logs. Every reader byte is retained and all logs keep
/// receiving data even if one sink reports an error.
pub async fn pump_reader_to_logs<R>(
    mut reader: R,
    logs: Vec<Arc<Mutex<RotatingLog>>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = vec![0_u8; 16 * 1024];
    let mut first_error = None;
    loop {
        let count = match reader.read(&mut buffer).await {
            Ok(count) => count,
            Err(error) => {
                return Err(first_error.unwrap_or(error));
            }
        };
        if count == 0 {
            return match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        for log in &logs {
            let write_result = match log.lock() {
                Ok(mut guard) => guard.write_bytes(&buffer[..count]),
                Err(_) => Err(io::Error::other("log rotation lock was poisoned")),
            };
            if let Err(error) = write_result
                && first_error.is_none()
            {
                first_error = Some(error);
                // Never stop reading the child's pipe early: the child must be
                // able to finish writing stderr (including ENOSPC diagnostics).
            }
        }
    }
}

/// Shared by the plain, non-async helper paths.
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    static APPEND_LOCK: Mutex<()> = Mutex::new(());
    let _guard = APPEND_LOCK
        .lock()
        .map_err(|_| io::Error::other("log append lock was poisoned"))?;
    let mut log = RotatingLog::open(path)?;
    log.write_line(line)
}

pub async fn wait_for_pump(task: tokio::task::JoinHandle<io::Result<()>>) {
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[cfg(test)]
mod tests {
    use super::{RotatingLog, pump_reader_to_log, pump_reader_to_logs};
    use std::fs;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn rotation_caps_each_file_and_keeps_only_three_history_generations() {
        let root = tempdir().unwrap();
        let path = root.path().join("Launcher/runtime").join("sample.log");
        let mut log = RotatingLog::with_limits(&path, 64, 3).unwrap();
        for index in 0..80 {
            log.write_line(&format!("line-{index:03} abcdefghijklmnopqrstuvwxyz"))
                .unwrap();
        }
        let current = fs::metadata(&path).unwrap().len();
        assert!(current <= 64, "current log was {current} bytes");
        for generation in 1..=3 {
            let rotated = path.with_file_name(format!("sample.log.{generation}"));
            let length = fs::metadata(&rotated).unwrap().len();
            assert!(length <= 64, "{rotated:?} was {length} bytes");
        }
        assert!(!path.with_file_name("sample.log.4").exists());
        let newest = fs::read_to_string(path.with_file_name("sample.log.1")).unwrap();
        assert!(newest.contains("line-077"));
        assert!(!newest.contains("line-000"));
        let oldest = fs::read_to_string(path.with_file_name("sample.log.3")).unwrap();
        assert!(oldest.contains("line-073"));
        assert!(!oldest.contains("line-000"));
        assert!(fs::read_to_string(&path).unwrap().contains("line-079"));
    }

    #[test]
    fn a_single_oversized_write_is_split_without_exceeding_the_cap() {
        let root = tempdir().unwrap();
        let path = root.path().join("large.log");
        let mut log = RotatingLog::with_limits(&path, 32, 2).unwrap();
        log.write_bytes(&[b'x'; 100]).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4);
        assert_eq!(
            fs::metadata(path.with_file_name("large.log.1"))
                .unwrap()
                .len(),
            32
        );
        assert_eq!(
            fs::metadata(path.with_file_name("large.log.2"))
                .unwrap()
                .len(),
            32
        );
        assert!(!path.with_file_name("large.log.3").exists());
    }

    #[test]
    fn failed_rotation_reopens_active_file_and_retry_recovers() {
        let root = tempdir().unwrap();
        let path = root.path().join("sample.log");
        let mut log = RotatingLog::with_limits(&path, 16, 1).unwrap();
        log.write_bytes(b"0123456789abcdef").unwrap();
        let blocked_generation = path.with_file_name("sample.log.1");
        fs::create_dir(&blocked_generation).unwrap();

        assert!(log.write_bytes(b"x").is_err());
        assert!(
            log.file.is_some(),
            "failed history shift must reopen the active file"
        );
        assert_eq!(log.len(), 16);

        fs::remove_dir(&blocked_generation).unwrap();
        log.write_bytes(b"x").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "x");
        assert_eq!(
            fs::read_to_string(&blocked_generation).unwrap(),
            "0123456789abcdef"
        );
    }

    #[tokio::test]
    async fn pump_drains_child_pipe_to_eof_after_log_write_failure() {
        let root = tempdir().unwrap();
        let path = root.path().join("sample.log");
        let mut initial = RotatingLog::with_limits(&path, 4, 1).unwrap();
        initial.write_bytes(b"full").unwrap();
        drop(initial);
        fs::create_dir(path.with_file_name("sample.log.1")).unwrap();
        let log = Arc::new(Mutex::new(RotatingLog::with_limits(&path, 4, 1).unwrap()));
        let (mut writer, reader) = tokio::io::duplex(8);
        let pump = tokio::spawn(pump_reader_to_log(reader, log));
        let writer_task = tokio::spawn(async move {
            writer.write_all(&[b'x'; 128]).await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let pump_result = tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .expect("pump must keep draining instead of stalling on a write error")
            .unwrap();
        assert!(pump_result.is_err());
        tokio::time::timeout(Duration::from_secs(2), writer_task)
            .await
            .expect("writer must reach EOF without EPIPE")
            .unwrap();
    }

    #[tokio::test]
    async fn pump_fans_out_every_write_to_all_logs() {
        let root = tempdir().unwrap();
        let combined_path = root.path().join("server.log");
        let stdout_path = root.path().join("sns-service.stdout.log");
        let logs = vec![
            Arc::new(Mutex::new(RotatingLog::open(&combined_path).unwrap())),
            Arc::new(Mutex::new(RotatingLog::open(&stdout_path).unwrap())),
        ];
        let (mut writer, reader) = tokio::io::duplex(64);
        let pump = tokio::spawn(pump_reader_to_logs(reader, logs));
        writer.write_all(b"server stdout line\n").await.unwrap();
        writer.shutdown().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .expect("pump must finish")
            .expect("pump task");
        result.expect("writes succeed");
        assert_eq!(
            fs::read_to_string(&combined_path).unwrap(),
            "server stdout line\n"
        );
        assert_eq!(
            fs::read_to_string(&stdout_path).unwrap(),
            "server stdout line\n"
        );
    }
}
