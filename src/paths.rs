use std::path::PathBuf;

pub fn runtime_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(xdg).join("phalanx");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".cache/phalanx")
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("sock")
}

pub fn daemon_log_path() -> PathBuf {
    runtime_dir().join("daemon.log")
}
