//! Project folders on disk (SPEC section 7, rules 2 and 4).
//!
//! A saved project is a folder:
//!
//! ```text
//! Holiday 2026.printnest/
//!   project.json        the design (validated on every load)
//!   photos/             copies of the photos it uses
//! ```
//!
//! Safety rules enforced here:
//! - Every path inside a project is a [`SafePath`] joined under the folder,
//!   and no part of it may be a symlink (or resolve outside the folder), so
//!   a shared project cannot make PrintNest read or write anything else, or
//!   point thousands of photo names at one file.
//! - A new project never overwrites an existing folder; photos are written
//!   with create-new semantics and an existing file is never reused.
//! - `project.json` is replaced atomically (write a uniquely named temp
//!   file, sync, rename, sync the folder), and only if the result is small
//!   enough to open again.
//! - Photos are read size-capped and only if they are regular files.

#![forbid(unsafe_code)]

use printnest_model::Catalogue;
use printnest_model::limits::MAX_MANIFEST_BYTES;
use printnest_model::project::{Project, ProjectError};
use printnest_model::safe_path::SafePath;
use printnest_sandbox::{SandboxError, read_capped};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// File name of the design inside a project folder.
pub const PROJECT_FILE: &str = "project.json";
/// Autosaved changes not yet saved by the user (crash recovery).
pub const RECOVERY_FILE: &str = "project.recovery.json";
/// Folder inside a project holding earlier saves.
pub const BACKUP_DIR: &str = "backups";
/// How many earlier saves are kept (SPEC section 5).
pub const MAX_BACKUPS: u32 = 10;
/// Extension of project folders.
pub const FOLDER_EXT: &str = "printnest";

/// Why a project folder operation failed.
#[derive(Debug, thiserror::Error)]
pub enum DocError {
    #[error("{0}")]
    Io(String),
    #[error("a folder or file with that name already exists")]
    Exists,
    #[error("project name may only use letters, digits, spaces, '-' and '_'")]
    BadName,
    #[error("{0} points outside the project folder")]
    Escape(String),
    #[error("the design is too large to save ({0} bytes)")]
    TooLarge(usize),
    #[error("not a PrintNest project file (expected {PROJECT_FILE})")]
    NotAProject,
    #[error(transparent)]
    Project(#[from] ProjectError),
    #[error("{0}")]
    Photo(#[from] SandboxError),
    #[error(
        "not a photo: only JPEG, PNG, WebP and TIFF files can be added, and not shortcuts (links) to other files"
    )]
    NotAPhoto,
}

/// Whether `bytes` start like a JPEG, PNG, WebP or TIFF file. Checked before
/// a file is copied into a project, so a file that only pretends to be a
/// photo (for example a link to a private file) is never copied.
#[must_use]
pub fn looks_like_photo(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()))
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*")
}

fn io(e: impl std::fmt::Display) -> DocError {
    DocError::Io(e.to_string())
}

/// An existing project folder, identified by its canonical path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFolder {
    root: PathBuf,
}

impl ProjectFolder {
    /// The folder's canonical path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Wraps an existing directory.
    ///
    /// # Errors
    /// If it doesn't exist or isn't a directory.
    pub fn existing(dir: &Path) -> Result<Self, DocError> {
        let root = dir.canonicalize().map_err(io)?;
        if !root.is_dir() {
            return Err(DocError::Io("not a folder".into()));
        }
        Ok(ProjectFolder { root })
    }

