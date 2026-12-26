//! Safe template-based library organization.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{ContentFile, ContentKind};
use crate::settings::LibraryManagementSettings;

#[derive(Debug, Error)]
pub enum OrganizerError {
    #[error("organizer I/O error for {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("organizer journal serialization failed: {0}")]
    Journal(#[from] serde_json::Error),
}

#[derive(Debug, Deserialize, Serialize)]
struct JournalEntry {
    source: PathBuf,
    destination: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct MovePreview {
    pub source: PathBuf,
    pub destination: PathBuf,
}

pub fn preview(files: &[ContentFile], settings: &LibraryManagementSettings) -> Vec<MovePreview> {
    files
        .iter()
        .filter_map(|file| {
            let destination = destination_for(file, settings)?;
            (destination != file.relative_path)
                .then(|| MovePreview { source: file.relative_path.clone(), destination })
        })
        .collect()
}

pub async fn organize(
    root: &Path,
    files: &[ContentFile],
    settings: &LibraryManagementSettings,
) -> Result<bool, OrganizerError> {
    if !settings.organizer.enabled && !settings.delete_older_updates {
        return Ok(false);
    }
    let root = root.to_path_buf();
    let root_display = root.display().to_string();
    let files = files.to_vec();
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || organize_sync(&root, &files, &settings)).await.map_err(
        |error| OrganizerError::Io {
            path: root_display,
            source: std::io::Error::other(error.to_string()),
        },
    )?
}

fn organize_sync(
    root: &Path,
    files: &[ContentFile],
    settings: &LibraryManagementSettings,
) -> Result<bool, OrganizerError> {
    let mut changed = false;
    changed |= recover_journal(root)?;
    if !settings.organizer.enabled {
        return Ok(changed);
    }

    let journal_path = root.join(".ownfoil-organizer-journal.json");
    for file in files {
        let Some(destination_relative) = destination_for(file, settings) else {
            continue;
        };
        if destination_relative == file.relative_path {
            continue;
        }
        let source = root.join(&file.relative_path);
        let mut destination = root.join(&destination_relative);
        if !source.is_file() {
            continue;
        }
        destination = collision_destination(&source, destination);
        if destination == source {
            continue;
        }
        if !path_inside_root(root, &destination)? {
            return Err(io_error(
                &destination,
                std::io::Error::other("organizer destination escapes library root"),
            ));
        }
        let journal = JournalEntry { source: source.clone(), destination: destination.clone() };
        write_atomic(&journal_path, &serde_json::to_vec_pretty(&journal)?)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
        }
        move_file(&source, &destination)?;
        changed = true;
        if journal_path.exists() {
            std::fs::remove_file(&journal_path)
                .map_err(|source| io_error(&journal_path, source))?;
        }
    }
    if settings.organizer.remove_empty_folders {
        remove_empty_folders(root)?;
    }
    Ok(changed)
}

#[allow(clippy::literal_string_with_formatting_args)]
fn destination_for(file: &ContentFile, settings: &LibraryManagementSettings) -> Option<PathBuf> {
    let app_id = file.title_id.as_deref()?;
    let version = file.version.unwrap_or(0).to_string();
    let stem =
        Path::new(&file.name).file_stem().and_then(|value| value.to_str()).unwrap_or("Unknown");
    let title_name = stem.split('[').next().unwrap_or(stem).trim();
    let template = if file.is_multicontent() {
        &settings.organizer.templates.multi
    } else {
        match file.kind {
            ContentKind::Base => &settings.organizer.templates.base,
            ContentKind::Update => &settings.organizer.templates.update,
            ContentKind::Dlc => &settings.organizer.templates.dlc,
            ContentKind::Unknown => &settings.organizer.templates.multi,
        }
    };
    let rendered = template
        .replace("{titleName}", &sanitize(title_name, settings.organizer.windows_compatible))
        .replace("{appName}", &sanitize(title_name, settings.organizer.windows_compatible))
        .replace("{titleId}", app_id)
        .replace("{appId}", app_id)
        .replace("{appVersion}", &version);
    let extension =
        file.relative_path.extension().and_then(|value| value.to_str()).unwrap_or_default();
    let rendered = rendered
        .replace("{extension}", extension)
        .replace("{patchLevel}", &(file.version.unwrap_or(0) / 65_536).to_string());
    let has_ext = !extension.is_empty()
        && rendered.rsplit_once('.').is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(extension));
    let rendered = if !extension.is_empty() && !has_ext {
        format!("{rendered}.{extension}")
    } else {
        rendered
    };
    let mut destination = PathBuf::from(rendered);
    if !safe_relative(&destination) {
        return None;
    }
    // Preserve the spelling of an existing directory on case-insensitive mounts.
    if let (Some(parent), Some(current)) = (destination.parent(), file.relative_path.parent()) {
        if parent != current
            && same_case_alias(&file.library_root.join(current), &file.library_root.join(parent))
        {
            destination = current.join(destination.file_name()?);
        }
    }
    Some(destination)
}

