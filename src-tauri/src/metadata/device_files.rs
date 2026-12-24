//! Music put on a phone by hand: over the cable (Finder, Apple Devices) or
//! in the Files app. iOS only lets those write to the app's Documents folder,
//! so that folder is scanned like a desktop library folder, and playlist
//! files (.m3u8/.m3u) found in it become playlists.

use crate::db::{models::Playlist, queries, DbPool};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

/// The app's own Documents folder on a phone; `None` on a computer, where
/// people choose their music folders themselves.
pub fn device_music_dir() -> Option<PathBuf> {
    if !cfg!(any(target_os = "ios", target_os = "android")) {
        return None;
    }
    directories::UserDirs::new()?
        .document_dir()
        .map(Path::to_path_buf)
}

/// iOS can move the app to a new container folder
/// (`.../Data/Application/<UUID>/`) on an update or reinstall. Every stored
/// file and cover path is re-rooted under the current home folder.
pub fn rebase_stored_paths(db: &DbPool, home: &str) -> Result<usize, rusqlite::Error> {
    const MARKER: &str = "/Data/Application/";
    const UUID_LEN: usize = 36;
    let home = home.trim_end_matches('/');
    if !home.contains(MARKER) {
        return Ok(0);
    }
    let conn = db.lock();
    let mut moved = 0;
    for (table, column) in [
        ("track_sources", "file_path"),
        ("downloads", "file_path"),
        ("recordings", "cover_art_path"),
        ("albums", "cover_art_path"),
        ("playlists", "cover_art_path"),
    ] {
        moved += conn.execute(
            &format!(
                "UPDATE OR IGNORE {table}
                 SET {column} = ?1 || substr({column}, instr({column}, ?2) + ?3)
                 WHERE instr({column}, ?2) > 0
                   AND substr({column}, 1, length(?1) + 1) <> ?1 || '/'"
            ),
            rusqlite::params![home, MARKER, (MARKER.len() + UUID_LEN) as i64],
        )?;
    }
    Ok(moved)
}

/// Turns every playlist file under `dir` into a playlist. A new playlist
/// keeps the file's order; one that already exists only gains the songs it
/// is missing. Imported entries are taken out of the file, so songs removed
/// from the playlist later stay removed, while entries whose song has not
/// been copied yet are retried on the next scan.
pub fn import_playlist_files(db: &DbPool, dir: &Path) -> u32 {
    let files: Vec<PathBuf> = WalkDir::new(dir)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("m3u"))
        })
        .collect();
    if files.is_empty() {
        return 0;
    }
    let songs = match recordings_by_path(db) {
        Ok(songs) => songs,
        Err(error) => {
            log::warn!("playlist import: {error}");
            return 0;
        }
    };
    let mut imported = 0;
    for file in files {
        match import_playlist_file(db, &file, &songs) {
            Ok(0) => {}
            Ok(added) => {
                imported += 1;
                log::info!("playlist import: {added} songs from {}", file.display());
            }
            Err(error) => log::warn!("playlist import: {}: {error}", file.display()),
        }
    }
    imported
}

fn recordings_by_path(db: &DbPool) -> Result<HashMap<String, String>, rusqlite::Error> {
    let conn = db.lock();
    let mut stmt = conn.prepare(
        "SELECT file_path, recording_id FROM track_sources
         WHERE file_path IS NOT NULL AND is_available = 1",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((path_key(&row.get::<_, String>(0)?), row.get(1)?))
    })?;
    rows.collect()
}

