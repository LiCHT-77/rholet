use rholet_protocol::{Exec, ExecStatus};
use std::{
    fs::{self, File},
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::watch;

pub struct ExecProcess {
    pub info: Mutex<Exec>,
    pub log: Mutex<Option<File>>,
    pub output_bytes: AtomicU64,
    pub version: watch::Sender<u64>,
    pub stop_requested: AtomicBool,
    pub active_pumps: AtomicUsize,
    pub group: i32,
}

impl ExecProcess {
    pub fn new(info: Exec, log: File) -> Self {
        Self {
            info: Mutex::new(info),
            log: Mutex::new(Some(log)),
            output_bytes: AtomicU64::new(0),
            version: watch::channel(0).0,
            stop_requested: AtomicBool::new(false),
            active_pumps: AtomicUsize::new(2),
            group: 0,
        }
    }

    pub fn recovered(info: Exec) -> Self {
        let output_bytes = fs::metadata(&info.log_path).map_or(0, |meta| meta.len());
        let group = info.pid as i32;
        Self {
            info: Mutex::new(info),
            log: Mutex::new(None),
            output_bytes: AtomicU64::new(output_bytes),
            version: watch::channel(0).0,
            stop_requested: AtomicBool::new(false),
            active_pumps: AtomicUsize::new(0),
            group,
        }
    }

    pub fn info(&self) -> Exec {
        self.info.lock().unwrap().clone()
    }

    pub fn running(&self) -> bool {
        self.info.lock().unwrap().status == ExecStatus::Running
    }

    pub fn output_len(&self) -> u64 {
        self.output_bytes.load(Ordering::Relaxed)
    }

    pub fn bump(&self) {
        self.version.send_modify(|version| *version += 1);
    }

    pub fn note_log_error(&self, error: io::Error) {
        let mut info = self.info.lock().unwrap();
        if info.log_error.is_none() {
            info.log_error = Some(format!("the output log could not be written: {error}"));
        }
    }
}
