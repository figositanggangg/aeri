use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const POLL: Duration = Duration::from_millis(1500);
pub const WAIT: Duration = Duration::from_secs(600);

pub enum Launch {
    Opened,
    Missing,
    Failed(String),
}

fn profile_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        roots.push(dir.join("mozilla/firefox"));
    }
    for key in ["HOME", "USERPROFILE"] {
        let Some(home) = std::env::var_os(key).map(PathBuf::from) else { continue };
        roots.push(home.join(".config/mozilla/firefox"));
        roots.push(home.join(".mozilla/firefox"));
        roots.push(home.join("snap/firefox/common/.mozilla/firefox"));
        roots.push(home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"));
        roots.push(home.join("Library/Application Support/Firefox/Profiles"));
    }
    roots.sort();
    roots.dedup();
    roots
}

fn profile_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in profile_roots() {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.join("cookies.sqlite").is_file() {
                dirs.push(path);
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn snapshot(db: &Path) -> Option<PathBuf> {
    let tmp = std::env::temp_dir().join(format!("ytm-rs-firefox-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).ok()?;
    let copy = tmp.join("cookies.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", db.display()));
        let to = tmp.join(format!("cookies.sqlite{suffix}"));
        match std::fs::copy(&from, &to) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&to);
            }
            Err(_) => return None,
        }
    }
    Some(copy)
}

fn read_header(db: &Path) -> Option<(i64, String)> {
    let copy = snapshot(db)?;
    let result = query_header(&copy);
    if let Some(dir) = copy.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

fn query_header(db: &Path) -> Option<(i64, String)> {
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let mut stmt = conn
        .prepare(
            "SELECT name, value, lastAccessed FROM moz_cookies \
             WHERE host IN ('youtube.com', '.youtube.com', 'music.youtube.com', '.music.youtube.com') \
             AND path = '/' AND (expiry = 0 OR expiry > ?1) \
             ORDER BY lastAccessed DESC",
        )
        .ok()?;
    let rows = stmt
        .query_map([now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        })
        .ok()?;
    let mut jar: BTreeMap<String, String> = BTreeMap::new();
    let mut sapisid_seen = None;
    for (name, value, seen) in rows.flatten() {
        if value.is_empty() || jar.contains_key(&name) {
            continue;
        }
        if name == "SAPISID" {
            sapisid_seen = Some(seen);
        }
        jar.insert(name, value);
    }
    sapisid_seen?;
    let header = jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
    Some((sapisid_seen.unwrap_or(0), header))
}

pub fn cookie_header() -> Option<String> {
    profile_dirs()
        .into_iter()
        .filter_map(|dir| read_header(&dir.join("cookies.sqlite")))
        .max_by_key(|(seen, _)| *seen)
        .map(|(_, header)| header)
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(program)).find(|candidate| candidate.is_file())
}

pub fn launch(url: &str) -> Launch {
    let original = crate::open::Original::from_env(|k| std::env::var_os(k));
    let mut attempts: Vec<Command> = Vec::new();
    if let Some(bin) = which("firefox") {
        let mut cmd = Command::new(bin);
        cmd.arg(url);
        attempts.push(cmd);
    }
    if let Some(bin) = which("flatpak") {
        let mut cmd = Command::new(bin);
        cmd.args(["run", "org.mozilla.firefox", url]);
        attempts.push(cmd);
    }
    if attempts.is_empty() {
        return Launch::Missing;
    }
    let mut last_error = String::new();
    for mut cmd in attempts {
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        crate::open::restore_session(&mut cmd, original.as_ref());
        match cmd.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Launch::Opened;
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    Launch::Failed(format!("could not start Firefox: {last_error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_header_prefers_the_newest_sapisid_and_skips_expired_rows() {
        let dir = std::env::temp_dir().join(format!("ytm-rs-firefox-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("c.sqlite");
        let _ = std::fs::remove_file(&db);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE moz_cookies (name TEXT, value TEXT, host TEXT, path TEXT, expiry INTEGER, lastAccessed INTEGER)",
            [],
        )
        .unwrap();
        let future = 9_999_999_999_999_i64;
        let past = 1_i64;
        for (name, value, host, path, expiry, seen) in [
            ("SAPISID", "old", ".youtube.com", "/", future, 10),
            ("SAPISID", "new", ".youtube.com", "/", future, 20),
            ("SID", "gone", ".youtube.com", "/", past, 30),
            ("PREF", "root", ".youtube.com", "/", future, 40),
            ("OTHER", "elsewhere", "example.com", "/", future, 50),
        ] {
            conn.execute(
                "INSERT INTO moz_cookies VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![name, value, host, path, expiry, seen],
            )
            .unwrap();
        }
        drop(conn);
        let (seen, header) = read_header(&db).unwrap();
        assert_eq!(seen, 20);
        assert!(header.contains("SAPISID=new"));
        assert!(!header.contains("SAPISID=old"));
        assert!(!header.contains("gone"));
        assert!(header.contains("PREF=root"));
        assert!(!header.contains("elsewhere"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