/// One spelling per file, whatever slashes or letter case the list used.
fn path_key(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

fn entry_path(base: &Path, entry: &str) -> String {
    let mut resolved = PathBuf::new();
    for part in base.join(entry.replace('\\', "/")).components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    path_key(&resolved.to_string_lossy())
}

fn import_playlist_file(
    db: &DbPool,
    file: &Path,
    songs: &HashMap<String, String>,
) -> Result<usize, String> {
    let bytes = fs::read(file).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    let base = file.parent().unwrap_or(Path::new(""));
    let mut name = None;
    let mut found = Vec::new();
    let mut waiting = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if let Some(title) = line.strip_prefix("#PLAYLIST:") {
            name = Some(title.trim().to_string()).filter(|t| !t.is_empty());
        } else if line.is_empty() || line.starts_with('#') {
        } else if let Some(id) = songs.get(&entry_path(base, line)) {
            found.push(id.clone());
        } else {
            waiting.push(line);
        }
    }
    if found.is_empty() {
        return Ok(0);
    }
    let name = name
        .or_else(|| Some(file.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Playlist".to_string());

    let existing = queries::get_playlists(db)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| !p.is_smart && p.name == name);
    let mut added = 0;
    {
        let mut conn = db.lock();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        added += add_songs(&tx, existing.as_ref(), &name, &found).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }

    if waiting.is_empty() {
        fs::remove_file(file).map_err(|e| e.to_string())?;
    } else {
        let rest = format!("#EXTM3U\n#PLAYLIST:{name}\n{}\n", waiting.join("\n"));
        fs::write(file, rest).map_err(|e| e.to_string())?;
    }
    Ok(added)
}

fn add_songs(
    conn: &rusqlite::Connection,
    existing: Option<&Playlist>,
    name: &str,
    recording_ids: &[String],
) -> Result<usize, rusqlite::Error> {
    use rusqlite::params;
    let now = queries::now();
    let playlist_id = match existing {
        Some(playlist) => playlist.id.clone(),
        None => {
            let id = queries::new_id();
            conn.execute(
                "INSERT INTO playlists (id, name, is_smart, created_at, updated_at)
                 VALUES (?1, ?2, 0, ?3, ?3)",
                params![id, name, now],
            )?;
            id
        }
    };
    let mut position: f64 = conn.query_row(
        "SELECT COALESCE(MAX(position), 0.0) FROM playlist_tracks WHERE playlist_id = ?1",
        params![playlist_id],
        |row| row.get(0),
    )?;
    let mut added = 0;
    for recording_id in recording_ids {
        let known: bool = existing.is_some()
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM playlist_tracks WHERE playlist_id = ?1 AND recording_id = ?2)",
                params![playlist_id, recording_id],
                |row| row.get(0),
            )?;
        if known {
            continue;
        }
        position += 1.0;
        conn.execute(
            "INSERT INTO playlist_tracks (id, playlist_id, recording_id, position, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![queries::new_id(), playlist_id, recording_id, position, now],
        )?;
        added += 1;
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: PathBuf,
        db: DbPool,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mewsik-device-{}", ulid::Ulid::new()));
            fs::create_dir_all(dir.join("Playlists")).unwrap();
            let db = crate::db::init_db(&dir.join("test.db")).unwrap();
            Self { dir, db }
        }
        fn song(&self, id: &str, path: &str) {
            let conn = self.db.lock();
            conn.execute(
                "INSERT INTO recordings (id, title, is_in_library, created_at, updated_at) VALUES (?1, ?1, 1, '', '')",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO track_sources (id, recording_id, source, file_path, created_at, updated_at) VALUES (?1, ?1, 'local', ?2, '', '')",
                [id, path],
            )
            .unwrap();
        }
        fn at(&self, relative: &str) -> String {
            self.dir.join(relative).to_string_lossy().into_owned()
        }
        fn playlist(&self, name: &str) -> Vec<String> {
            let conn = self.db.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT t.recording_id FROM playlist_tracks t JOIN playlists p ON p.id = t.playlist_id
                     WHERE p.name = ?1 ORDER BY t.position",
                )
                .unwrap();
            let rows = stmt.query_map([name], |row| row.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn playlist_files_become_playlists_and_missing_songs_wait() {
        let f = Fixture::new();
        f.song("a", &f.at("Music/Ä ⧸ one.mp3"));
        f.song("b", &f.at("Music/two.m4a"));
        let list = f.dir.join("Playlists/1.m3u8");
        fs::write(
            &list,
            "\u{feff}#EXTM3U\r\n#PLAYLIST:dnb 💯/🔊\r\n../Music/two.m4a\r\n..\\Music\\Ä ⧸ one.mp3\r\n../Music/three.mp3\r\n",
        )
        .unwrap();
        assert_eq!(import_playlist_files(&f.db, &f.dir), 1);
        assert_eq!(f.playlist("dnb 💯/🔊"), ["b", "a"]);

        // The song the user removes stays removed; the late one still arrives.
        f.db.lock()
            .execute("DELETE FROM playlist_tracks WHERE recording_id = 'b'", [])
            .unwrap();
        f.song("c", &f.at("Music/three.mp3"));
        assert_eq!(import_playlist_files(&f.db, &f.dir), 1);
        assert_eq!(f.playlist("dnb 💯/🔊"), ["a", "c"]);
        assert!(!list.exists());
    }

    /// `MEWSIK_PROBE_DIR=<folder> cargo test phone_copy_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn phone_copy_probe() {
        let Ok(dir) = std::env::var("MEWSIK_PROBE_DIR") else {
            return;
        };
        let f = Fixture::new();
        let started = std::time::Instant::now();
        let scan = crate::metadata::scanner::scan_directory(&f.db, &dir);
        println!(
            "{:?}: {} files, {} new, {} errors {:?}",
            started.elapsed(),
            scan.total_files,
            scan.new_tracks,
            scan.errors.len(),
            scan.errors.iter().take(5).collect::<Vec<_>>()
        );
        println!(
            "{} playlists",
            import_playlist_files(&f.db, Path::new(&dir))
        );
        for playlist in queries::get_playlists(&f.db).unwrap() {
            println!("{} {}", f.playlist(&playlist.name).len(), playlist.name);
        }
    }

    #[test]
    fn a_second_import_only_adds_what_is_missing() {
        let f = Fixture::new();
        f.song("a", &f.at("a.mp3"));
        f.song("b", &f.at("b.mp3"));
        fs::write(f.dir.join("Mix.m3u"), "a.mp3\n").unwrap();
        import_playlist_files(&f.db, &f.dir);
        fs::write(f.dir.join("Mix.m3u"), "b.mp3\na.mp3\n").unwrap();
        import_playlist_files(&f.db, &f.dir);
        assert_eq!(f.playlist("Mix"), ["a", "b"]);
    }

    #[test]
    fn stored_paths_follow_the_app_to_its_new_container() {
        let f = Fixture::new();
        let old = "/var/mobile/Containers/Data/Application/11111111-2222-3333-4444-555555555555";
        let new = "/var/mobile/Containers/Data/Application/AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
        f.song("a", &format!("{old}/Documents/Music/a.mp3"));
        f.song("b", &format!("{new}/Documents/Music/b.mp3"));
        f.db.lock()
            .execute(
                "UPDATE recordings SET cover_art_path = ?1 WHERE id = 'a'",
                [format!("{old}/Library/covers/x.jpg")],
            )
            .unwrap();
        assert_eq!(rebase_stored_paths(&f.db, new).unwrap(), 2);
        assert_eq!(rebase_stored_paths(&f.db, new).unwrap(), 0);
        let path: String =
            f.db.lock()
                .query_row(
                    "SELECT file_path FROM track_sources WHERE id = 'a'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(path, format!("{new}/Documents/Music/a.mp3"));
        assert_eq!(rebase_stored_paths(&f.db, "/Users/me").unwrap(), 0);
    }
}
