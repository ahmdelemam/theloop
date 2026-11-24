use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, MutexGuard};

use tauri::async_runtime::JoinHandle;

use crate::store::LocalStore;

pub struct Review {
    pub folder: PathBuf,
    pub dir: PathBuf,
}

pub struct AppState {
    pub http: reqwest::Client,
    pub local: Mutex<LocalStore>,
    pub folder: Mutex<Option<PathBuf>>,
    pub review: Mutex<Option<Review>>,
    pub watch: Mutex<Option<JoinHandle<()>>>,
    pub watch_gen: AtomicU64,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}
