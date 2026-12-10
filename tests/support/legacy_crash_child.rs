//! Child-only controls never modify the parent's environment or production I/O.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rusql::storage::io::{save_atomic_with_io, FileIo, IoBackend, SaveIo, StdSaveIo};

struct KillChild(Child);
impl Drop for KillChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn kill_at_barrier(path: &Path, barrier: &str) {
    let mut child = KillChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "legacy_crash_child_entry",
                "--ignored",
                "--nocapture",
            ])
            .env("RUSQL_FAULT_CHILD_PATH", path)
            .env("RUSQL_FAULT_CHILD_BARRIER", barrier)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in io::BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if line.contains("RUSQL_SAVE_BARRIER ") {
                let _ = sender.send(line);
                break;
            }
        }
    });
    // A missing barrier cannot leave CI hanging or a child running indefinitely.
    let ready = receiver.recv_timeout(Duration::from_secs(15));
    if ready.is_err() {
        let _ = child.0.kill();
        let _ = child.0.wait();
    }
    let line = ready.expect("child did not reach named save barrier");
    assert!(line.contains(&format!("RUSQL_SAVE_BARRIER {barrier}")));
    child.0.kill().unwrap();
    let status = child.0.wait().unwrap();
    reader.join().unwrap();
    std::fs::write(path.with_extension("crash-report"), format!(
        "seed=0\nbarrier={barrier}\nchild_status={status}\nprocess-kill only; no power-cut simulation\n"
    )).unwrap();
    assert!(!status.success(), "child was expected to be terminated");
}

fn barrier(selected: &str, current: &str) {
    if selected == current {
        println!("RUSQL_SAVE_BARRIER {current}");
        io::stdout().flush().unwrap();
        // The parent retains the pipe until it kills us. Unexpected EOF is an
        // error, so a forgotten parent never lets the save continue silently.
        io::stdin().read_exact(&mut [0]).unwrap();
        panic!("save barrier unexpectedly resumed");
    }
}

struct CrashFile {
    inner: FileIo,
    selected: String,
}
impl IoBackend for CrashFile {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buffer)
    }
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        barrier(&self.selected, "before_write");
        let result = self.inner.write_at(offset, buffer);
        barrier(&self.selected, "after_write");
        result
    }
    fn sync_all(&mut self) -> io::Result<()> {
        barrier(&self.selected, "before_sync");
        let result = self.inner.sync_all();
        barrier(&self.selected, "after_sync");
        result
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.inner.len()
    }
}

struct CrashSaveIo(String);
impl SaveIo for CrashSaveIo {
    type Handle = CrashFile;
    fn create_new(&mut self, path: &Path) -> io::Result<Self::Handle> {
        StdSaveIo.create_new(path).map(|inner| CrashFile {
            inner,
            selected: self.0.clone(),
        })
    }
    fn preserve_permissions(&mut self, path: &Path, file: &mut Self::Handle) -> io::Result<()> {
        StdSaveIo.preserve_permissions(path, &mut file.inner)
    }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        barrier(&self.0, "before_rename");
        let result = StdSaveIo.rename(from, to);
        barrier(&self.0, "after_rename");
        result
    }
    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        StdSaveIo.remove_file(path)
    }
    fn sync_directory(&mut self, path: &Path) -> io::Result<()> {
        StdSaveIo.sync_directory(path)
    }
}

pub fn child_entry(data: &[u8]) {
    let Some(path) = std::env::var_os("RUSQL_FAULT_CHILD_PATH") else {
        return;
    };
    let selected = std::env::var("RUSQL_FAULT_CHILD_BARRIER").unwrap();
    save_atomic_with_io(Path::new(&path), data, &mut CrashSaveIo(selected)).unwrap();
    panic!("child completed without reaching requested barrier");
}