    /// Creates `<parent>/<name>.printnest/`. Never reuses an existing folder.
    ///
    /// # Errors
    /// On an invalid name, an existing folder, or I/O failure.
    pub fn create(parent: &Path, name: &str) -> Result<Self, DocError> {
        let name = clean_name(name)?;
        let dir = parent.join(format!("{name}.{FOLDER_EXT}"));
        fs::create_dir(&dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                DocError::Exists
            } else {
                io(e)
            }
        })?;
        fs::create_dir(dir.join("photos")).map_err(io)?;
        Self::existing(&dir)
    }

    /// Resolves a project-relative path to a real path inside the folder.
    /// No existing part of the path may be a symlink, and existing parts must
    /// canonicalise to somewhere inside the folder. Returns the canonical
    /// path when the file exists.
    ///
    /// # Errors
    /// If any part is a symlink or the path escapes the folder.
    pub fn resolve(&self, path: &SafePath) -> Result<PathBuf, DocError> {
        let escape = || DocError::Escape(path.to_string());
        let mut p = self.root.clone();
        let mut exists = true;
        for c in path.components() {
            p.push(c);
            if !exists {
                continue;
            }
            match fs::symlink_metadata(&p) {
                Ok(m) if m.file_type().is_symlink() => return Err(escape()),
                Ok(_) => {}
                Err(_) => exists = false,
            }
        }
        if exists {
            let real = p.canonicalize().map_err(|_| escape())?;
            if !real.starts_with(&self.root) {
                return Err(escape());
            }
            return Ok(real);
        }
        // Check the deepest existing ancestor too (defence in depth).
        let mut probe = p.as_path();
        while let Some(parent) = probe.parent() {
            probe = parent;
            if fs::symlink_metadata(probe).is_ok() {
                let real = probe.canonicalize().map_err(|_| escape())?;
                if !real.starts_with(&self.root) {
                    return Err(escape());
                }
                break;
            }
        }
        Ok(p)
    }

    /// Names already used under `photos/` on disk, as lower-case
    /// project paths (`photos/name.jpg`), so new photos never reuse one.
    /// Reads at most 10,000 entries.
    #[must_use]
    pub fn photo_names(&self) -> std::collections::HashSet<String> {
        fs::read_dir(self.root.join("photos"))
            .into_iter()
            .flatten()
            .flatten()
            .take(10_000)
            .map(|e| format!("photos/{}", e.file_name().to_string_lossy()).to_lowercase())
            .collect()
    }

    /// Reads a photo referenced by the project, size-capped.
    ///
    /// # Errors
    /// If it escapes the folder, isn't a regular file, or is too large.
    pub fn read_photo(&self, path: &SafePath) -> Result<Vec<u8>, DocError> {
        let real = self.resolve(path)?;
        Ok(read_capped(&real)?)
    }

    /// Copies a photo from anywhere the user picked (or another project)
    /// into this project at `dest`. Never overwrites or reuses an existing
    /// file: if `dest` is taken (including by a name differing only in case
    /// on Windows/macOS) this returns [`DocError::Exists`] and the caller
    /// picks another name.
    ///
    /// # Errors
    /// On escape, an existing destination, I/O failure or an unreadable
    /// source.
    pub fn import_photo(&self, dest: &SafePath, source: &Path) -> Result<(), DocError> {
        let target = self.resolve(dest)?;
        if fs::symlink_metadata(&target).is_ok() {
            return Err(DocError::Exists);
        }
        // Never copy through a link: a "photo" that is really a link to a
        // private file must not end up inside a project someone may share.
        if fs::symlink_metadata(source)
            .map_err(io)?
            .file_type()
            .is_symlink()
        {
            return Err(DocError::NotAPhoto);
        }
        let bytes = read_capped(source)?;
        if !looks_like_photo(&bytes) {
            return Err(DocError::NotAPhoto);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io)?;
            // Re-check after creating directories.
            self.resolve(dest)?;
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    DocError::Exists
                } else {
                    io(e)
                }
            })?;
        let written = f.write_all(&bytes).and_then(|()| f.sync_all());
        if let Err(e) = written {
            drop(f);
            let _ = fs::remove_file(&target);
            return Err(io(e));
        }
        Ok(())
    }

    /// Writes the design atomically, and removes any autosaved recovery
    /// copy (it is now out of date).
    ///
    /// # Errors
    /// If the project is invalid, too large to reopen, or the write fails.
    pub fn save(&self, project: &Project, catalogue: &Catalogue) -> Result<(), DocError> {
        self.save_reporting(project, catalogue).map(|_| ())
    }

    /// As [`Self::save`], also saying whether the previous version could be
    /// kept in `backups/` (`false`: saved, but no backup was made).
    ///
    /// # Errors
    /// As [`Self::save`].
    pub fn save_reporting(
        &self,
        project: &Project,
        catalogue: &Catalogue,
    ) -> Result<bool, DocError> {
        project.validate(catalogue)?;
        let mut json = project.to_json_compact()?;
        json.push('\n');
        let current = self.root.join(PROJECT_FILE);
        let unchanged = fs::symlink_metadata(&current).is_ok_and(|m| m.is_file())
            && read_capped(&current).is_ok_and(|b| b == json.as_bytes());
        let backed_up = if unchanged {
            // Nothing new: don't rotate (repeated saves would otherwise push
            // every real version out of backups/).
            true
        } else {
            // Best effort: a failed backup never blocks saving the work.
            self.backup().is_ok()
        };
        if !unchanged {
            self.write_json(PROJECT_FILE, project, catalogue)?;
        }
        let _ = fs::remove_file(self.root.join(RECOVERY_FILE));
        Ok(backed_up)
    }

    /// Copies the current `project.json` to `backups/project-1.json`,
    /// shifting older ones up and dropping the oldest beyond
    /// [`MAX_BACKUPS`]. Never follows symlinks.
    fn backup(&self) -> Result<(), DocError> {
        let current = self.root.join(PROJECT_FILE);
        match fs::symlink_metadata(&current) {
            Ok(m) if m.is_file() => {}
            _ => return Ok(()), // nothing saved yet
        }
        let dir = self.root.join(BACKUP_DIR);
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(DocError::Escape(BACKUP_DIR.into())),
            Err(_) => fs::create_dir(&dir).map_err(io)?,
        }
        let name = |n: u32| dir.join(format!("project-{n}.json"));
        let bytes = read_capped(&current)?;
        // Already kept (e.g. a save that failed after backing up): don't
        // rotate again.
        if read_capped(&name(1)).is_ok_and(|b| b == bytes) {
            return Ok(());
        }
        let _ = fs::remove_file(name(MAX_BACKUPS));
        for n in (1..MAX_BACKUPS).rev() {
            if fs::symlink_metadata(name(n)).is_ok_and(|m| m.is_file()) {
                fs::rename(name(n), name(n + 1)).map_err(io)?;
            }
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(name(1))
            .map_err(io)?;
        let written = f.write_all(&bytes).and_then(|()| f.sync_all());
        drop(f);
        written.map_err(|e| {
            // Never leave a truncated backup (e.g. disk full).
            let _ = fs::remove_file(name(1));
            io(e)
        })
    }

    /// The earlier saves kept in `backups/`, newest first.
    #[must_use]
    pub fn backups(&self) -> Vec<PathBuf> {
        (1..=MAX_BACKUPS)
            .map(|n| self.root.join(BACKUP_DIR).join(format!("project-{n}.json")))
            .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
            .collect()
    }

    /// Autosave: writes unsaved changes to the recovery file, never to
    /// `project.json` (the user's own save stays untouched until they save).
    ///
    /// # Errors
    /// As [`Self::save`].
    pub fn save_recovery(&self, project: &Project, catalogue: &Catalogue) -> Result<(), DocError> {
        self.write_json(RECOVERY_FILE, project, catalogue)
    }

    /// Autosaved changes newer than the last save, if any (validated like
    /// `project.json`).
    #[must_use]
    pub fn recovery(&self, catalogue: &Catalogue) -> Option<Project> {
        let rec = self.root.join(RECOVERY_FILE);
        let main = self.root.join(PROJECT_FILE);
        let newer = match (fs::symlink_metadata(&rec), fs::symlink_metadata(&main)) {
            (Ok(r), Ok(m)) => r.is_file() && r.modified().ok()? >= m.modified().ok()?,
            _ => false,
        };
        if !newer {
            return None;
        }
        self.load_file(RECOVERY_FILE, catalogue).ok()
    }

    /// The recovery file regardless of age (for the app's own recovery
    /// folder, which has no project.json to compare with).
    #[must_use]
    pub fn recovery_any(&self, catalogue: &Catalogue) -> Option<Project> {
        self.load_file(RECOVERY_FILE, catalogue).ok()
    }

    /// Deletes the recovery file (the user chose not to restore it).
    pub fn discard_recovery(&self) {
        let _ = fs::remove_file(self.root.join(RECOVERY_FILE));
    }

    fn write_json(
        &self,
        file: &str,
        project: &Project,
        catalogue: &Catalogue,
    ) -> Result<(), DocError> {
        project.validate(catalogue)?;
        let mut json = project.to_json_compact()?;
        json.push('\n');
        if u64::try_from(json.len()).map_or(true, |n| n > MAX_MANIFEST_BYTES) {
            return Err(DocError::TooLarge(json.len()));
        }
        // A unique temp name: a stray file or folder can't block saving.
        let (tmp, mut f) = (0..100u32)
            .find_map(|n| {
                let tmp = self
                    .root
                    .join(format!(".{file}.{}.{n}.tmp", std::process::id()));
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)
                    .ok()
                    .map(|f| (tmp, f))
            })
            .ok_or_else(|| DocError::Io("couldn't create a temporary file".into()))?;
        let written = f
            .write_all(json.as_bytes())
            .and_then(|()| f.sync_all())
            .and_then(|()| {
                drop(f);
                fs::rename(&tmp, self.root.join(file))
            });
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(io(e));
        }
        // Make the rename itself durable (not possible on Windows; NTFS
        // journals metadata).
        #[cfg(unix)]
        if let Ok(dir) = fs::File::open(&self.root) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Loads the design from this folder.
    ///
    /// # Errors
    /// If the file is missing, too large, invalid or escapes the folder.
    pub fn load(&self, catalogue: &Catalogue) -> Result<Project, DocError> {
        self.load_file(PROJECT_FILE, catalogue)
    }

    fn load_file(&self, file: &str, catalogue: &Catalogue) -> Result<Project, DocError> {
        let path = self.root.join(file);
        let meta = fs::symlink_metadata(&path).map_err(io)?;
        if !meta.is_file() {
            return Err(DocError::NotAProject);
        }
        let file = fs::File::open(&path).map_err(io)?;
        // The file opened must be the one checked (no swap in between).
        let opened = file.metadata().map_err(io)?;
        if !opened.is_file() {
            return Err(DocError::NotAProject);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
                return Err(DocError::NotAProject);
            }
        }
        let project = Project::from_reader(file, catalogue)?;
        // Every referenced photo must resolve inside the folder.
        for p in project.photo_paths() {
            self.resolve(p)?;
        }
        Ok(project)
    }
}