pub fn same_case_alias(source: &Path, destination: &Path) -> bool {
    if source.to_string_lossy().to_lowercase() != destination.to_string_lossy().to_lowercase() {
        return false;
    }
    let (Ok(a), Ok(b)) = (source.symlink_metadata(), destination.symlink_metadata()) else {
        return false;
    };
    if a.is_symlink() || b.is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino() && (a.is_dir() || a.nlink() == 1)
    }
    #[cfg(not(unix))]
    {
        source
            .canonicalize()
            .is_ok_and(|path| destination.canonicalize().is_ok_and(|other| other == path))
    }
}

fn collision_destination(source: &Path, destination: PathBuf) -> PathBuf {
    if !destination.exists() || destination == source || same_case_alias(source, &destination) {
        return destination;
    }
    let parent = destination.parent().unwrap_or_else(|| Path::new(""));
    let stem = destination.file_stem().and_then(|value| value.to_str()).unwrap_or("file");
    let extension = destination.extension().and_then(|value| value.to_str());
    for counter in 2_u32.. {
        let name = extension.map_or_else(
            || format!("{stem}({counter})"),
            |extension| format!("{stem}({counter}).{extension}"),
        );
        let candidate = parent.join(name);
        if !candidate.exists() || candidate == source {
            return candidate;
        }
    }
    unreachable!()
}

fn path_inside_root(root: &Path, path: &Path) -> Result<bool, OrganizerError> {
    if path.components().any(|component| matches!(component, Component::ParentDir)) {
        return Ok(false);
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|source| io_error(root, source))?;
    let Some(ancestor) = path.ancestors().find(|candidate| candidate.symlink_metadata().is_ok())
    else {
        return Ok(false);
    };
    let canonical_ancestor =
        std::fs::canonicalize(ancestor).map_err(|source| io_error(ancestor, source))?;
    Ok(canonical_ancestor.starts_with(&canonical_root))
}

fn recover_journal(root: &Path) -> Result<bool, OrganizerError> {
    let journal_path = root.join(".ownfoil-organizer-journal.json");
    if !journal_path.is_file() {
        return Ok(false);
    }
    let entry: JournalEntry = serde_json::from_slice(
        &std::fs::read(&journal_path).map_err(|source| io_error(&journal_path, source))?,
    )?;
    let inside_root =
        path_inside_root(root, &entry.source)? && path_inside_root(root, &entry.destination)?;
    if !inside_root {
        return Err(io_error(
            &journal_path,
            std::io::Error::other("organizer journal escapes library root"),
        ));
    }
    let recovered = if entry.source.is_file() && entry.destination.is_file() {
        let src_len = std::fs::metadata(&entry.source)
            .map_err(|source| io_error(&entry.source, source))?
            .len();
        let dst_len = std::fs::metadata(&entry.destination)
            .map_err(|source| io_error(&entry.destination, source))?
            .len();
        if dst_len == src_len {
            false
        } else {
            std::fs::remove_file(&entry.destination)
                .map_err(|source| io_error(&entry.destination, source))?;
            true
        }
    } else if entry.source.is_file() && !entry.destination.exists() {
        if let Some(parent) = entry.destination.parent() {
            std::fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
        }
        move_file(&entry.source, &entry.destination)?;
        true
    } else if !entry.source.exists() && entry.destination.is_file() {
        if let Some(parent) = entry.source.parent() {
            std::fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
        }
        move_file(&entry.destination, &entry.source)?;
        true
    } else {
        false
    };
    std::fs::remove_file(&journal_path).map_err(|source| io_error(&journal_path, source))?;
    Ok(recovered)
}

