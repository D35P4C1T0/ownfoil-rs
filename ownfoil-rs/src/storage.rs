//! Persistent `SQLite` storage for Ownfoil concepts.
//!
//! This module is intentionally not wired into HTTP state yet. It defines the
//! durable schema and a small async-friendly API that route handlers can adopt
//! incrementally.
#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::catalog::{ContentFile, ContentKind, IdentifiedContent};

#[derive(Debug, Clone)]
pub struct Storage {
    db_path: PathBuf,
    conn: std::sync::Arc<std::sync::Mutex<Connection>>,
}

/// One owned Control NCA's localized metadata and provenance.
#[derive(Debug, Clone)]
pub struct StoredExtraction {
    pub title_id: String,
    pub app_id: String,
    pub version: u32,
    pub record: serde_json::Map<String, serde_json::Value>,
    pub display_version: Option<String>,
    pub language: Option<String>,
    pub icon_language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    pub id: i64,
    pub path: String,
    pub last_scan: Option<i64>,
    pub unavailable_since: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLibrary {
    pub path: String,
    pub last_scan: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub id: i64,
    pub library_id: i64,
    pub path: String,
    pub folder: String,
    pub name: String,
    pub ext: String,
    pub size: i64,
    pub compressed: bool,
    pub multicontent: bool,
    pub download_count: i64,
    pub identification_status: IdentificationStatus,
    pub title_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewStoredFile {
    pub library_id: i64,
    pub path: String,
    pub folder: String,
    pub name: String,
    pub ext: String,
    pub size: i64,
    pub compressed: bool,
    pub multicontent: bool,
    pub download_count: i64,
    pub identification_status: IdentificationStatus,
    pub title_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentificationStatus {
    Unknown,
    Identified,
    Failed,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_field_names, clippy::struct_excessive_bools)]
pub struct Title {
    pub title_id: String,
    pub have_base: bool,
    pub up_to_date: bool,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_field_names)]
pub struct App {
    pub id: i64,
    pub title_id: String,
    pub file_id: Option<i64>,
    pub app_id: String,
    pub app_version: i64,
    pub app_type: AppType,
    pub owned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppType {
    Base,
    Update,
    Dlc,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub can_admin: bool,
    pub can_upload: bool,
    pub can_download: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct NewUser {
    pub username: String,
    pub password_hash: String,
    pub can_admin: bool,
    pub can_upload: bool,
    pub can_download: bool,
    pub enabled: bool,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("storage task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, StorageError>;

impl Storage {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        let init_path = db_path.clone();
        let conn = tokio::task::spawn_blocking(move || -> Result<Connection> {
            let mut conn = open_connection(&init_path)?;
            if table_has_column(&conn, "files", "filepath")? {
                backup_before_migration(&init_path)?;
            }
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
            initialize_schema(&mut conn)?;
            Ok(conn)
        })
        .await??;
        Ok(Self { db_path, conn: std::sync::Arc::new(std::sync::Mutex::new(conn)) })
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    pub async fn upsert_library(&self, library: NewLibrary) -> Result<Library> {
        self.with_connection(move |conn| {
            conn.execute(
                r"
                INSERT INTO libraries (path, last_scan)
                VALUES (?1, ?2)
                ON CONFLICT(path) DO UPDATE SET
                    last_scan = excluded.last_scan
                ",
                params![library.path, library.last_scan],
            )?;
            library_by_path(conn, &library.path)
        })
        .await
    }

    pub async fn get_library(&self, id: i64) -> Result<Option<Library>> {
        self.with_connection(move |conn| {
            conn.query_row(
                "SELECT id, path, last_scan, unavailable_since FROM libraries WHERE id = ?1",
                params![id],
                read_library,
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn get_library_by_path(&self, path: impl Into<String>) -> Result<Option<Library>> {
        let path = path.into();
        self.with_connection(move |conn| {
            conn.query_row(
                "SELECT id, path, last_scan, unavailable_since FROM libraries WHERE path = ?1",
                params![path],
                read_library,
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    /// Resolve user and extracted metadata independently so deleting a custom
    /// override restores extracted fields instead of deleting both sources.
    pub async fn title_override_records(&self) -> Result<Vec<(String, serde_json::Value)>> {
        self.with_connection(|conn| {
            let mut stmt = conn.prepare("SELECT title_id,record FROM extracted_title_overrides UNION ALL SELECT title_id,record FROM title_overrides")?;
            let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?,row.get::<_, String>(1)?)))?;
            let mut records = std::collections::BTreeMap::<String, serde_json::Map<String, serde_json::Value>>::new();
            for row in rows {
                let (id, raw) = row?;
                let record: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).map_err(|error| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error)))?;
                let merged = records.entry(id).or_default();
                for (key,value) in record { if !value.is_null() { merged.insert(key,value); } }
            }
            Ok(records.into_iter().map(|(id,record)|(id,serde_json::Value::Object(record))).collect())
        }).await
    }

    /// Completed empty extraction (DLC) is remembered. Failures retry only after
    /// a changed fingerprint or an explicit reset, avoiding scan retry storms.
    pub async fn extraction_needed(&self, file_id: i64, fingerprint: &str) -> Result<bool> {
        let fingerprint = fingerprint.to_string();
        self.with_connection(move |conn| {
            let previous: Option<String> = conn
                .query_row(
                    "SELECT fingerprint FROM extraction_state WHERE file_id=?1",
                    [file_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(previous.as_deref() != Some(fingerprint.as_str()))
        })
        .await
    }

    pub async fn reset_extraction(&self, file_id: Option<i64>) -> Result<()> {
        self.with_connection(move |conn| {
            if let Some(id) = file_id {
                conn.execute("DELETE FROM extraction_state WHERE file_id=?1", [id])?;
            } else {
                conn.execute("DELETE FROM extraction_state", [])?;
            }
            Ok(())
        })
        .await
    }

    pub async fn store_extraction(
        &self,
        file_id: i64,
        fingerprint: &str,
        locale: &str,
        metadata: Vec<StoredExtraction>,
        error: Option<String>,
    ) -> Result<()> {
        let fingerprint = fingerprint.to_string();
        let locale = locale.to_string();
        self.with_connection(move |conn| {
            let transaction=conn.transaction()?;
            // Preserve working extraction while keys or corrupt replacements fail.
            if error.is_none() {
                transaction.execute("DELETE FROM extraction_sources WHERE file_id=?1",[file_id])?;
                for source in metadata {
                    transaction.execute("INSERT INTO extraction_sources(file_id,title_id,app_id,version,locale,language,icon_language,record,display_version) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![file_id,source.title_id,source.app_id,source.version,locale,source.language,source.icon_language,serde_json::Value::Object(source.record).to_string(),source.display_version])?;
                    transaction.execute("UPDATE apps SET display_version=?1 WHERE app_id=?2 AND CAST(app_version AS INTEGER)=?3",params![source.display_version,source.app_id,source.version])?;
                }
            }
            transaction.execute("INSERT INTO extraction_state(file_id,fingerprint,locale,status,error) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(file_id) DO UPDATE SET fingerprint=excluded.fingerprint,locale=excluded.locale,status=excluded.status,error=excluded.error",params![file_id,fingerprint,locale,if error.is_some(){"failed"}else{"complete"},error])?;
            reconcile_extracted(&transaction)?;
            transaction.commit()?;
            Ok(())
        }).await
    }

    pub async fn extracted_title_records(&self) -> Result<Vec<(String, serde_json::Value)>> {
        self.source_override_records("extracted_title_overrides").await
    }

    pub async fn custom_title_records(&self) -> Result<Vec<(String, serde_json::Value)>> {
        self.source_override_records("title_overrides").await
    }

    async fn source_override_records(
        &self,
        table: &'static str,
    ) -> Result<Vec<(String, serde_json::Value)>> {
        self.with_connection(move |conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT title_id,record FROM {table} ORDER BY title_id"))?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.map(|row| {
                let (id, raw) = row?;
                let value = serde_json::from_str(&raw).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                Ok((id, value))
            })
            .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn list_libraries(&self) -> Result<Vec<Library>> {
        self.with_connection(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, path, last_scan, unavailable_since FROM libraries ORDER BY path",
            )?;
            let rows = stmt.query_map([], read_library)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(StorageError::from)
        })
        .await
    }

    pub async fn delete_library(&self, id: i64) -> Result<bool> {
        self.with_connection(move |conn| {
            conn.execute("DELETE FROM libraries WHERE id = ?1", params![id])
                .map(|count| count > 0)
                .map_err(StorageError::from)
        })
        .await
    }

    pub async fn upsert_file(&self, file: NewStoredFile) -> Result<StoredFile> {
        self.with_connection(move |conn| {
            conn.execute(
                r"
                INSERT INTO files (
                    library_id,
                    path,
                    folder,
                    name,
                    ext,
                    size,
                    compressed,
                    multicontent,
                    download_count,
                    identification_status,
                    title_id
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(library_id, path) DO UPDATE SET
                    folder = excluded.folder,
                    name = excluded.name,
                    ext = excluded.ext,
                    size = excluded.size,
                    compressed = excluded.compressed,
                    multicontent = excluded.multicontent,
                    download_count = excluded.download_count,
                    identification_status = excluded.identification_status,
                    title_id = excluded.title_id
                ",
                params![
                    file.library_id,
                    file.path,
                    file.folder,
                    file.name,
                    file.ext,
                    file.size,
                    file.compressed,
                    file.multicontent,
                    file.download_count,
                    file.identification_status.as_str(),
                    file.title_id
                ],
            )?;
            file_by_library_path(conn, file.library_id, &file.path)
        })
        .await
    }

    pub async fn get_file(&self, id: i64) -> Result<Option<StoredFile>> {
        self.with_connection(move |conn| {
            conn.query_row(file_select("WHERE id = ?1").as_str(), params![id], read_file)
                .optional()
                .map_err(StorageError::from)
        })
        .await
    }

    pub async fn get_file_by_path(
        &self,
        library_id: i64,
        path: impl Into<String>,
    ) -> Result<Option<StoredFile>> {
        let path = path.into();
        self.with_connection(move |conn| {
            conn.query_row(
                file_select("WHERE library_id = ?1 AND path = ?2").as_str(),
                params![library_id, path],
                read_file,
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn list_files_for_library(&self, library_id: i64) -> Result<Vec<StoredFile>> {
        self.with_connection(move |conn| {
            let sql = file_select("WHERE library_id = ?1 ORDER BY folder, name");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![library_id], read_file)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(StorageError::from)
        })
        .await
    }

    pub async fn delete_file(&self, id: i64) -> Result<bool> {
        self.with_connection(move |conn| {
            let deleted = conn.execute("DELETE FROM files WHERE id = ?1", params![id])? > 0;
            reconcile_extracted(conn)?;
            Ok(deleted)
        })
        .await
    }

    pub async fn increment_file_download_count(&self, id: i64) -> Result<Option<StoredFile>> {
        self.with_connection(move |conn| {
            conn.execute(
                "UPDATE files SET download_count = download_count + 1 WHERE id = ?1",
                params![id],
            )?;
            conn.query_row(file_select("WHERE id = ?1").as_str(), params![id], read_file)
                .optional()
                .map_err(StorageError::from)
        })
        .await
    }

    pub async fn upsert_user(&self, user: NewUser) -> Result<User> {
        self.with_connection(move |conn| {
            conn.execute(
                r"
                INSERT INTO users (
                    username,
                    password_hash,
                    can_admin,
                    can_upload,
                    can_download,
                    enabled
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(username) DO UPDATE SET
                    password_hash = excluded.password_hash,
                    can_admin = excluded.can_admin,
                    can_upload = excluded.can_upload,
                    can_download = excluded.can_download,
                    enabled = excluded.enabled
                ",
                params![
                    user.username,
                    user.password_hash,
                    user.can_admin,
                    user.can_upload,
                    user.can_download,
                    user.enabled
                ],
            )?;
            user_by_username(conn, &user.username)
        })
        .await
    }

    pub async fn create_user(&self, user: NewUser, bootstrap: bool) -> Result<bool> {
        self.with_connection(move |conn| {
            // The first-account check and insertion must be one atomic write.
            conn.execute(
                "INSERT INTO users(username,password_hash,can_admin,can_upload,can_download,enabled)
                 SELECT ?1,?2,?3,?4,?5,?6 WHERE ?7=0 OR (?3=1 AND ?6=1 AND NOT EXISTS(SELECT 1 FROM users))
                 ON CONFLICT(username) DO NOTHING",
                params![user.username,user.password_hash,user.can_admin,user.can_upload,user.can_download,user.enabled,bootstrap],
            ).map(|count| count > 0).map_err(StorageError::from)
        }).await
    }

    pub async fn get_user(&self, id: i64) -> Result<Option<User>> {
        self.with_connection(move |conn| {
            conn.query_row(user_select("WHERE id = ?1").as_str(), params![id], read_user)
                .optional()
                .map_err(StorageError::from)
        })
        .await
    }

    pub async fn get_user_by_username(&self, username: impl Into<String>) -> Result<Option<User>> {
        let username = username.into();
        self.with_connection(move |conn| {
            conn.query_row(
                user_select("WHERE username = ?1").as_str(),
                params![username],
                read_user,
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn list_users(&self) -> Result<Vec<User>> {
        self.with_connection(move |conn| {
            let mut stmt = conn.prepare(&user_select("ORDER BY username"))?;
            let rows = stmt.query_map([], read_user)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(StorageError::from)
        })
        .await
    }

    pub async fn delete_user(&self, id: i64) -> Result<bool> {
        self.with_connection(move |conn| {
            conn.execute(
                "DELETE FROM users WHERE id=?1 AND (can_admin=0 OR enabled=0 OR
                 EXISTS(SELECT 1 FROM users other WHERE other.id!=?1 AND other.can_admin=1 AND other.enabled=1))",
                params![id],
            )
                .map(|count| count > 0)
                .map_err(StorageError::from)
        })
        .await
    }

    /// Reconcile one complete scanner snapshot into durable storage.
    ///
    /// File IDs survive rescans. Rows absent from the new snapshot are removed in
    /// the same transaction, then returned files carry their durable IDs and root.
    #[allow(clippy::too_many_lines)]
    pub async fn reconcile_library_scan(
        &self,
        root: PathBuf,
        mut files: Vec<ContentFile>,
    ) -> Result<Vec<ContentFile>> {
        self.with_connection(move |conn| {
            let transaction = conn.transaction()?;
            let root_text = root.to_string_lossy().into_owned();
            let scanned_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_secs()).ok());
            transaction.execute(
                r"
                INSERT INTO libraries (path, last_scan)
                VALUES (?1, ?2)
                ON CONFLICT(path) DO UPDATE SET last_scan = excluded.last_scan
                ",
                params![root_text, scanned_at],
            )?;
            let library_id: i64 = transaction.query_row(
                "SELECT id FROM libraries WHERE path = ?1",
                params![root_text],
                |row| row.get(0),
            )?;

            // An empty mount point is indistinguishable from an intentionally cleared library.
            let available = !files.is_empty() || (root.is_dir() && !transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE library_id=?1)",
                [library_id], |r| r.get::<_,bool>(0),
            )?);
            transaction.execute(
                "UPDATE libraries SET unavailable_since=CASE WHEN ?2 THEN NULL
                 ELSE COALESCE(unavailable_since,strftime('%Y-%m-%dT%H:%M:%fZ','now')) END WHERE id=?1",
                params![library_id,available],
            )?;
            let mut present_paths = HashSet::with_capacity(files.len());
            for file in &mut files {
                let relative_path = file.relative_path.to_string_lossy().into_owned();
                let metadata=std::fs::metadata(root.join(&file.relative_path)).ok();
                let inode=metadata.as_ref().and_then(crate::scanner::file_identity);
                reconcile_case_rename(&transaction,library_id,&root,&relative_path,inode)?;
                present_paths.insert(relative_path.clone());
                let folder = file
                    .relative_path
                    .parent()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let extension = file
                    .relative_path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let size = i64::try_from(file.size).unwrap_or(i64::MAX);
                let compressed = matches!(extension.as_str(), "nsz" | "xcz");
                let status = if file.title_id.is_some() { "identified" } else { "unknown" };
                let identification_error =
                    file.title_id.is_none().then_some("Could not determine App ID from filename");
                let identification_type =
                    if file.identified_contents.is_empty() { "filename" } else { "cnmt" };
                let content_count = if file.identified_contents.is_empty() {
                    usize::from(file.title_id.is_some())
                } else {
                    file.identified_contents.len()
                };
                let stored_title_id = file
                    .identified_contents
                    .first()
                    .map(|identity| identity.title_id.clone())
                    .or_else(|| {
                        file.title_id.as_ref().map(|app_id| base_title_id(app_id, file.kind))
                    });
                if let Some(title_id) = &stored_title_id {
                    transaction.execute(
                        "INSERT INTO titles (title_id) VALUES (?1) ON CONFLICT DO NOTHING",
                        params![title_id],
                    )?;
                }
                transaction.execute(
                    r"
                    INSERT INTO files (
                        library_id, path, folder, name, ext, size, compressed,
                        multicontent, identification_status, title_id,
                        identification_type, identification_error, identification_attempts,
                        last_attempt, nb_content
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                            ?11, ?12, 1, ?13, ?14)
                    ON CONFLICT(library_id, path) DO UPDATE SET
                        folder = excluded.folder,
                        name = excluded.name,
                        ext = excluded.ext,
                        mtime = CASE WHEN files.size != excluded.size THEN NULL ELSE files.mtime END,
                        size = excluded.size,
                        compressed = excluded.compressed,
                        identification_status = excluded.identification_status,
                        title_id = excluded.title_id,
                        identification_type = excluded.identification_type,
                        identification_error = excluded.identification_error,
                        identification_attempts = CASE
                            WHEN files.size != excluded.size THEN files.identification_attempts + 1
                            ELSE files.identification_attempts
                        END,
                        last_attempt = CASE
                            WHEN files.size != excluded.size THEN excluded.last_attempt
                            ELSE files.last_attempt
                        END,
                        nb_content = excluded.nb_content
                    ",
                    params![
                        library_id,
                        relative_path,
                        folder,
                        file.name,
                        extension,
                        size,
                        compressed,
                        content_count > 1,
                        status,
                        stored_title_id,
                        identification_type,
                        identification_error,
                        scanned_at,
                        i64::try_from(content_count).unwrap_or(i64::MAX)
                    ],
                )?;
                let id: i64 = transaction.query_row(
                    "SELECT id FROM files WHERE library_id = ?1 AND path = ?2",
                    params![library_id, relative_path],
                    |row| row.get(0),
                )?;
                let modified=metadata.and_then(|m|m.modified().ok()).and_then(|t|t.duration_since(UNIX_EPOCH).ok()).map(|d|d.as_secs_f64());
                transaction.execute("UPDATE files SET signature_valid=CASE WHEN mtime IS NOT ?2 OR (inode IS NOT NULL AND inode IS NOT ?3) THEN NULL ELSE signature_valid END,hash_valid=CASE WHEN mtime IS NOT ?2 OR (inode IS NOT NULL AND inode IS NOT ?3) THEN NULL ELSE hash_valid END,hash_modified=CASE WHEN mtime IS NOT ?2 OR (inode IS NOT NULL AND inode IS NOT ?3) THEN NULL ELSE hash_modified END,verification_error=CASE WHEN mtime IS NOT ?2 OR (inode IS NOT NULL AND inode IS NOT ?3) THEN NULL ELSE verification_error END,verified_at=CASE WHEN mtime IS NOT ?2 OR (inode IS NOT NULL AND inode IS NOT ?3) THEN NULL ELSE verified_at END,inode=?3,mtime=?2,added_at=COALESCE(added_at,strftime('%Y-%m-%dT%H:%M:%fZ','now')) WHERE id=?1",params![id,modified,inode])?;
                file.id = usize::try_from(id).unwrap_or(0);
                file.library_root.clone_from(&root);
                transaction.execute("DELETE FROM app_files WHERE file_id = ?1", params![id])?;
                let identities = if file.identified_contents.is_empty() {
                    file.title_id
                        .as_ref()
                        .map(|app_id| {
                            vec![IdentifiedContent {
                                title_id: base_title_id(app_id, file.kind),
                                app_id: app_id.clone(),
                                version: file.version.unwrap_or(0),
                                kind: file.kind,
                            }]
                        })
                        .unwrap_or_default()
                } else {
                    file.identified_contents.clone()
                };
                for identity in identities {
                    let base_id = identity.title_id;
                    transaction.execute(
                        "INSERT INTO titles (title_id) VALUES (?1) ON CONFLICT DO NOTHING",
                        params![base_id],
                    )?;
                    let title_row: i64 = transaction.query_row(
                        "SELECT id FROM titles WHERE title_id = ?1",
                        params![base_id],
                        |row| row.get(0),
                    )?;
                    transaction.execute(
                        r"
                        INSERT INTO apps (title_id, app_id, app_version, app_type, owned)
                        VALUES (?1, ?2, ?3, ?4, 1)
                        ON CONFLICT(app_id, app_version) DO UPDATE SET
                            title_id = excluded.title_id,
                            app_type = excluded.app_type,
                            owned = 1
                        ",
                        params![
                            title_row,
                            identity.app_id,
                            identity.version.to_string(),
                            app_type(identity.kind)
                        ],
                    )?;
                    let app_row: i64 = transaction.query_row(
                        "SELECT id FROM apps WHERE app_id = ?1 AND app_version = ?2",
                        params![identity.app_id, identity.version.to_string()],
                        |row| row.get(0),
                    )?;
                    transaction.execute(
                        "INSERT OR IGNORE INTO app_files (app_id, file_id) VALUES (?1, ?2)",
                        params![app_row, id],
                    )?;
                }
            }

            let mut stale =
                transaction.prepare("SELECT id, path FROM files WHERE library_id = ?1 AND ?2")?;
            let stale_rows = stale.query_map(params![library_id,available], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let stale_ids = stale_rows
                .filter_map(std::result::Result::ok)
                .filter_map(|(id, path)| (!present_paths.contains(&path)).then_some(id))
                .collect::<Vec<_>>();
            drop(stale);
            for id in stale_ids {
                transaction.execute("DELETE FROM files WHERE id = ?1", params![id])?;
            }
            reconcile_extracted(&transaction)?;
            transaction.execute(
                "UPDATE apps SET owned = EXISTS(SELECT 1 FROM available_app_files WHERE app_id = apps.id)",
                [],
            )?;
            transaction.execute_batch(
                r"
                UPDATE titles SET
                    have_base = EXISTS(
                        SELECT 1 FROM apps WHERE apps.title_id = titles.id
                        AND apps.app_type = 'BASE' AND apps.owned = 1
                    ),
                    up_to_date = CASE
                        WHEN NOT EXISTS(SELECT 1 FROM apps WHERE apps.title_id = titles.id AND apps.app_type = 'UPDATE') THEN 1
                        ELSE COALESCE((
                            SELECT MAX(CAST(app_version AS INTEGER)) FROM apps
                            WHERE apps.title_id = titles.id AND apps.app_type = 'UPDATE' AND owned = 1
                        ), -1) >= COALESCE((
                            SELECT MAX(CAST(app_version AS INTEGER)) FROM apps
                            WHERE apps.title_id = titles.id AND apps.app_type = 'UPDATE'
                        ), 0)
                    END,
                    complete = NOT EXISTS(
                        SELECT 1 FROM apps WHERE apps.title_id = titles.id
                        AND apps.app_type = 'DLC' AND apps.owned = 0
                    );
                ",
            )?;
            transaction.commit()?;
            Ok(files)
        })
        .await
    }

    pub(crate) async fn with_connection<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let conn = std::sync::Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut guard)
        })
        .await?
    }
}

impl IdentificationStatus {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Identified => "identified",
            Self::Failed => "failed",
            Self::Ignored => "ignored",
        }
    }

    fn from_str(raw: &str) -> Self {
        match raw {
            "identified" => Self::Identified,
            "failed" => Self::Failed,
            "ignored" => Self::Ignored,
            _ => Self::Unknown,
        }
    }
}

impl AppType {
    #[allow(dead_code)]
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Update => "update",
            Self::Dlc => "dlc",
            Self::Unknown => "unknown",
        }
    }

    #[allow(dead_code)]
    fn from_str(raw: &str) -> Self {
        match raw {
            "base" => Self::Base,
            "update" => Self::Update,
            "dlc" => Self::Dlc,
            _ => Self::Unknown,
        }
    }
}

const fn app_type(kind: ContentKind) -> &'static str {
    match kind {
        ContentKind::Base => "BASE",
        ContentKind::Update => "UPDATE",
        ContentKind::Dlc => "DLC",
        ContentKind::Unknown => "UNKNOWN",
    }
}

pub fn base_title_id(app_id: &str, kind: ContentKind) -> String {
    let normalized = app_id.to_ascii_uppercase();
    match kind {
        ContentKind::Base | ContentKind::Unknown => normalized,
        ContentKind::Update => format!("{}000", &normalized[..normalized.len().saturating_sub(3)]),
        ContentKind::Dlc => normalized
            .get(..13)
            .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
            .and_then(|prefix| prefix.checked_sub(1))
            .map_or(normalized, |prefix| format!("{prefix:013X}000")),
    }
}

fn open_connection(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000;",
    )?;
    conn.create_scalar_function(
        "unicode_lower",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
            | rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        |ctx| match ctx.get_raw(0) {
            rusqlite::types::ValueRef::Null => Ok(rusqlite::types::Value::Null),
            rusqlite::types::ValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
                let lowered =
                    if text.is_ascii() { text.to_ascii_lowercase() } else { text.to_lowercase() };
                Ok(rusqlite::types::Value::Text(lowered))
            }
            other => {
                let text: Option<String> = match other {
                    rusqlite::types::ValueRef::Integer(n) => Some(n.to_string()),
                    rusqlite::types::ValueRef::Real(n) => Some(n.to_string()),
                    _ => None,
                };
                Ok(text.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Text))
            }
        },
    )?;
    Ok(conn)
}

/// Highest owned version wins; equal versions prefer the oldest durable file ID.
/// Imported overrides without source provenance remain until a source is extracted.
fn reconcile_extracted(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DELETE FROM extracted_title_overrides WHERE title_id IN (SELECT title_id FROM extraction_managed_titles);
        INSERT OR IGNORE INTO extraction_managed_titles SELECT DISTINCT title_id FROM extraction_sources;
        INSERT OR REPLACE INTO extracted_title_overrides(title_id,record)
        SELECT title_id,record FROM (SELECT title_id,record,ROW_NUMBER() OVER(PARTITION BY title_id ORDER BY version DESC,file_id ASC,app_id ASC) AS rank FROM extraction_sources s WHERE EXISTS (
            SELECT 1 FROM apps a JOIN app_files af ON af.app_id=a.id JOIN titles t ON t.id=a.title_id
            WHERE af.file_id=s.file_id AND a.app_id=s.app_id AND CAST(a.app_version AS INTEGER)=s.version AND t.title_id=s.title_id
        )) WHERE rank=1;")
}

// A case-only rename can leave both spellings readable on the same mount.
pub fn reconcile_case_rename(
    conn: &Connection,
    library: i64,
    root: &Path,
    path: &str,
    inode: Option<i64>,
) -> rusqlite::Result<()> {
    let Some(inode) = inode else { return Ok(()) };
    let old = conn.prepare_cached("SELECT path FROM files WHERE library_id=?1 AND inode=?2 AND path!=?3 AND unicode_lower(path)=unicode_lower(?3) AND NOT EXISTS(SELECT 1 FROM files WHERE library_id=?1 AND path=?3)")?
        .query_row(params![library,inode,path], |r|r.get::<_,String>(0)).optional()?;
    if let Some(old) = old {
        let previous = root.join(&old);
        if !previous.exists() || crate::organizer::same_case_alias(&previous, &root.join(path)) {
            conn.execute(
                "UPDATE files SET path=?3 WHERE library_id=?1 AND path=?2",
                params![library, old, path],
            )?;
        }
    }
    Ok(())
}

fn initialize_schema(conn: &mut Connection) -> Result<()> {
    if table_has_column(conn, "files", "filepath")? {
        migrate_upstream_schema(conn)?;
    } else {
        create_schema(conn)?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS apps_title_owned ON apps(title_id,app_id,owned); \
         CREATE INDEX IF NOT EXISTS apps_id_owned_version ON apps(app_id,owned,app_version); \
         CREATE INDEX IF NOT EXISTS apps_owned_utype_appid ON apps(owned,upper(app_type),app_id,CAST(app_version AS INTEGER),id,title_id); \
         CREATE INDEX IF NOT EXISTS app_files_file_app ON app_files(file_id,app_id);",
    )?;
    Ok(())
}

fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r"
        CREATE TABLE IF NOT EXISTS tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT, task_name TEXT NOT NULL,
            input_json TEXT NOT NULL DEFAULT '{}', output_json TEXT,
            status TEXT NOT NULL DEFAULT 'pending', completion_pct INTEGER NOT NULL DEFAULT 0,
            exit_code INTEGER, error_message TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            started_at TEXT, completed_at TEXT, run_after TEXT, parent_id INTEGER,
            worker_id INTEGER, cancel_requested INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS title_overrides (title_id TEXT PRIMARY KEY, record TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS extracted_title_overrides (title_id TEXT PRIMARY KEY, record TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS extraction_managed_titles(title_id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS extraction_state(file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,fingerprint TEXT NOT NULL,locale TEXT NOT NULL,status TEXT NOT NULL,error TEXT);
        CREATE TABLE IF NOT EXISTS extraction_sources(file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,title_id TEXT NOT NULL,app_id TEXT NOT NULL,version INTEGER NOT NULL,locale TEXT NOT NULL,language TEXT,icon_language TEXT,record TEXT NOT NULL,display_version TEXT,PRIMARY KEY(file_id,app_id,version));
        CREATE INDEX IF NOT EXISTS extraction_sources_title ON extraction_sources(title_id,version DESC,file_id);
        CREATE TABLE IF NOT EXISTS media_assets(kind TEXT NOT NULL,filename TEXT NOT NULL,width INTEGER NOT NULL,height INTEGER NOT NULL,PRIMARY KEY(kind,filename));
        CREATE TABLE IF NOT EXISTS media_slots(title_id TEXT NOT NULL,kind TEXT NOT NULL,position INTEGER NOT NULL,source TEXT NOT NULL,filename TEXT NOT NULL,width INTEGER NOT NULL,height INTEGER NOT NULL,PRIMARY KEY(title_id,kind,position));
        CREATE TABLE IF NOT EXISTS graph_app_dates(app_id TEXT NOT NULL,app_version TEXT NOT NULL,release_date TEXT,PRIMARY KEY(app_id,app_version));
        CREATE TABLE IF NOT EXISTS graph_provider_metadata(title_id TEXT PRIMARY KEY,record TEXT NOT NULL,name_lower TEXT);
        CREATE TABLE IF NOT EXISTS graph_provider_state(singleton INTEGER PRIMARY KEY CHECK(singleton=1),generation TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS libraries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            last_scan INTEGER
        );

        CREATE TABLE IF NOT EXISTS titles (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title_id TEXT NOT NULL UNIQUE,
            have_base INTEGER NOT NULL DEFAULT 0,
            up_to_date INTEGER NOT NULL DEFAULT 0,
            complete INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            library_id INTEGER NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            folder TEXT NOT NULL,
            name TEXT NOT NULL,
            ext TEXT NOT NULL,
            size INTEGER NOT NULL,
            compressed INTEGER NOT NULL DEFAULT 0,
            multicontent INTEGER NOT NULL DEFAULT 0,
            download_count INTEGER NOT NULL DEFAULT 0,
            identification_status TEXT NOT NULL DEFAULT 'unknown',
            title_id TEXT REFERENCES titles(title_id) ON DELETE SET NULL,
            identification_type TEXT,
            identification_error TEXT,
            identification_attempts INTEGER NOT NULL DEFAULT 0,
            last_attempt INTEGER,
            nb_content INTEGER NOT NULL DEFAULT 0,
            UNIQUE(library_id, path)
        );

        CREATE TABLE IF NOT EXISTS apps (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title_id INTEGER NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
            app_id TEXT NOT NULL,
            app_version TEXT NOT NULL,
            app_type TEXT NOT NULL,
            owned INTEGER NOT NULL DEFAULT 0,
            UNIQUE(app_id, app_version)
        );

        CREATE TABLE IF NOT EXISTS app_files (
            app_id INTEGER NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
            file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
            PRIMARY KEY (app_id, file_id)
        );

        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL,
            can_admin INTEGER NOT NULL DEFAULT 0,
            can_upload INTEGER NOT NULL DEFAULT 0,
            can_download INTEGER NOT NULL DEFAULT 1,
            enabled INTEGER NOT NULL DEFAULT 1
        );
        ",
    )?;
    ensure_schema_columns(conn)
}

fn ensure_schema_columns(conn: &Connection) -> rusqlite::Result<()> {
    for (name, definition) in [
        ("identification_type", "TEXT"),
        ("identification_error", "TEXT"),
        ("identification_attempts", "INTEGER NOT NULL DEFAULT 0"),
        ("last_attempt", "INTEGER"),
        ("signature_valid", "INTEGER"),
        ("hash_valid", "INTEGER"),
        ("hash_modified", "INTEGER"),
        ("verification_error", "TEXT"),
        ("verified_at", "TEXT"),
        ("mtime", "REAL"),
        ("inode", "INTEGER"),
        ("added_at", "TEXT"),
        ("organized", "INTEGER NOT NULL DEFAULT 0"),
        ("nb_content", "INTEGER NOT NULL DEFAULT 0"),
        ("download_token", "TEXT"),
    ] {
        if !table_has_column(conn, "files", name)? {
            conn.execute_batch(&format!("ALTER TABLE files ADD COLUMN {name} {definition};"))?;
        }
    }
    conn.execute_batch(
        "UPDATE files SET download_token=lower(hex(randomblob(16))) WHERE download_token IS NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS files_download_token ON files(download_token);
        CREATE TRIGGER IF NOT EXISTS files_mint_download_token AFTER INSERT ON files
        WHEN NEW.download_token IS NULL BEGIN
            UPDATE files SET download_token=lower(hex(randomblob(16))) WHERE id=NEW.id;
        END;",
    )?;
    if !table_has_column(conn, "libraries", "unavailable_since")? {
        conn.execute("ALTER TABLE libraries ADD COLUMN unavailable_since TEXT", [])?;
    }
    if !table_has_column(conn, "graph_provider_metadata", "name_lower")? {
        conn.execute("ALTER TABLE graph_provider_metadata ADD COLUMN name_lower TEXT", [])?;
    }
    conn.execute_batch(
        "CREATE VIEW IF NOT EXISTS available_app_files AS
        SELECT af.* FROM app_files af JOIN files f ON f.id=af.file_id
        JOIN libraries l ON l.id=f.library_id WHERE l.unavailable_since IS NULL;
        CREATE INDEX IF NOT EXISTS tasks_status_created ON tasks(status,created_at);
        CREATE INDEX IF NOT EXISTS tasks_parent_id ON tasks(parent_id);
        CREATE INDEX IF NOT EXISTS files_title_id ON files(title_id);
        CREATE INDEX IF NOT EXISTS files_library_inode ON files(library_id,inode);
        CREATE INDEX IF NOT EXISTS graph_provider_metadata_tid_name_lower ON graph_provider_metadata(title_id,name_lower);",
    )?;
    if !table_has_column(conn, "apps", "display_version")? {
        conn.execute("ALTER TABLE apps ADD COLUMN display_version TEXT", [])?;
    }
    if !table_has_column(conn, "tasks", "cancel_requested")? {
        conn.execute(
            "ALTER TABLE tasks ADD COLUMN cancel_requested INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(conn, "tasks", "rerun_requested")? {
        conn.execute(
            "ALTER TABLE tasks ADD COLUMN rerun_requested INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);\
         INSERT INTO schema_version(version) SELECT 3 WHERE NOT EXISTS(SELECT 1 FROM schema_version);\
         UPDATE schema_version SET version = 3;",
    )
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for existing in columns {
        if existing?.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn backup_before_migration(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let backup = path.with_file_name(format!(".backup_ownfoil_{}.db", uuid::Uuid::new_v4()));
    // VACUUM INTO includes committed WAL pages, unlike copying only the .db file.
    let connection = Connection::open(path)?;
    connection.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])?;
    Ok(())
}

#[allow(clippy::too_many_lines)] // Keep schema migration atomic and reviewable in one place.
fn migrate_upstream_schema(conn: &mut Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
    let transaction = conn.transaction()?;
    transaction.execute_batch(
        r"
        ALTER TABLE libraries RENAME TO upstream_libraries;
        ALTER TABLE files RENAME TO upstream_files;
        ALTER TABLE titles RENAME TO upstream_titles;
        ALTER TABLE apps RENAME TO upstream_apps;
        ALTER TABLE app_files RENAME TO upstream_app_files;
        ALTER TABLE users RENAME TO upstream_users;
        ",
    )?;
    let migrate_tasks = table_has_column(&transaction, "tasks", "input_hash")?;
    if migrate_tasks {
        transaction.execute("ALTER TABLE tasks RENAME TO upstream_tasks", [])?;
    }
    let migrate_overrides = table_has_column(&transaction, "title_overrides", "source")?;
    if migrate_overrides {
        transaction
            .execute("ALTER TABLE title_overrides RENAME TO upstream_title_overrides", [])?;
    }
    create_schema(&transaction)?;
    transaction.execute_batch(
        r"
        INSERT INTO libraries (id, path, last_scan)
        SELECT id, path, CAST(strftime('%s', last_scan) AS INTEGER)
        FROM upstream_libraries;

        INSERT INTO titles (id, title_id, have_base, up_to_date, complete)
        SELECT
            id,
            title_id,
            COALESCE(have_base, 0),
            COALESCE(up_to_date, 0),
            COALESCE(complete, 0)
        FROM upstream_titles
        WHERE title_id IS NOT NULL;

        INSERT INTO files (
            id, library_id, path, folder, name, ext, size, compressed,
            multicontent, download_count, identification_status, title_id,
            identification_type, identification_error, identification_attempts,
            last_attempt, nb_content
        )
        SELECT
            f.id,
            f.library_id,
            CASE
                WHEN f.filepath = l.path THEN f.filename
                WHEN instr(f.filepath, rtrim(l.path, '/') || '/') = 1
                THEN ltrim(substr(f.filepath, length(rtrim(l.path, '/')) + 1), '/')
                ELSE f.filename
            END,
            COALESCE(f.folder, ''),
            f.filename,
            COALESCE(f.extension, ''),
            COALESCE(f.size, 0),
            COALESCE(f.compressed, 0),
            COALESCE(f.multicontent, 0),
            COALESCE(f.download_count, 0),
            CASE
                WHEN f.identified = 1 THEN 'identified'
                WHEN f.identification_error IS NOT NULL THEN 'failed'
                ELSE 'unknown'
            END,
            NULL,
            f.identification_type,
            f.identification_error,
            COALESCE(f.identification_attempts, 0),
            CAST(strftime('%s', f.last_attempt) AS INTEGER),
            COALESCE(f.nb_content, 0)
        FROM upstream_files f
        JOIN upstream_libraries l ON l.id = f.library_id;

        INSERT INTO apps (id, title_id, app_id, app_version, app_type, owned)
        SELECT
            a.id,
            a.title_id,
            a.app_id,
            a.app_version,
            a.app_type,
            COALESCE(a.owned, 0)
        FROM upstream_apps a
        JOIN upstream_titles t ON t.id = a.title_id
        WHERE t.title_id IS NOT NULL;

        INSERT OR IGNORE INTO app_files (app_id, file_id)
        SELECT DISTINCT af.app_id, af.file_id
        FROM upstream_app_files af
        JOIN apps a ON a.id = af.app_id
        JOIN files f ON f.id = af.file_id;

        INSERT INTO users (
            id, username, password_hash, can_admin, can_upload, can_download, enabled
        )
        SELECT
            id,
            user,
            password,
            COALESCE(admin_access, 0),
            COALESCE(backup_access, 0),
            COALESCE(shop_access, 0),
            1
        FROM upstream_users;

        ",
    )?;
    if table_has_column(&transaction, "upstream_apps", "display_version")? {
        transaction.execute_batch("UPDATE apps SET display_version=(SELECT display_version FROM upstream_apps WHERE upstream_apps.id=apps.id)")?;
    }
    if table_has_column(&transaction, "upstream_files", "download_token")? {
        transaction.execute_batch("UPDATE files SET download_token=(SELECT download_token FROM upstream_files WHERE upstream_files.id=files.id) WHERE EXISTS(SELECT 1 FROM upstream_files WHERE upstream_files.id=files.id AND download_token IS NOT NULL)")?;
    }
    for column in [
        "organized",
        "signature_valid",
        "hash_valid",
        "hash_modified",
        "verification_error",
        "verified_at",
        "mtime",
        "added_at",
    ] {
        if table_has_column(&transaction, "upstream_files", column)? {
            let value_expr = if column == "organized" {
                "COALESCE((SELECT organized FROM upstream_files WHERE upstream_files.id=files.id),0)"
                    .to_string()
            } else {
                format!("(SELECT {column} FROM upstream_files WHERE upstream_files.id=files.id)")
            };
            transaction.execute_batch(&format!("UPDATE files SET {column}={value_expr}"))?;
        }
    }
    if migrate_tasks {
        transaction.execute_batch("INSERT INTO tasks(id,parent_id,task_name,status,completion_pct,input_json,output_json,exit_code,error_message,run_after,created_at,started_at,completed_at,worker_id) SELECT id,parent_id,task_name,status,COALESCE(completion_pct,0),input_json,output_json,exit_code,error_message,strftime('%Y-%m-%dT%H:%M:%fZ',run_after),strftime('%Y-%m-%dT%H:%M:%fZ',created_at),strftime('%Y-%m-%dT%H:%M:%fZ',started_at),strftime('%Y-%m-%dT%H:%M:%fZ',completed_at),worker_id FROM upstream_tasks; DROP TABLE upstream_tasks;")?;
    }
    if migrate_overrides {
        let mut stmt=transaction.prepare("SELECT * FROM upstream_title_overrides ORDER BY CASE source WHEN 'custom' THEN 1 ELSE 0 END")?;
        let columns = stmt.column_names().iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let rows = stmt
            .query_map([], |row| {
                let mut record = serde_json::Map::new();
                for (index, column) in columns.iter().enumerate() {
                    if matches!(column.as_str(), "id" | "source") {
                        continue;
                    }
                    let json_value = match row.get_ref(index)? {
                        rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_) => {
                            continue;
                        }
                        rusqlite::types::ValueRef::Integer(n) => serde_json::json!(n),
                        rusqlite::types::ValueRef::Real(n) => serde_json::json!(n),
                        rusqlite::types::ValueRef::Text(bytes) => {
                            let text = String::from_utf8_lossy(bytes).into_owned();
                            if matches!(
                                column.as_str(),
                                "category"
                                    | "rating_content"
                                    | "regions"
                                    | "languages"
                                    | "screenshots"
                                    | "ids"
                            ) {
                                serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
                            } else {
                                text.into()
                            }
                        }
                    };
                    let mut parts = column.split('_');
                    let mut name = parts.next().unwrap_or_default().to_string();
                    for part in parts {
                        let mut chars = part.chars();
                        if let Some(first) = chars.next() {
                            name.extend(first.to_uppercase());
                            name.extend(chars);
                        }
                    }
                    if column == "nca_key" {
                        name = "key".into();
                    }
                    record.insert(name, json_value);
                }
                Ok((row.get::<_, String>("id")?, row.get::<_, String>("source")?, record))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, source, record) in rows {
            let table =
                if source == "extract" { "extracted_title_overrides" } else { "title_overrides" };
            transaction.execute(
                &format!("INSERT OR REPLACE INTO {table}(title_id,record) VALUES(?1,?2)"),
                params![id, serde_json::Value::Object(record).to_string()],
            )?;
        }
        transaction.execute("DROP TABLE upstream_title_overrides", [])?;
    }
    transaction.execute_batch(
        r"
        DROP TABLE upstream_app_files;
        DROP TABLE upstream_apps;
        DROP TABLE upstream_files;
        DROP TABLE upstream_titles;
        DROP TABLE upstream_libraries;
        DROP TABLE upstream_users;
        ",
    )?;
    transaction.commit()?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(())
}

fn library_by_path(conn: &Connection, path: &str) -> Result<Library> {
    conn.query_row(
        "SELECT id, path, last_scan, unavailable_since FROM libraries WHERE path = ?1",
        params![path],
        read_library,
    )
    .map_err(StorageError::from)
}

fn file_by_library_path(conn: &Connection, library_id: i64, path: &str) -> Result<StoredFile> {
    conn.query_row(
        file_select("WHERE library_id = ?1 AND path = ?2").as_str(),
        params![library_id, path],
        read_file,
    )
    .map_err(StorageError::from)
}

fn user_by_username(conn: &Connection, username: &str) -> Result<User> {
    conn.query_row(user_select("WHERE username = ?1").as_str(), params![username], read_user)
        .map_err(StorageError::from)
}

fn read_library(row: &rusqlite::Row<'_>) -> rusqlite::Result<Library> {
    Ok(Library {
        id: row.get(0)?,
        path: row.get(1)?,
        last_scan: row.get(2)?,
        unavailable_since: row.get(3)?,
    })
}

fn read_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredFile> {
    let status: String = row.get(10)?;
    Ok(StoredFile {
        id: row.get(0)?,
        library_id: row.get(1)?,
        path: row.get(2)?,
        folder: row.get(3)?,
        name: row.get(4)?,
        ext: row.get(5)?,
        size: row.get(6)?,
        compressed: row.get(7)?,
        multicontent: row.get(8)?,
        download_count: row.get(9)?,
        identification_status: IdentificationStatus::from_str(&status),
        title_id: row.get(11)?,
    })
}

fn read_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        password_hash: row.get(2)?,
        can_admin: row.get(3)?,
        can_upload: row.get(4)?,
        can_download: row.get(5)?,
        enabled: row.get(6)?,
    })
}

