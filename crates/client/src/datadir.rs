use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ftsync_core::model::FileKind;
use ftsync_core::nedb::{self, Datafile};

const KEPT_BACKUPS: usize = 5;

#[derive(thiserror::Error, Debug)]
pub enum DataDirError {
    #[error("FreeTube data directory not found: {0}")]
    Missing(PathBuf),
    #[error("{file} is corrupt at line {line}")]
    Corrupt { file: &'static str, line: usize },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub trait DataDir {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError>;

    /// Writes every changed file, backing up the previous content first.
    ///
    /// Not transactional: on error the files already written stay written and
    /// the error is returned immediately; the caller retries the whole apply.
    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError>;
}

pub struct FsDataDir {
    pub dir: PathBuf,
    pub backup_dir: PathBuf,
}

impl FsDataDir {
    fn read_one(&self, kind: FileKind) -> Result<Option<Datafile>, DataDirError> {
        let text = match fs::read_to_string(self.dir.join(kind.file_name())) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        nedb::parse(&text)
            .map(Some)
            .map_err(|nedb::NedbError::Corrupt { line }| DataDirError::Corrupt {
                file: kind.file_name(),
                line,
            })
    }

    fn write_one(&self, kind: FileKind, new: &Datafile) -> Result<(), DataDirError> {
        let existing = self.read_one(kind)?;
        if !needs_write(existing.as_ref(), new) {
            return Ok(());
        }
        let name = kind.file_name();
        let target = self.dir.join(name);
        if existing.is_some() {
            self.backup(name, &target)?;
        }
        let tmp = self.dir.join(format!("{name}.ftsync-tmp"));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(nedb::serialize(new).as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &target)?;
        Ok(())
    }

    fn backup(&self, name: &str, source: &Path) -> Result<(), DataDirError> {
        fs::create_dir_all(&self.backup_dir)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut found = self.stamped_backups(name)?;
        // Strictly after every existing backup, so two in one millisecond never collide.
        let ms = found.last().map_or(now, |(newest, _)| now.max(newest + 1));
        let path = self.backup_dir.join(format!("{name}.{ms}"));
        fs::copy(source, &path)?;
        found.push((ms, path));
        let excess = found.len().saturating_sub(KEPT_BACKUPS);
        for (_, old) in found.into_iter().take(excess) {
            fs::remove_file(old)?;
        }
        Ok(())
    }

    /// Backups of `name` (`<name>.<unix ms>`), oldest first; other files are ignored.
    fn stamped_backups(&self, name: &str) -> Result<Vec<(u128, PathBuf)>, DataDirError> {
        let prefix = format!("{name}.");
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.backup_dir)? {
            let path = entry?.path();
            let stamp = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(&prefix))
                .and_then(|s| s.parse::<u128>().ok());
            if let Some(stamp) = stamp {
                found.push((stamp, path));
            }
        }
        found.sort();
        Ok(found)
    }
}

/// Semantic comparison; an absent file counts as empty, so it is only created for real data.
fn needs_write(existing: Option<&Datafile>, new: &Datafile) -> bool {
    existing.unwrap_or(&Datafile::default()) != new
}