pub fn sanitize(name: &str, windows_compatible: bool) -> String {
    let invalid = |character: char| {
        character == '/'
            || character == '\0'
            || (windows_compatible
                && matches!(character, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
    };
    let mut sanitized = name
        .chars()
        .map(|character| if invalid(character) { '_' } else { character })
        .collect::<String>();
    if windows_compatible {
        sanitized = sanitized.trim_end_matches([' ', '.']).to_string();
        let stem = sanitized.split('.').next().unwrap_or_default().to_ascii_lowercase();
        let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
            || (stem.len() == 4
                && (stem.starts_with("com") || stem.starts_with("lpt"))
                && stem[3..].parse::<u8>().is_ok_and(|number| (1..=9).contains(&number)));
        if reserved {
            sanitized.insert(0, '_');
        }
    }
    if sanitized.is_empty() { "Unknown".to_string() } else { sanitized }
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path.components().all(|component| matches!(component, Component::Normal(_)))
}

fn move_file(source: &Path, destination: &Path) -> Result<(), OrganizerError> {
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_error)
            if rename_error.kind() == std::io::ErrorKind::CrossesDevices
                || rename_error.raw_os_error() == Some(18) =>
        {
            let tmp =
                destination.with_file_name(format!(".ownfoil-move-{}.tmp", uuid::Uuid::new_v4()));
            let copy_result = (|| -> Result<(), OrganizerError> {
                std::fs::copy(source, &tmp).map_err(|error| io_error(&tmp, error))?;
                let copied_file =
                    std::fs::File::open(&tmp).map_err(|error| io_error(&tmp, error))?;
                copied_file.sync_all().map_err(|error| io_error(&tmp, error))?;
                let copied = copied_file.metadata().map_err(|error| io_error(&tmp, error))?;
                let original =
                    std::fs::metadata(source).map_err(|error| io_error(source, error))?;
                if copied.len() != original.len() {
                    return Err(io_error(
                        &tmp,
                        std::io::Error::other("cross-device copy size mismatch"),
                    ));
                }
                std::fs::rename(&tmp, destination).map_err(|error| io_error(destination, error))?;
                Ok(())
            })();
            if let Err(error) = copy_result {
                let _ = std::fs::remove_file(&tmp);
                return Err(error);
            }
            std::fs::remove_file(source).map_err(|error| io_error(source, error))
        }
        Err(error) => Err(io_error(source, error)),
    }
}

fn remove_empty_folders(root: &Path) -> Result<(), OrganizerError> {
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .contents_first(true)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_dir())
    {
        let path = entry.path();
        let empty =
            std::fs::read_dir(path).map_err(|source| io_error(path, source))?.next().is_none();
        if empty {
            std::fs::remove_dir(path).map_err(|source| io_error(path, source))?;
        }
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), OrganizerError> {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, bytes).map_err(|source| io_error(&temp, source))?;
    std::fs::rename(&temp, path).map_err(|source| io_error(path, source))
}

fn io_error(path: &Path, source: std::io::Error) -> OrganizerError {
    OrganizerError::Io { path: path.display().to_string(), source }
}