/// Opens a project given its `project.json` (or the folder itself).
///
/// # Errors
/// As [`ProjectFolder::load`].
pub fn open(path: &Path, catalogue: &Catalogue) -> Result<(ProjectFolder, Project), DocError> {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else if path.file_name().is_some_and(|n| n == PROJECT_FILE) {
        path.parent()
            .map(Path::to_path_buf)
            .ok_or(DocError::NotAProject)?
    } else {
        return Err(DocError::NotAProject);
    };
    let folder = ProjectFolder::existing(&dir)?;
    let project = folder.load(catalogue)?;
    Ok((folder, project))
}

/// Validates a user-typed project name.
///
/// # Errors
/// If it is empty, too long or uses other characters.
pub fn clean_name(name: &str) -> Result<String, DocError> {
    let name = name.trim();
    let ok = !name.is_empty()
        && name.chars().count() <= 80
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '_')
        && SafePath::new(name).is_ok();
    if ok {
        Ok(name.to_owned())
    } else {
        Err(DocError::BadName)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use printnest_model::project::{Crop, Element, Rect};

    fn tmp(tag: &str) -> PathBuf {
        // nosemgrep: rust.lang.security.temp-dir.temp-dir -- test-only scratch folder
        let d = std::env::temp_dir().join(format!("printnest-doc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample(cat: &Catalogue, src: &str) -> Project {
        let mut p = Project::new_blank(cat, "print-6x4", "Beach").unwrap();
        p.pages[0].elements.push(Element::Photo {
            id: "p1".into(),
            rect: Rect {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 50.0,
                rotation: 0.0,
            },
            src: Some(SafePath::new(src).unwrap()),
            crop: Crop::default(),
        });
        p
    }

    #[test]
    fn save_and_open_round_trip() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("roundtrip");
        let photo_src = base.join("IMG_1.jpg");
        fs::write(&photo_src, b"\xff\xd8\xffjpegish").unwrap();

        let folder = ProjectFolder::create(&base, "Holiday 2026").unwrap();
        let dest = SafePath::new("photos/IMG_1.jpg").unwrap();
        folder.import_photo(&dest, &photo_src).unwrap();
        let p = sample(&cat, "photos/IMG_1.jpg");
        folder.save(&p, &cat).unwrap();
        // Saving again replaces atomically.
        folder.save(&p, &cat).unwrap();
        let leftovers = fs::read_dir(folder.root())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0);

        let (f2, loaded) = open(&folder.root().join(PROJECT_FILE), &cat).unwrap();
        assert_eq!(loaded, p);
        assert_eq!(f2.read_photo(&dest).unwrap(), b"\xff\xd8\xffjpegish");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn never_overwrites_an_existing_project_folder() {
        let base = tmp("exists");
        ProjectFolder::create(&base, "Book").unwrap();
        assert!(matches!(
            ProjectFolder::create(&base, "Book"),
            Err(DocError::Exists)
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_bad_names() {
        for n in [
            "",
            "   ",
            "../x",
            "a/b",
            "CON",
            "x:y",
            "a\u{202e}b",
            &"x".repeat(81),
        ] {
            assert!(clean_name(n).is_err(), "{n:?}");
        }
        assert_eq!(clean_name("  My Book 2026 ").unwrap(), "My Book 2026");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escapes_are_refused() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("symlink");
        let secret = base.join("secret.txt");
        fs::write(&secret, b"top secret").unwrap();
        let folder = ProjectFolder::create(&base, "Evil").unwrap();

        // A photo that is really a symlink to a file outside the project.
        std::os::unix::fs::symlink(&secret, folder.root().join("photos/cat.jpg")).unwrap();
        // A photos-folder symlink to outside.
        std::os::unix::fs::symlink(&base, folder.root().join("photos/out")).unwrap();

        let leak = SafePath::new("photos/cat.jpg").unwrap();
        assert!(matches!(folder.read_photo(&leak), Err(DocError::Escape(_))));
        let via_dir = SafePath::new("photos/out/secret.txt").unwrap();
        assert!(matches!(
            folder.read_photo(&via_dir),
            Err(DocError::Escape(_))
        ));
        // Importing through the escaping directory is refused too.
        let src = base.join("src.jpg");
        fs::write(&src, b"x").unwrap();
        let sneaky = SafePath::new("photos/out/new.jpg").unwrap();
        assert!(matches!(
            folder.import_photo(&sneaky, &src),
            Err(DocError::Escape(_))
        ));
        assert!(!base.join("new.jpg").exists());

        // And a project referencing it won't even open.
        let p = sample(&cat, "photos/cat.jpg");
        let json = p.to_json().unwrap();
        fs::write(folder.root().join(PROJECT_FILE), json).unwrap();
        assert!(matches!(
            open(folder.root(), &cat),
            Err(DocError::Escape(_))
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn project_file_symlink_is_refused() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("projlink");
        let folder = ProjectFolder::create(&base, "Linked").unwrap();
        let elsewhere = base.join("other.json");
        fs::write(
            &elsewhere,
            Project::new_blank(&cat, "print-6x4", "x")
                .unwrap()
                .to_json()
                .unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder.root().join(PROJECT_FILE)).unwrap();
        assert!(matches!(folder.load(&cat), Err(DocError::NotAProject)));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn open_requires_a_project_file() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("notproj");
        let f = base.join("random.json");
        fs::write(&f, b"{}").unwrap();
        assert!(matches!(open(&f, &cat), Err(DocError::NotAProject)));
        let empty = ProjectFolder::create(&base, "Empty").unwrap();
        assert!(open(empty.root(), &cat).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn import_never_overwrites() {
        let base = tmp("noover");
        let folder = ProjectFolder::create(&base, "P").unwrap();
        let a = base.join("a.jpg");
        let b = base.join("b.jpg");
        fs::write(&a, b"\xff\xd8\xffAAA").unwrap();
        fs::write(&b, b"\xff\xd8\xffBBB").unwrap();
        let dest = SafePath::new("photos/x.jpg").unwrap();
        folder.import_photo(&dest, &a).unwrap();
        // A second import to the same name is refused, never silently reused.
        assert!(matches!(
            folder.import_photo(&dest, &b),
            Err(DocError::Exists)
        ));
        assert_eq!(folder.read_photo(&dest).unwrap(), b"\xff\xd8\xffAAA");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn import_refuses_links_and_non_photos() {
        let base = tmp("notphoto");
        let folder = ProjectFolder::create(&base, "P").unwrap();
        let secret = base.join("id_secret");
        fs::write(&secret, b"-----BEGIN PRIVATE KEY-----").unwrap();
        let dest = SafePath::new("photos/x.jpg").unwrap();
        // A text file renamed to .jpg is refused.
        let fake = base.join("fake.jpg");
        fs::write(&fake, b"-----BEGIN PRIVATE KEY-----").unwrap();
        assert!(matches!(
            folder.import_photo(&dest, &fake),
            Err(DocError::NotAPhoto)
        ));
        #[cfg(unix)]
        {
            // A link to a real photo is refused too: links are never followed.
            let real = base.join("real.jpg");
            fs::write(&real, b"\xff\xd8\xffok").unwrap();
            let link = base.join("link.jpg");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(matches!(
                folder.import_photo(&dest, &link),
                Err(DocError::NotAPhoto)
            ));
            let link2 = base.join("link2.jpg");
            std::os::unix::fs::symlink(&secret, &link2).unwrap();
            assert!(matches!(
                folder.import_photo(&dest, &link2),
                Err(DocError::NotAPhoto)
            ));
        }
        assert!(!folder.root().join("photos/x.jpg").exists());
        for good in [
            b"\x89PNG\r\n\x1a\n....".as_slice(),
            b"RIFF\0\0\0\0WEBPVP8 ",
            b"II*\0....",
            b"MM\0*....",
        ] {
            assert!(looks_like_photo(good));
        }
        assert!(!looks_like_photo(b"RIFF\0\0\0\0WAVE"));
        assert!(!looks_like_photo(b""));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_inside_the_folder_are_refused_too() {
        // Many names pointing at one file inside the project would multiply
        // memory use; any symlink is refused.
        let base = tmp("innerlink");
        let folder = ProjectFolder::create(&base, "P").unwrap();
        fs::write(folder.root().join("photos/real.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(
            folder.root().join("photos/real.jpg"),
            folder.root().join("photos/alias.jpg"),
        )
        .unwrap();
        let alias = SafePath::new("photos/alias.jpg").unwrap();
        assert!(matches!(
            folder.read_photo(&alias),
            Err(DocError::Escape(_))
        ));
        let real = SafePath::new("photos/real.jpg").unwrap();
        assert_eq!(folder.read_photo(&real).unwrap(), b"x");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn stray_temp_folder_does_not_block_saving() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("straytmp");
        let folder = ProjectFolder::create(&base, "P").unwrap();
        fs::create_dir(folder.root().join("project.json.tmp")).unwrap();
        let p = Project::new_blank(&cat, "print-6x4", "x").unwrap();
        folder.save(&p, &cat).unwrap();
        assert_eq!(folder.load(&cat).unwrap(), p);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_saved_project_always_reopens() {
        use printnest_model::limits::MAX_TEXT_CHARS;
        use printnest_model::project::Align;
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("toolarge");
        let folder = ProjectFolder::create(&base, "P").unwrap();
        let mut p = Project::new_blank(&cat, "poster-a4", "x").unwrap();
        // Close to the limit in compact form: must save and reopen.
        for i in 0..160 {
            p.pages[0].elements.push(Element::Text {
                id: format!("t{i}"),
                rect: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                    rotation: 0.0,
                },
                text: "\u{00e9}".repeat(MAX_TEXT_CHARS),
                font: "sans".into(),
                size_pt: 12.0,
                colour: "#000000".into(),
                align: Align::Left,
            });
        }
        p.validate(&cat).unwrap();
        folder.save(&p, &cat).unwrap();
        assert_eq!(folder.load(&cat).unwrap(), p);
        // Over the limit: refused, and the good file on disk is untouched.
        let mut big = Project::new_blank(&cat, "book-20x20", "big").unwrap();
        let mut n = 0;
        for page in big.pages.iter_mut().take(6) {
            for el in &p.pages[0].elements {
                let mut el = el.clone();
                if let Element::Text { id, .. } = &mut el {
                    *id = format!("e{n}");
                }
                n += 1;
                page.elements.push(el);
            }
        }
        big.validate(&cat).unwrap();
        assert!(matches!(
            folder.save(&big, &cat),
            Err(DocError::TooLarge(_))
        ));
        assert_eq!(folder.load(&cat).unwrap(), p);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn autosave_goes_to_recovery_and_save_clears_it() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("recovery");
        let folder = ProjectFolder::create(&base, "R").unwrap();
        let saved = Project::new_blank(&cat, "print-6x4", "saved").unwrap();
        folder.save(&saved, &cat).unwrap();
        assert!(folder.recovery(&cat).is_none());
        let mut edited = saved.clone();
        edited.title = "edited".into();
        folder.save_recovery(&edited, &cat).unwrap();
        // project.json is untouched; the recovery copy is offered.
        assert_eq!(folder.load(&cat).unwrap(), saved);
        assert_eq!(folder.recovery(&cat), Some(edited.clone()));
        // An explicit save removes it.
        folder.save(&edited, &cat).unwrap();
        assert!(folder.recovery(&cat).is_none());
        assert!(!folder.root().join(RECOVERY_FILE).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn saves_keep_the_last_ten_versions() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("backups");
        let folder = ProjectFolder::create(&base, "B").unwrap();
        let mut p = Project::new_blank(&cat, "print-6x4", "v0").unwrap();
        folder.save(&p, &cat).unwrap();
        assert!(
            folder.backups().is_empty(),
            "first save has nothing to back up"
        );
        for i in 1..=14 {
            p.title = format!("v{i}");
            folder.save(&p, &cat).unwrap();
        }
        let backups = folder.backups();
        assert_eq!(backups.len(), MAX_BACKUPS as usize);
        // Newest backup is the save before the current one.
        let newest = fs::read_to_string(&backups[0]).unwrap();
        assert!(newest.contains("\"v13\""), "{newest}");
        let oldest = fs::read_to_string(&backups[9]).unwrap();
        assert!(oldest.contains("\"v4\""), "{oldest}");
        assert_eq!(folder.load(&cat).unwrap().title, "v14");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unchanged_saves_keep_the_history() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("backupdup");
        let folder = ProjectFolder::create(&base, "D").unwrap();
        let mut p = Project::new_blank(&cat, "print-6x4", "v0").unwrap();
        for i in 0..=3 {
            p.title = format!("v{i}");
            folder.save(&p, &cat).unwrap();
        }
        assert_eq!(folder.backups().len(), 3);
        for _ in 0..20 {
            folder.save(&p, &cat).unwrap();
        }
        let titles: Vec<String> = folder
            .backups()
            .iter()
            .map(|b| fs::read_to_string(b).unwrap())
            .collect();
        assert_eq!(titles.len(), 3, "no duplicates added");
        assert!(titles[0].contains("\"v2\"") && titles[2].contains("\"v0\""));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_backups_symlink_is_not_followed() {
        let cat = Catalogue::builtin().unwrap();
        let base = tmp("backuplink");
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        let folder = ProjectFolder::create(&base, "L").unwrap();
        std::os::unix::fs::symlink(&outside, folder.root().join(BACKUP_DIR)).unwrap();
        let p = Project::new_blank(&cat, "print-6x4", "x").unwrap();
        folder.save(&p, &cat).unwrap();
        folder.save(&p, &cat).unwrap(); // saving still works
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing written outside"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