impl DataDir for FsDataDir {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError> {
        if !self.dir.is_dir() {
            return Err(DataDirError::Missing(self.dir.clone()));
        }
        FileKind::ALL
            .into_iter()
            .map(|k| Ok((k, self.read_one(k)?.unwrap_or_default())))
            .collect()
    }

    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError> {
        files.iter().try_for_each(|(k, d)| self.write_one(*k, d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn setup() -> (TempDir, FsDataDir) {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("data");
        fs::create_dir(&dir).unwrap();
        let fs_dir = FsDataDir {
            dir,
            backup_dir: t.path().join("backups"),
        };
        (t, fs_dir)
    }

    fn file_with(id: &str, n: u32) -> Datafile {
        let mut d = Datafile::default();
        d.docs.insert(id.into(), json!({"_id": id, "n": n}));
        d
    }

    fn one(kind: FileKind, d: Datafile) -> BTreeMap<FileKind, Datafile> {
        BTreeMap::from([(kind, d)])
    }

    /// Contents of `<name>.<stamp>` backups, oldest first.
    fn backups_of(d: &FsDataDir, name: &str) -> Vec<String> {
        let mut v: Vec<(u128, String)> = fs::read_dir(&d.backup_dir)
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                let n = p.file_name()?.to_str()?.to_owned();
                let stamp = n.strip_prefix(&format!("{name}."))?.parse().ok()?;
                Some((stamp, fs::read_to_string(p).unwrap()))
            })
            .collect();
        v.sort();
        v.into_iter().map(|(_, c)| c).collect()
    }

    #[test]
    fn missing_dir_is_an_error_not_empty() {
        let t = tempfile::tempdir().unwrap();
        let d = FsDataDir {
            dir: t.path().join("nope"),
            backup_dir: t.path().join("b"),
        };
        assert!(matches!(d.read_all(), Err(DataDirError::Missing(p)) if p == d.dir));
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let (_t, d) = setup();
        let all = d.read_all().unwrap();
        assert_eq!(all.len(), 5);
        assert!(all.values().all(|f| *f == Datafile::default()));
    }

    #[test]
    fn existing_file_is_read() {
        let (_t, d) = setup();
        let want = file_with("a", 1);
        fs::write(d.dir.join("history.db"), nedb::serialize(&want)).unwrap();
        assert_eq!(d.read_all().unwrap()[&FileKind::History], want);
    }

    #[test]
    fn corrupt_file_is_an_error_naming_the_file() {
        let (_t, d) = setup();
        fs::write(d.dir.join("settings.db"), "{\"_id\":\"a\"}\nnot json\n").unwrap();
        assert!(matches!(
            d.read_all(),
            Err(DataDirError::Corrupt {
                file: "settings.db",
                line: 2
            })
        ));
    }

    #[test]
    fn unreadable_file_is_an_io_error() {
        let (_t, d) = setup();
        fs::create_dir(d.dir.join("history.db")).unwrap();
        assert!(matches!(d.read_all(), Err(DataDirError::Io(_))));
    }

    #[test]
    fn write_is_atomic_and_backs_up() {
        let (_t, d) = setup();
        let old = nedb::serialize(&file_with("a", 1));
        fs::write(d.dir.join("history.db"), &old).unwrap();
        let new = file_with("a", 2);
        d.write_all(&one(FileKind::History, new.clone())).unwrap();
        assert_eq!(d.read_all().unwrap()[&FileKind::History], new);
        assert_eq!(backups_of(&d, "history.db"), vec![old]);
        assert!(!d.dir.join("history.db.ftsync-tmp").exists());
    }

    #[test]
    fn new_file_is_created_without_backup() {
        let (_t, d) = setup();
        let new = file_with("a", 1);
        d.write_all(&one(FileKind::Profiles, new.clone())).unwrap();
        assert_eq!(d.read_all().unwrap()[&FileKind::Profiles], new);
        assert!(!d.backup_dir.exists());
    }

    #[test]
    fn empty_file_is_not_created() {
        let (_t, d) = setup();
        d.write_all(&one(FileKind::Profiles, Datafile::default()))
            .unwrap();
        assert!(!d.dir.join("profiles.db").exists());
    }

    #[test]
    fn stale_tmp_is_overwritten() {
        let (_t, d) = setup();
        fs::write(d.dir.join("history.db.ftsync-tmp"), "garbage").unwrap();
        let new = file_with("a", 1);
        d.write_all(&one(FileKind::History, new.clone())).unwrap();
        assert_eq!(d.read_all().unwrap()[&FileKind::History], new);
        assert!(!d.dir.join("history.db.ftsync-tmp").exists());
    }

    #[test]
    fn keeps_only_five_backups() {
        let (_t, d) = setup();
        fs::write(
            d.dir.join("history.db"),
            nedb::serialize(&file_with("a", 0)),
        )
        .unwrap();
        // Another file's backup and a foreign name must survive pruning.
        fs::create_dir(&d.backup_dir).unwrap();
        fs::write(d.backup_dir.join("settings.db.1"), "x").unwrap();
        fs::write(d.backup_dir.join("history.db.notanumber"), "x").unwrap();
        for n in 1..=7 {
            d.write_all(&one(FileKind::History, file_with("a", n)))
                .unwrap();
        }
        let want: Vec<String> = (2..=6)
            .map(|n| nedb::serialize(&file_with("a", n)))
            .collect();
        assert_eq!(backups_of(&d, "history.db"), want);
        assert!(d.backup_dir.join("settings.db.1").exists());
        assert!(d.backup_dir.join("history.db.notanumber").exists());
    }

    #[test]
    fn backups_never_collide_even_with_a_newer_one_present() {
        let (_t, d) = setup();
        fs::write(
            d.dir.join("history.db"),
            nedb::serialize(&file_with("a", 0)),
        )
        .unwrap();
        fs::create_dir(&d.backup_dir).unwrap();
        let future = u128::MAX / 2;
        fs::write(d.backup_dir.join(format!("history.db.{future}")), "future").unwrap();
        d.write_all(&one(FileKind::History, file_with("a", 1)))
            .unwrap();
        let got = backups_of(&d, "history.db");
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], nedb::serialize(&file_with("a", 0)));
        assert!(
            d.backup_dir
                .join(format!("history.db.{}", future + 1))
                .exists()
        );
    }

    #[test]
    fn unchanged_file_is_not_rewritten() {
        let (_t, d) = setup();
        let data = file_with("a", 1);
        // Same data, different bytes: semantic equality must be enough.
        let path = d.dir.join("history.db");
        fs::write(&path, format!("\n{}", nedb::serialize(&data))).unwrap();
        let past = SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        d.write_all(&one(FileKind::History, data)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        assert!(!d.backup_dir.exists());
    }

    #[test]
    fn corrupt_target_aborts_the_write() {
        let (_t, d) = setup();
        fs::write(d.dir.join("history.db"), "garbage\nmore\n").unwrap();
        let r = d.write_all(&one(FileKind::History, file_with("a", 1)));
        assert!(matches!(r, Err(DataDirError::Corrupt { .. })));
        let kept = fs::read_to_string(d.dir.join("history.db")).unwrap();
        assert_eq!(kept, "garbage\nmore\n");
    }
}