fn file_select(clause: &str) -> String {
    format!(
        r"
        SELECT
            id,
            library_id,
            path,
            folder,
            name,
            ext,
            size,
            compressed,
            multicontent,
            download_count,
            identification_status,
            title_id
        FROM files
        {clause}
        "
    )
}

fn user_select(clause: &str) -> String {
    format!(
        r"
        SELECT
            id,
            username,
            password_hash,
            can_admin,
            can_upload,
            can_download,
            enabled
        FROM users
        {clause}
        "
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::catalog::{ContentFile, ContentKind};

    use super::{
        IdentificationStatus, NewLibrary, NewStoredFile, NewUser, Result, Storage, StoredFile,
    };

    async fn temp_storage() -> Result<(tempfile::TempDir, Storage)> {
        let dir = tempfile::tempdir()
            .map_err(|source| rusqlite::Error::ToSqlConversionFailure(Box::new(source)))?;
        let storage = Storage::open(dir.path().join("ownfoil.sqlite")).await?;
        Ok((dir, storage))
    }

    #[tokio::test]
    async fn initializes_schema_and_reopens_existing_database() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let db_path = storage.path().to_path_buf();
        let library = storage
            .upsert_library(NewLibrary {
                path: "/games".to_string(),
                last_scan: Some(1_735_689_600),
            })
            .await?;

        let reopened = Storage::open(db_path).await?;
        let libraries = reopened.list_libraries().await?;

        assert_eq!(libraries, vec![library]);
        Ok(())
    }

    #[tokio::test]
    async fn upserts_libraries_and_files() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let library = storage
            .upsert_library(NewLibrary { path: "/mnt/library".to_string(), last_scan: None })
            .await?;
        let updated_library = storage
            .upsert_library(NewLibrary { path: "/mnt/library".to_string(), last_scan: Some(42) })
            .await?;

        assert_eq!(library.id, updated_library.id);
        assert_eq!(updated_library.last_scan, Some(42));

        let file = storage.upsert_file(new_file(library.id, 100)).await?;
        let updated_file = storage.upsert_file(new_file(library.id, 200)).await?;
        let files = storage.list_files_for_library(library.id).await?;

        assert_eq!(file.id, updated_file.id);
        assert_eq!(files, vec![updated_file.clone()]);
        assert_eq!(updated_file.size, 200);
        assert_eq!(updated_file.identification_status, IdentificationStatus::Identified);
        Ok(())
    }

    #[tokio::test]
    async fn increments_download_count_and_deletes_file() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let library = storage
            .upsert_library(NewLibrary { path: "/mnt/library".to_string(), last_scan: None })
            .await?;
        let file = storage.upsert_file(new_file(library.id, 100)).await?;

        let downloaded = storage.increment_file_download_count(file.id).await?;
        assert_eq!(downloaded.map(|file| file.download_count), Some(1));

        assert!(storage.delete_file(file.id).await?);
        assert_eq!(storage.get_file(file.id).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn upserts_lists_and_deletes_users() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let user = storage
            .upsert_user(NewUser {
                username: "admin".to_string(),
                password_hash: "hash-v1".to_string(),
                can_admin: true,
                can_upload: false,
                can_download: true,
                enabled: true,
            })
            .await?;
        let updated = storage
            .upsert_user(NewUser {
                username: "admin".to_string(),
                password_hash: "hash-v2".to_string(),
                can_admin: true,
                can_upload: true,
                can_download: true,
                enabled: false,
            })
            .await?;

        assert_eq!(user.id, updated.id);
        assert_eq!(updated.password_hash, "hash-v2");
        assert!(updated.can_upload);
        assert!(!updated.enabled);
        assert_eq!(storage.list_users().await?, vec![updated.clone()]);
        assert_eq!(storage.get_user_by_username("admin").await?, Some(updated.clone()));

        assert!(storage.delete_user(updated.id).await?);
        assert_eq!(storage.get_user(updated.id).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn account_creation_and_last_admin_deletion_are_atomic() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let user = |name: &str| NewUser {
            username: name.into(),
            password_hash: "original".into(),
            can_admin: true,
            can_upload: true,
            can_download: true,
            enabled: true,
        };
        let (first, second) = tokio::join!(
            storage.create_user(user("first"), true),
            storage.create_user(user("second"), true),
        );
        assert_ne!(first?, second?);
        let existing = storage.list_users().await?.remove(0);
        let mut duplicate = user(&existing.username);
        duplicate.password_hash = "replacement".into();
        assert!(!storage.create_user(duplicate, false).await?);
        assert_eq!(
            storage.get_user(existing.id).await?.map(|user| user.password_hash),
            Some("original".into())
        );
        assert!(!storage.delete_user(existing.id).await?);
        assert!(storage.create_user(user("other"), false).await?);
        let other = storage.get_user_by_username("other").await?;
        let other_id =
            other.map(|user| user.id).ok_or_else(|| std::io::Error::other("missing user"))?;
        let (first, second) =
            tokio::join!(storage.delete_user(existing.id), storage.delete_user(other_id));
        assert_ne!(first?, second?);
        assert_eq!(storage.list_users().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn reconciles_scan_with_stable_ids_and_removes_missing_files() -> Result<()> {
        let (_dir, storage) = temp_storage().await?;
        let root = PathBuf::from("/games");
        let first = storage
            .reconcile_library_scan(
                root.clone(),
                vec![content_file("a.nsp", 10), content_file("b.nsp", 20)],
            )
            .await?;
        let a_id = first[0].id;
        let b_id = first[1].id;
        assert_ne!(a_id, 0);
        assert_ne!(a_id, b_id);

        let second =
            storage.reconcile_library_scan(root.clone(), vec![content_file("a.nsp", 30)]).await?;
        assert_eq!(second[0].id, a_id);
        assert_eq!(second[0].library_root, root);
        assert_eq!(storage.get_file(i64::try_from(b_id).unwrap_or_default()).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn imports_upstream_schema_with_ids_users_and_backup() -> Result<()> {
        let dir = tempfile::tempdir()
            .map_err(|source| rusqlite::Error::ToSqlConversionFailure(Box::new(source)))?;
        let path = dir.path().join("ownfoil.db");
        {
            let conn = rusqlite::Connection::open(&path)?;
            conn.execute_batch(
                r#"
                CREATE TABLE libraries (id INTEGER PRIMARY KEY, path TEXT, last_scan DATETIME);
                CREATE TABLE files (
                    id INTEGER PRIMARY KEY, library_id INTEGER, filepath TEXT, folder TEXT,
                    filename TEXT, extension TEXT, size INTEGER, compressed BOOLEAN,
                    multicontent BOOLEAN, nb_content INTEGER, download_count INTEGER,
                    identified BOOLEAN, identification_type TEXT, identification_error TEXT,
                    identification_attempts INTEGER, last_attempt DATETIME
                );
                CREATE TABLE titles (
                    id INTEGER PRIMARY KEY, title_id TEXT UNIQUE, have_base BOOLEAN,
                    up_to_date BOOLEAN, complete BOOLEAN
                );
                CREATE TABLE apps (
                    id INTEGER PRIMARY KEY, title_id INTEGER, app_id TEXT, app_version TEXT,
                    app_type TEXT, owned BOOLEAN
                );
                CREATE TABLE app_files (app_id INTEGER, file_id INTEGER);
                CREATE TABLE users (
                    id INTEGER PRIMARY KEY, user TEXT, password TEXT, admin_access BOOLEAN,
                    shop_access BOOLEAN, backup_access BOOLEAN
                );
                INSERT INTO libraries VALUES (4, '/games', NULL);
                INSERT INTO titles VALUES (7, '0100000000000000', 1, 1, 1);
                INSERT INTO files VALUES (
                    42, 4, '/games/Demo [0100000000000000][v0].nsp', '/games',
                    'Demo [0100000000000000][v0].nsp', 'nsp', 123, 0, 0, 1, 9, 1,
                    'cnmt', NULL, 1, NULL
                );
                INSERT INTO apps VALUES (8, 7, '0100000000000000', '0', 'BASE', 1);
                INSERT INTO app_files VALUES (8, 42);
                INSERT INTO users VALUES (3, 'admin', '$scrypt$hash', 1, 1, 1);
                ALTER TABLE files ADD COLUMN organized BOOLEAN;
                ALTER TABLE files ADD COLUMN signature_valid BOOLEAN;
                ALTER TABLE files ADD COLUMN hash_valid BOOLEAN;
                ALTER TABLE files ADD COLUMN verified_at DATETIME;
                UPDATE files SET organized=NULL,signature_valid=1,hash_valid=1,verified_at='2026-09-15 10:00:00';
                CREATE TABLE tasks (id INTEGER PRIMARY KEY,parent_id INTEGER,task_name TEXT,status TEXT,completion_pct INTEGER,input_json TEXT,input_hash TEXT,output_json TEXT,exit_code INTEGER,error_message TEXT,run_after DATETIME,created_at DATETIME,started_at DATETIME,completed_at DATETIME,worker_id INTEGER);
                INSERT INTO tasks VALUES(9,NULL,'verify_file','pending',0,'{}','hash',NULL,NULL,NULL,'2026-09-16 10:00:00','2026-09-15 10:00:00',NULL,NULL,NULL);
                CREATE TABLE title_overrides(id TEXT,source TEXT,name TEXT,languages TEXT,size INTEGER,rating REAL,PRIMARY KEY(id,source));
                INSERT INTO title_overrides VALUES('0100000000000000','extract','Extracted title','["en"]',1024,4.5);
                INSERT INTO title_overrides VALUES('0100000000000000','custom','Custom title',NULL,2048,5.0);
                INSERT INTO title_overrides VALUES('0100000000000000','manual','Manual title',NULL,NULL,NULL);
                "#,
            )?;
        }

        let storage = Storage::open(&path).await?;
        let file = storage.get_file(42).await?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        assert_eq!(file.path, "Demo [0100000000000000][v0].nsp");
        assert_eq!(file.download_count, 9);
        let user = storage.get_user(3).await?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        assert_eq!(user.username, "admin");
        assert!(user.can_admin);
        storage
            .with_connection(|conn| {
                let verdict: (i64, i64) = conn.query_row(
                    "SELECT signature_valid,hash_valid FROM files WHERE id=42",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(verdict, (1, 1));
                let deadline: String =
                    conn.query_row("SELECT run_after FROM tasks WHERE id=9", [], |row| row.get(0))?;
                assert_eq!(deadline, "2026-09-16T10:00:00.000Z");
                let record: String = conn.query_row(
                    "SELECT record FROM title_overrides WHERE title_id='0100000000000000'",
                    [],
                    |row| row.get(0),
                )?;
                assert!(record.contains("Custom title"));

                Ok(())
            })
            .await?;

        let merged = storage.title_override_records().await?;
        assert_eq!(merged[0].1["name"], "Custom title");
        assert_eq!(merged[0].1["languages"], serde_json::json!(["en"]));
        storage
            .with_connection(|conn| {
                conn.execute("DELETE FROM title_overrides", [])?;
                Ok(())
            })
            .await?;
        let restored = storage.title_override_records().await?;
        assert_eq!(restored[0].1["name"], "Extracted title");
        let has_backup = std::fs::read_dir(dir.path())
            .map_err(|source| rusqlite::Error::ToSqlConversionFailure(Box::new(source)))?
            .filter_map(std::result::Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".backup_ownfoil_"));
        assert!(has_backup);
        Ok(())
    }

    #[tokio::test]
    async fn extracted_sources_select_owned_newest_and_restore_after_deletion() -> anyhow::Result<()>
    {
        let (_dir, storage) = temp_storage().await?;
        let mut old = content_file("old.nsp", 100);
        old.version = Some(65536);
        old.kind = ContentKind::Update;
        old.title_id = Some("0100000000000800".into());
        let mut new = old.clone();
        new.name = "new.nsp".into();
        new.relative_path = "new.nsp".into();
        new.version = Some(131_072);
        let files = storage.reconcile_library_scan("/games".into(), vec![old, new]).await?;
        let old = files
            .iter()
            .find(|file| file.name == "old.nsp")
            .ok_or_else(|| anyhow::anyhow!("old file absent"))?
            .id;
        let new = files
            .iter()
            .find(|file| file.name == "new.nsp")
            .ok_or_else(|| anyhow::anyhow!("new file absent"))?
            .id;
        let old = i64::try_from(old)?;
        let new = i64::try_from(new)?;
        let source = |name: &str, version| super::StoredExtraction {
            title_id: "0100000000000000".into(),
            app_id: "0100000000000800".into(),
            version,
            record: serde_json::json!({"name":name}).as_object().cloned().unwrap_or_default(),
            display_version: Some(name.into()),
            language: Some("AmericanEnglish".into()),
            icon_language: None,
        };
        storage
            .store_extraction(new, "new", "US.en", vec![source("Newest", 131_072)], None)
            .await?;
        storage.store_extraction(old, "old", "US.en", vec![source("Older", 65536)], None).await?;
        assert_eq!(storage.extracted_title_records().await?[0].1["name"], "Newest");
        let reopened = Storage::open(storage.path()).await?;
        assert!(!reopened.extraction_needed(new, "new").await?);
        assert!(reopened.extraction_needed(new, "locale changed").await?);
        // Missing keys preserve usable metadata and remember the failed attempt.
        reopened
            .store_extraction(new, "no keys", "US.en", vec![], Some("missing keys".into()))
            .await?;
        assert_eq!(reopened.extracted_title_records().await?[0].1["name"], "Newest");
        assert!(!reopened.extraction_needed(new, "no keys").await?);
        reopened.reset_extraction(Some(new)).await?;
        assert!(reopened.extraction_needed(new, "no keys").await?);
        reopened.delete_file(new).await?;
        assert_eq!(reopened.extracted_title_records().await?[0].1["name"], "Older");
        // The source's app relation changes before a corrupt replacement fails extraction.
        reopened
            .with_connection(move |conn| {
                conn.execute("DELETE FROM app_files WHERE file_id=?1", [old])?;
                Ok(())
            })
            .await?;
        reopened
            .store_extraction(old, "replacement", "US.en", vec![], Some("corrupt".into()))
            .await?;
        assert_eq!(
            reopened.extracted_title_records().await?,
            Vec::<(String, serde_json::Value)>::new()
        );
        reopened.store_extraction(old, "empty", "US.en", vec![], None).await?;
        assert!(!reopened.extraction_needed(old, "empty").await?);
        Ok(())
    }

    fn new_file(library_id: i64, size: i64) -> NewStoredFile {
        NewStoredFile {
            library_id,
            path: "folder/Game [0100000000001000][v0].nsp".to_string(),
            folder: "folder".to_string(),
            name: "Game [0100000000001000][v0].nsp".to_string(),
            ext: "nsp".to_string(),
            size,
            compressed: false,
            multicontent: false,
            download_count: 0,
            identification_status: IdentificationStatus::Identified,
            title_id: None,
        }
    }

    fn content_file(name: &str, size: u64) -> ContentFile {
        ContentFile {
            id: 0,
            library_root: PathBuf::new(),
            relative_path: PathBuf::from(name),
            name: name.to_string(),
            size,
            title_id: Some("0100000000000000".to_string()),
            version: Some(0),
            kind: ContentKind::Base,
            identified_contents: Vec::new(),
        }
    }

    #[allow(dead_code)]
    fn assert_send_sync()
    where
        Storage: Send + Sync,
        StoredFile: Send + Sync,
    {
    }
}