#[cfg(test)]
mod tests {
    use super::{JournalEntry, organize, preview, recover_journal, safe_relative, sanitize};
    use crate::catalog::{ContentFile, ContentKind};
    use crate::settings::LibraryManagementSettings;
    use std::path::{Path, PathBuf};

    #[test]
    fn sanitizes_windows_names_and_rejects_escaping_templates() {
        assert_eq!(sanitize("CON", true), "_CON");
        assert_eq!(sanitize("A:B?", true), "A_B_");
        assert!(safe_relative(Path::new("Game/Game.nsp")));
        assert!(!safe_relative(Path::new("../outside.nsp")));
    }

    #[test]
    fn preserves_extension_when_title_contains_dots() {
        let mut settings = LibraryManagementSettings::default();
        settings.organizer.enabled = true;
        let file = ContentFile {
            id: 1,
            library_root: PathBuf::from("/games"),
            relative_path: PathBuf::from("Super Mario Bros. Wonder [010015100B514000][v0].nsp"),
            name: "Super Mario Bros. Wonder [010015100B514000][v0].nsp".into(),
            size: 100,
            title_id: Some("010015100B514000".into()),
            version: Some(0),
            kind: ContentKind::Base,
            identified_contents: Vec::new(),
        };
        let moves = preview(&[file], &settings);
        assert_eq!(moves.len(), 1);
        assert_eq!(
            moves[0].destination,
            PathBuf::from(
                "Super Mario Bros. Wonder/Super Mario Bros. Wonder [010015100B514000][v0].nsp"
            )
        );
    }

    #[tokio::test]
    async fn case_only_organization_settles_without_suffixes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::create_dir(root.join("games"))?;
        std::fs::write(root.join("games/game [0100000000000000].nsp"), b"game")?;
        let insensitive = root.join("Games").is_dir();
        let mut settings = LibraryManagementSettings::default();
        settings.organizer.enabled = true;
        settings.organizer.templates.base = "Games/Game [{titleId}]".into();
        let files = crate::scanner::scan_library(root).await?;
        assert!(organize(root, &files, &settings).await?);
        let files = crate::scanner::scan_library(root).await?;
        let expected = if insensitive { "games" } else { "Games" };
        assert_eq!(files[0].relative_path, Path::new(expected).join("Game [0100000000000000].nsp"));
        assert!(!organize(root, &files, &settings).await?);
        Ok(())
    }

    #[tokio::test]
    async fn recover_journal_rejects_parent_escape_and_cleans_truncated_copy() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("games");
        std::fs::create_dir_all(&root)?;
        let escape_journal = JournalEntry {
            source: root.join("../outside.nsp"),
            destination: root.join("dest.nsp"),
        };
        std::fs::write(
            root.join(".ownfoil-organizer-journal.json"),
            serde_json::to_vec(&escape_journal)?,
        )?;
        assert!(recover_journal(&root).is_err());

        let src = root.join("orig.nsp");
        let dst = root.join("copy.nsp");
        std::fs::write(&src, b"full-game-data")?;
        std::fs::write(&dst, b"half")?;
        let partial_journal = JournalEntry { source: src.clone(), destination: dst.clone() };
        std::fs::write(
            root.join(".ownfoil-organizer-journal.json"),
            serde_json::to_vec(&partial_journal)?,
        )?;
        assert!(recover_journal(&root)?);
        assert!(src.is_file());
        assert!(!dst.exists());

        let mut settings = LibraryManagementSettings::default();
        settings.organizer.enabled = true;
        let file = ContentFile {
            id: 1,
            library_root: root.clone(),
            relative_path: PathBuf::from("orig.nsp"),
            name: "Dr. Mario [0100000000000000][v0].nsp".into(),
            size: 14,
            title_id: Some("0100000000000000".into()),
            version: Some(0),
            kind: ContentKind::Base,
            identified_contents: Vec::new(),
        };
        assert!(organize(&root, &[file], &settings).await?);
        assert!(root.join("Dr. Mario/Dr. Mario [0100000000000000][v0].nsp").is_file());
        Ok(())
    }
}
