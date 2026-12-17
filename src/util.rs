use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use windows::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

/// `%LOCALAPPDATA%\deskboard`, created on first use.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("deskboard");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn log(msg: impl AsRef<str>) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir().join("deskboard.log"))
    {
        let _ = writeln!(f, "{secs} {}", msg.as_ref());
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    // SAFETY: the buffer is valid for its whole length.
    let status = unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert!(status.is_ok(), "BCryptGenRandom failed: {status:?}");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Token from `DESKBOARD_TOKEN`, else from `token.txt` in the data dir, else a new one saved there.
pub fn load_token() -> String {
    if let Ok(t) = std::env::var("DESKBOARD_TOKEN") {
        if !t.trim().is_empty() {
            return t.trim().to_string();
        }
    }
    let path = data_dir().join("token.txt");
    if let Ok(t) = fs::read_to_string(&path) {
        if !t.trim().is_empty() {
            return t.trim().to_string();
        }
    }
    let t = random_hex(24);
    let _ = fs::write(&path, &t);
    t
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
