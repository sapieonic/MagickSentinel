//! A size-capped log file.
//!
//! Both processes run with no console, so without a file their logs go nowhere. Two
//! files at most, `name` and `name.1`, so a machine left on for a year cannot fill its
//! disk with them.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct RollingFile {
    path: PathBuf,
    max_bytes: u64,
    written: u64,
    /// Rotation waits for this, so no line is split across the two files.
    at_line_start: bool,
    file: File,
}

impl RollingFile {
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata()?.len();
        Ok(RollingFile { path: path.to_path_buf(), max_bytes, written, at_line_start: true, file })
    }

    fn rotate(&mut self) -> io::Result<()> {
        let mut old = self.path.clone().into_os_string();
        old.push(".1");
        // Windows will not rename over an existing file or a file that is open, so the
        // handle is swapped for a throwaway one first.
        let _ = std::fs::remove_file(&old);
        self.file = tempfile_handle(&self.path)?;
        std::fs::rename(&self.path, &old)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.written = 0;
        let mut scratch = self.path.clone().into_os_string();
        scratch.push(".tmp");
        let _ = std::fs::remove_file(scratch);
        Ok(())
    }
}

fn tempfile_handle(path: &Path) -> io::Result<File> {
    let mut scratch = path.to_path_buf().into_os_string();
    scratch.push(".tmp");
    File::create(scratch)
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.at_line_start && self.written >= self.max_bytes {
            self.rotate()?;
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        if n > 0 {
            self.at_line_start = buf[n - 1] == b'\n';
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_never_holds_more_than_two_files_of_the_cap() {
        let dir = std::env::temp_dir().join(format!("sentinel-log-{}", uuid::Uuid::new_v4()));
        let path = dir.join("agent.log");
        let mut f = RollingFile::open(&path, 1_000).unwrap();
        for i in 0..200 {
            writeln!(f, "line {i:04} {}", "x".repeat(40)).unwrap();
        }
        drop(f);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name().into_string().unwrap(), e.metadata().unwrap().len()))
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().all(|(_, len)| *len <= 1_100), "{names:?}");
        let newest = std::fs::read_to_string(&path).unwrap();
        assert!(newest.contains("line 0199"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
